//! Compiles the VM's bytecode (`flux_ir::flat`) to machine code that works on
//! the VM's own registers.
//!
//! A compiled function gets the address of its frame, laid out as for the VM.
//! Numbers and Booleans live in processor registers and are written to the
//! frame only where something else may look. When a check fails (a value is
//! not of the type guessed, a sum overflows, an index is out of range), the
//! code writes them back and returns the number of the instruction it did not
//! do: the VM goes on from there, and reports the error if it is one. So
//! nothing runs twice, and compiled code never makes an error of its own.
//!
//! An instruction without machine code is done by the VM, one at a time. That
//! is slow, so a function with one in a loop is not compiled at all.

mod emit;
mod types;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::Arc;

use cranelift::prelude::*;
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{default_libcall_names, FuncId, Linkage, Module};
use flux_ir::flat::{FlatFn, FlatProgram, Op, Shape, Variant};
use flux_value::layout::Layout;
use flux_value::{Payload, Value as V};
use types::Facts;

/// The function returned, its value in the frame's first register.
pub const DONE: i64 = -1;
/// It failed; the error names it and what it called.
pub const FAILED: i64 = -2;
/// Like [`DONE`], and the function does better on the VM.
pub const DONE_ON_VM: i64 = -3;

/// What compiled code works with besides its frame.
#[repr(C)]
pub struct Context {
    pub host: *mut c_void,
    /// How many calls are active.
    pub depth: *mut u64,
    /// The end of the registers that follow the frame.
    pub end: *const V,
    /// Below this address the native stack is too short for another call.
    pub stack_limit: usize,
    /// For [`fail_every`]: how many checks pass before one fails.
    pub countdown: u64,
}

/// What the VM does for compiled code. Each gets the context, a frame, and
/// a function's number.
pub struct Host {
    /// The values of the program's constants, and of its variants without a
    /// payload. They live as long as the code.
    pub consts: *const V,
    pub units: *const V,
    /// Does the instruction at `at`: the next one, or [`FAILED`].
    pub step: extern "C" fn(*mut Context, *mut V, i64, i64) -> i64,
    /// Finishes the frame from instruction `at` on: [`DONE`], [`DONE_ON_VM`],
    /// or [`FAILED`].
    pub finish: extern "C" fn(*mut Context, *mut V, i64, i64) -> i64,
    /// Calls the function on other registers and more stack, with its
    /// arguments from the frame, where the result goes too.
    pub call: extern "C" fn(*mut Context, *mut V, i64) -> i64,
    /// Adds the function, which has called at `at - 1`, to the error.
    pub trace: extern "C" fn(*mut Context, i64, i64),
}

type Entry = unsafe extern "C" fn(*mut Context, *mut V) -> i64;

/// The functions of a program that can run as machine code, compiled once
/// they turn out to run for long.
pub struct Native {
    /// Compiled code has the addresses of its shapes.
    program: FlatProgram,
    layout: Layout,
    facts: Vec<Option<Facts>>,
    /// Per function: whether it gains from being compiled.
    chosen: Vec<bool>,
    /// Per function: whether it has a loop or a call.
    long: Vec<bool>,
    entries: Vec<Cell<Option<Entry>>>,
    /// By function and instruction: the ways into the middle of a loop.
    loops: RefCell<HashMap<(usize, usize), Entry>>,
    calls: Vec<Cell<u32>>,
    returns: Vec<Cell<u32>>,
    /// See [`fail_every`]; 0 when off.
    pub fail_every: u64,
    /// See [`hot_after`].
    pub hot_after: u32,
    host: Host,
    compiler: RefCell<Compiler>,
}

enum Compiler {
    /// Nothing has been compiled yet.
    New,
    Ready(Box<Ready>),
    /// This machine or some function is not supported: no more is compiled.
    /// What was before stays, and may be running.
    Broken(#[allow(dead_code)] Option<Box<Ready>>),
}

struct Ready {
    /// `None` once dropped.
    module: Option<JITModule>,
    helpers: Helpers<FuncId>,
    ids: Vec<Option<FuncId>>,
    spare: FunctionBuilderContext,
}

/// A function that has returned to the VM this often stays there.
const RETURNS: u32 = 1000;

/// Functions longer than this stay on the VM.
const MAX_CODE: usize = 8000;

/// So many calls, or turns of loops, make code hot. Compiling a function takes
/// about as long as the VM needs for some ten thousand instructions.
const HOT_AFTER: u32 = 1000;

thread_local! {
    static FAIL_EVERY: Cell<u64> = const { Cell::new(0) };
    static HOT: Cell<u32> = Cell::new(
        (std::env::var("FLUX_JIT_HOT").ok())
            .and_then(|n| n.parse().ok())
            .filter(|n| *n > 0)
            .unwrap_or(HOT_AFTER),
    );
}

/// For tests: in executors this thread makes from now on, `n` calls or turns
/// of loops make code hot; 1 compiles everything at once, also what does not
/// gain from it, 0 is the default. `FLUX_JIT_HOT=n` does it for a process.
#[doc(hidden)]
pub fn hot_after(n: u32) {
    HOT.set(if n == 0 { HOT_AFTER } else { n });
}

/// For tests: in what this thread compiles from now on, every `n`th check
/// fails, whatever it checks. 0 turns it off.
#[doc(hidden)]
pub fn fail_every(n: u64) {
    FAIL_EVERY.set(n);
}

extern "C" fn copy(to: *mut V, from: *const V) {
    // SAFETY: compiled code passes registers of its frame, or an element of
    // an array that a register holds.
    unsafe {
        let v = (*from).clone();
        *to = v;
    }
}

extern "C" fn release(v: *mut V) {
    // SAFETY: a register of the caller's frame.
    unsafe { *v = V::Unit }
}

/// Appends the number whose first bytes are `head` to the array in `to`; 1 if
/// that is not possible.
extern "C" fn push(to: *mut V, head: u64, bits: u64) -> i64 {
    // SAFETY: a register of the caller's frame, and the two words of a number.
    let (to, v) = unsafe { (&mut *to, std::mem::transmute::<[u64; 2], V>([head, bits])) };
    match to {
        V::Array(items) if (items.len() as u64) < flux_value::MAX_COLLECTION_LEN => {
            Arc::make_mut(items).push(v);
            0
        }
        _ => 1,
    }
}

/// Like [`push`], for a value in memory, which it takes if `take` is not 0.
extern "C" fn push_value(to: *mut V, from: *mut V, take: u64) -> i64 {
    // SAFETY: two registers of the caller's frame, not the same one.
    let (to, from) = unsafe { (&mut *to, &mut *from) };
    match to {
        V::Array(items) if (items.len() as u64) < flux_value::MAX_COLLECTION_LEN => {
            let v = if take == 0 {
                from.clone()
            } else {
                std::mem::replace(from, V::Unit)
            };
            Arc::make_mut(items).push(v);
            0
        }
        _ => 1,
    }
}

/// Makes `to` an array of the `n` values from `from` on, which it takes.
extern "C" fn array(to: *mut V, from: *mut V, n: u64) {
    // SAFETY: registers of the caller's frame. `to` may be one of them, so
    // it is written after they are read.
    unsafe {
        let values = std::slice::from_raw_parts_mut(from, n as usize);
        let values = values.iter_mut().map(|v| std::mem::replace(v, V::Unit));
        let v = V::array(values.collect());
        *to = v;
    }
}

/// Makes `to` a struct of the values from `from` on, which it takes.
extern "C" fn structure(to: *mut V, from: *mut V, shape: *const Shape) {
    // SAFETY: registers of the caller's frame, as many as `shape` has fields,
    // and a shape that lives as long as the code. `to` as in `array`.
    unsafe {
        let shape = &*shape;
        let values = std::slice::from_raw_parts_mut(from, shape.order.len());
        let v = V::user_struct(shape.type_name, shape.fields(values));
        *to = v;
    }
}

/// Makes `to` a variant with fields, their values from `from` on, which it
/// takes.
extern "C" fn fields(to: *mut V, from: *mut V, variant: *const Variant, shape: *const Shape) {
    // SAFETY: as in `structure`.
    unsafe {
        let (variant, shape) = (&*variant, &*shape);
        let values = std::slice::from_raw_parts_mut(from, shape.order.len());
        let payload = Payload::Fields(shape.fields(values));
        let v = V::user_enum(variant.type_name, variant.name, payload);
        *to = v;
    }
}

/// Moves or copies element `at` of the array in `items` to `to`; it exists.
extern "C" fn item(to: *mut V, items: *mut V, at: u64) {
    // SAFETY: two registers of the caller's frame, not the same one.
    unsafe {
        if let Some(v) = (*items).next_item(at as usize) {
            *to = v;
        }
    }
}

/// Makes the array or struct in `v` its own, copying it if others hold it:
/// its new address.
extern "C" fn own(v: *mut V) -> *const std::ffi::c_void {
    // SAFETY: a register of the caller's frame, or a part of what one holds
    // that has just been made its own.
    match unsafe { &mut *v } {
        V::Array(items) => {
            Arc::make_mut(items);
        }
        V::UserStruct(s) => {
            Arc::make_mut(s);
        }
        _ => {}
    }
    // SAFETY: the second word of either is its pointer.
    unsafe {
        v.cast::<u8>()
            .add(flux_value::layout::DATA as usize)
            .cast::<*const std::ffi::c_void>()
            .read()
    }
}

extern "C" fn float_rem(a: f64, b: f64) -> f64 {
    a % b
}

/// The functions compiled code calls.
#[derive(Clone, Copy)]
struct Helpers<T> {
    step: T,
    finish: T,
    call: T,
    trace: T,
    copy: T,
    release: T,
    push: T,
    push_value: T,
    array: T,
    structure: T,
    fields: T,
    item: T,
    own: T,
    float_rem: T,
}

impl<T: Copy> Helpers<T> {
    fn map<U>(self, mut f: impl FnMut(T) -> U) -> Helpers<U> {
        Helpers {
            step: f(self.step),
            finish: f(self.finish),
            call: f(self.call),
            trace: f(self.trace),
            copy: f(self.copy),
            release: f(self.release),
            push: f(self.push),
            push_value: f(self.push_value),
            array: f(self.array),
            structure: f(self.structure),
            fields: f(self.fields),
            item: f(self.item),
            own: f(self.own),
            float_rem: f(self.float_rem),
        }
    }
}

impl Ready {
    fn new(functions: usize, host: &Host) -> Option<Self> {
        let mut flags = settings::builder();
        let verify = if cfg!(debug_assertions) {
            "true"
        } else {
            "false"
        };
        let set = [
            ("use_colocated_libcalls", "false"),
            ("is_pic", "false"),
            ("opt_level", "speed"),
            ("enable_verifier", verify),
        ];
        for (name, value) in set {
            flags.set(name, value).ok()?;
        }
        let isa = cranelift_native::builder().ok()?;
        let isa = isa.finish(settings::Flags::new(flags)).ok()?;
        let mut builder = JITBuilder::with_isa(isa, default_libcall_names());
        use cranelift::prelude::types::{F64, I64 as W};
        let named: Helpers<(&str, *const u8, &[Type], Option<Type>)> = Helpers {
            step: ("step", host.step as *const u8, &[W, W, W, W], Some(W)),
            finish: ("finish", host.finish as *const u8, &[W, W, W, W], Some(W)),
            call: ("call", host.call as *const u8, &[W, W, W], Some(W)),
            trace: ("trace", host.trace as *const u8, &[W, W, W], None),
            copy: ("copy", copy as *const u8, &[W, W], None),
            release: ("release", release as *const u8, &[W], None),
            push: ("push", push as *const u8, &[W, W, W], Some(W)),
            push_value: ("push_value", push_value as *const u8, &[W, W, W], Some(W)),
            array: ("array", array as *const u8, &[W, W, W], None),
            structure: ("structure", structure as *const u8, &[W, W, W], None),
            fields: ("fields", fields as *const u8, &[W, W, W, W], None),
            item: ("item", item as *const u8, &[W, W, W], None),
            own: ("own", own as *const u8, &[W], Some(W)),
            float_rem: ("float_rem", float_rem as *const u8, &[F64, F64], Some(F64)),
        };
        named.map(|(name, address, ..)| {
            builder.symbol(name, address);
        });
        // From here on dropping `ready` frees the memory.
        let mut ready = Self {
            module: Some(JITModule::new(builder)),
            helpers: named.map(|_| FuncId::from_u32(0)),
            ids: vec![None; functions],
            spare: FunctionBuilderContext::new(),
        };
        let module = ready.module.as_mut()?;
        let mut failed = false;
        ready.helpers = named.map(|(name, _, params, result)| {
            let mut sig = module.make_signature();
            sig.params.extend(params.iter().map(|t| AbiParam::new(*t)));
            sig.returns.extend(result.map(AbiParam::new));
            let id = module.declare_function(name, Linkage::Import, &sig);
            failed |= id.is_err();
            id.unwrap_or(FuncId::from_u32(0))
        });
        (!failed).then_some(ready)
    }

    /// Compiles `parts`, functions each with the instruction it starts from,
    /// which call only each other and what has been compiled.
    fn compile(&mut self, n: &Native, parts: &[(usize, usize)]) -> Option<Vec<Entry>> {
        use cranelift::prelude::types::I64;
        let module = self.module.as_mut()?;
        let mut sig = module.make_signature();
        sig.params.extend([AbiParam::new(I64), AbiParam::new(I64)]);
        sig.returns.push(AbiParam::new(I64));
        let before = self.ids.clone();
        let mut new = Vec::new();
        for &(f, start) in parts {
            let name = format!("flux_{f}_{start}");
            let id = module.declare_function(&name, Linkage::Local, &sig).ok()?;
            if start == 0 {
                self.ids[f] = Some(id);
            }
            new.push(id);
        }
        for (&(me, start), id) in parts.iter().zip(&new) {
            let (f, facts) = (n.program.fns[me].as_ref()?, n.facts[me].as_ref()?);
            let mut context = module.make_context();
            context.func.signature = sig.clone();
            let func = &mut context.func;
            let helpers = self.helpers.map(|id| module.declare_func_in_func(id, func));
            let mut callees = HashMap::new();
            for callee in calls(f) {
                if let (Some(id), false) = (self.ids[callee], callees.contains_key(&callee)) {
                    let r = module.declare_func_in_func(id, func);
                    if before[callee].is_some() {
                        // The memory it is in may be too far for a short call.
                        func.dfg.ext_funcs[r].colocated = false;
                    }
                    callees.insert(callee, r);
                }
            }
            emit::function(
                FunctionBuilder::new(&mut context.func, &mut self.spare),
                emit::Input {
                    p: &n.program,
                    f,
                    facts,
                    me,
                    start,
                    layout: n.layout,
                    helpers,
                    callees,
                    compiled: &n.chosen,
                    fail_every: n.fail_every,
                    consts: n.host.consts,
                    units: n.host.units,
                },
            );
            module.define_function(*id, &mut context).ok()?;
        }
        module.finalize_definitions().ok()?;
        let entry = |id: &FuncId| {
            let code = module.get_finalized_function(*id);
            // SAFETY: it was compiled with this signature.
            unsafe { std::mem::transmute::<*const u8, Entry>(code) }
        };
        Some(new.iter().map(entry).collect())
    }
}

/// The functions `f` calls.
fn calls(f: &FlatFn) -> impl Iterator<Item = usize> + '_ {
    f.code.iter().filter_map(|op| match op {
        Op::Call { f, .. } => Some(usize::from(*f)),
        _ => None,
    })
}

impl Native {
    /// Finds those of the functions `wanted` names that gain from being
    /// compiled; `None` if there are none.
    pub fn new(p: &FlatProgram, wanted: &[bool], host: Host) -> Option<Self> {
        let layout = Layout::find()?;
        let wanted: Vec<bool> = wanted
            .iter()
            .zip(&p.fns)
            .map(|(w, f)| *w && f.as_ref().is_some_and(|f| f.code.len() <= MAX_CODE))
            .collect();
        let facts = types::analyse(p, &wanted);
        let all = HOT.get() == 1;
        let chosen = emit::choose(p, &facts, all);
        let long = |f: &FlatFn| {
            let turns = |(at, op): (usize, &Op)| op.target().is_some_and(|to| to <= at);
            calls(f).next().is_some() || f.code.iter().enumerate().any(turns)
        };
        chosen.contains(&true).then(|| Self {
            layout,
            facts,
            chosen,
            long: p
                .fns
                .iter()
                .map(|f| f.as_ref().is_some_and(|f| all || long(f)))
                .collect(),
            entries: vec![Cell::new(None); p.fns.len()],
            loops: RefCell::default(),
            calls: vec![Cell::new(0); p.fns.len()],
            returns: vec![Cell::new(0); p.fns.len()],
            fail_every: FAIL_EVERY.get(),
            hot_after: HOT.get(),
            host,
            compiler: RefCell::new(Compiler::New),
            program: p.clone(),
        })
    }

    /// Whether `function` can be compiled.
    pub fn chosen(&self, function: usize) -> bool {
        self.chosen.get(function).is_some_and(|c| *c)
    }

    pub fn compiled(&self, function: usize) -> bool {
        let mut loops = self.loops.borrow().keys().any(|(f, _)| *f == function);
        loops |= self
            .entries
            .get(function)
            .is_some_and(|e| e.get().is_some());
        loops
    }

    /// Whether the VM gains from having `function` compiled: a few plain
    /// instructions cost less than getting here and back.
    pub fn worth_entering(&self, function: usize) -> bool {
        self.chosen(function) && self.long[function]
    }

    /// Whether `function` is compiled and does not return too often.
    #[inline]
    pub fn takes(&self, function: usize) -> bool {
        self.entries[function].get().is_some() && self.returns[function].get() < RETURNS
    }

    /// Counts a call the VM is about to make of a function that is
    /// [`Self::worth_entering`]: whether it should come here.
    #[inline]
    pub fn calls(&self, function: usize) -> bool {
        self.takes(function) || self.count(function)
    }

    #[inline(never)]
    fn count(&self, function: usize) -> bool {
        let n = self.calls[function].get().saturating_add(1);
        self.calls[function].set(n);
        // Once, so that what cannot be compiled is not tried again.
        n == self.hot_after && self.build(function, 0) && self.takes(function)
    }

    /// Whether the VM, in a loop of `function` that has run for long, can go
    /// on in compiled code from instruction `at`.
    pub fn takes_loop(&self, function: usize, at: usize) -> bool {
        // At 0 only a call can start.
        if at == 0 || !self.chosen(function) || self.returns[function].get() >= RETURNS {
            return false;
        }
        if self.loops.borrow().contains_key(&(function, at)) {
            return true;
        }
        // Called again and again, it needs its loop from the start.
        let again = self.calls[function].get() > 1 && self.entries[function].get().is_none();
        if again && self.build(function, 0) && self.hot_after > 1 {
            return false;
        }
        self.build(function, at)
    }

    /// The registers that must own nothing for [`Self::takes_loop`].
    pub fn free(&self, function: usize, at: usize) -> impl Iterator<Item = usize> + '_ {
        let (f, facts) = (&self.program.fns[function], &self.facts[function]);
        let regs = f.as_ref().map_or(0, |f| f.regs);
        (0..regs)
            .filter(move |r| facts.as_ref().is_some_and(|f| !f.owns(at, *r)))
            .map(usize::from)
    }

    /// Compiles `function` from instruction `start` on, and what it calls.
    fn build(&self, function: usize, start: usize) -> bool {
        let missing = |f: usize| self.chosen(f) && self.entries[f].get().is_none();
        let mut parts = vec![(function, start)];
        let mut next = 0;
        while let Some((f, _)) = parts.get(next) {
            for callee in self.program.fns[*f].iter().flat_map(calls) {
                if missing(callee) && !parts.contains(&(callee, 0)) {
                    parts.push((callee, 0));
                }
            }
            next += 1;
        }
        let mut compiler = self.compiler.borrow_mut();
        if let Compiler::New = *compiler {
            let ready = Ready::new(self.entries.len(), &self.host);
            *compiler = ready.map_or(Compiler::Broken(None), |r| Compiler::Ready(Box::new(r)));
        }
        let Compiler::Ready(ready) = &mut *compiler else {
            return false;
        };
        let Some(entries) = ready.compile(self, &parts) else {
            if let Compiler::Ready(ready) = std::mem::replace(&mut *compiler, Compiler::New) {
                *compiler = Compiler::Broken(Some(ready));
            }
            return false;
        };
        for ((f, at), entry) in parts.into_iter().zip(entries) {
            if at == 0 {
                self.entries[f].set(Some(entry));
            } else {
                self.loops.borrow_mut().insert((f, at), entry);
            }
        }
        true
    }

    /// Notes that `function` went back to the VM.
    pub fn returned(&self, function: usize) {
        let n = &self.returns[function];
        n.set(n.get().saturating_add(1));
    }

    /// How often compiled code went back to the VM.
    pub fn returns(&self) -> u64 {
        self.returns.iter().map(|n| u64::from(n.get())).sum()
    }

    /// Runs `function`, which is compiled, from instruction `at` on: [`DONE`],
    /// [`FAILED`], or the instruction from which the VM must go on.
    ///
    /// # Safety
    /// `frame` has the function's registers. Those that are not arguments, or
    /// in a loop those that are [`Self::free`], own nothing. So do all that
    /// follow up to `context.end`. The other parts of
    /// `context` are what they say, and the host's functions can be called.
    pub unsafe fn enter(
        &self,
        function: usize,
        at: usize,
        context: &mut Context,
        frame: *mut V,
    ) -> i64 {
        let entry = match at {
            0 => self.entries[function].get(),
            _ => self.loops.borrow().get(&(function, at)).copied(),
        };
        match entry {
            Some(entry) => entry(context, frame),
            None => at as i64,
        }
    }
}

impl Drop for Ready {
    fn drop(&mut self) {
        if let Some(module) = self.module.take() {
            // SAFETY: the entries, the only pointers into it, go with it.
            unsafe { module.free_memory() }
        }
    }
}
