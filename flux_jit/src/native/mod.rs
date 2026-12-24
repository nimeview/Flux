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

use std::cell::Cell;
use std::ffi::c_void;
use std::sync::Arc;

use cranelift::prelude::*;
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{default_libcall_names, FuncId, Linkage, Module};
use flux_ir::flat::{FlatFn, FlatProgram, Op, Shape};
use flux_value::layout::Layout;
use flux_value::Value as V;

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

/// Functions as machine code.
pub struct Native {
    entries: Vec<Option<Entry>>,
    returns: Vec<Cell<u32>>,
    /// Per function: whether it has a loop or a call.
    long: Vec<bool>,
    /// See [`fail_every`]; 0 when off.
    pub fail_every: u64,
    /// Compiled code has the addresses of these.
    shapes: Box<[Shape]>,
    /// `None` once dropped.
    module: Option<JITModule>,
}

/// A function that has returned to the VM this often stays there.
const RETURNS: u32 = 1000;

/// Functions longer than this stay on the VM.
const MAX_CODE: usize = 8000;

thread_local! {
    static FAIL_EVERY: Cell<u64> = const { Cell::new(0) };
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
            own: f(self.own),
            float_rem: f(self.float_rem),
        }
    }
}

fn long(f: &FlatFn) -> bool {
    let mut code = f.code.iter().enumerate();
    code.any(|(at, op)| matches!(op, Op::Call { .. }) || op.target().is_some_and(|to| to <= at))
}

/// Compiles those of the functions `wanted` names that gain from it; `None`
/// if there are none, or this machine is not supported.
pub fn compile(p: &FlatProgram, wanted: &[bool], host: &Host) -> Option<Native> {
    let layout = Layout::find()?;
    let wanted: Vec<bool> = wanted
        .iter()
        .zip(&p.fns)
        .map(|(w, f)| *w && f.as_ref().is_some_and(|f| f.code.len() <= MAX_CODE))
        .collect();
    let facts = types::analyse(p, &wanted);
    let chosen = emit::choose(p, &facts);
    if !chosen.contains(&true) {
        return None;
    }

    let mut flags = settings::builder();
    let set = [
        ("use_colocated_libcalls", "false"),
        ("is_pic", "false"),
        ("opt_level", "speed"),
        (
            "enable_verifier",
            if cfg!(debug_assertions) {
                "true"
            } else {
                "false"
            },
        ),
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
        own: ("own", own as *const u8, &[W], Some(W)),
        float_rem: ("float_rem", float_rem as *const u8, &[F64, F64], Some(F64)),
    };
    named.map(|(name, address, ..)| {
        builder.symbol(name, address);
    });
    let module = JITModule::new(builder);
    // From here on dropping `native` frees the memory.
    let mut native = Native {
        entries: vec![None; p.fns.len()],
        returns: vec![Cell::new(0); p.fns.len()],
        long: p.fns.iter().map(|f| f.as_ref().is_some_and(long)).collect(),
        fail_every: FAIL_EVERY.get(),
        shapes: p.shapes.clone().into(),
        module: Some(module),
    };
    let module = native.module.as_mut()?;
    let mut failed = false;
    let helpers = named.map(|(name, _, params, result)| {
        let mut sig = module.make_signature();
        sig.params.extend(params.iter().map(|t| AbiParam::new(*t)));
        sig.returns.extend(result.map(AbiParam::new));
        let id = module.declare_function(name, Linkage::Import, &sig);
        failed |= id.is_err();
        id.unwrap_or(FuncId::from_u32(0))
    });
    if failed {
        return None;
    }
    let mut sig = module.make_signature();
    sig.params.extend([AbiParam::new(W), AbiParam::new(W)]);
    sig.returns.push(AbiParam::new(W));
    let mut ids: Vec<Option<FuncId>> = vec![None; p.fns.len()];
    for (i, _) in chosen.iter().enumerate().filter(|(_, c)| **c) {
        let name = format!("flux_{i}");
        let id = module.declare_function(&name, Linkage::Local, &sig);
        ids[i] = Some(id.ok()?);
    }
    let mut spare = FunctionBuilderContext::new();
    for (i, id) in ids.iter().enumerate() {
        let (Some(id), Some(f), Some(facts)) =
            (id, &p.fns[i], facts.get(i).and_then(|f| f.as_ref()))
        else {
            continue;
        };
        let mut context = module.make_context();
        context.func.signature = sig.clone();
        let mut refs = |id: FuncId| module.declare_func_in_func(id, &mut context.func);
        let helpers = helpers.map(&mut refs);
        let callees = ids.iter().map(|id| id.map(&mut refs)).collect();
        let builder = FunctionBuilder::new(&mut context.func, &mut spare);
        emit::function(
            builder,
            emit::Input {
                p,
                f,
                facts,
                me: i,
                layout,
                helpers,
                callees,
                fail_every: native.fail_every,
                shapes: &native.shapes,
            },
        );
        module.define_function(*id, &mut context).ok()?;
    }
    module.finalize_definitions().ok()?;
    for (entry, id) in native.entries.iter_mut().zip(&ids) {
        *entry = id.map(|id| {
            let code = module.get_finalized_function(id);
            // SAFETY: it was compiled with this signature.
            unsafe { std::mem::transmute::<*const u8, Entry>(code) }
        });
    }
    Some(native)
}

impl Native {
    pub fn compiled(&self, function: usize) -> bool {
        self.entries.get(function).is_some_and(Option::is_some)
    }

    /// Whether the VM gains from coming here for `function`: a few plain
    /// instructions cost less than getting here and back.
    pub fn worth_entering(&self, function: usize) -> bool {
        self.compiled(function) && self.long[function]
    }

    /// Whether compiled code should go on calling `function`.
    #[inline]
    pub fn takes(&self, function: usize) -> bool {
        self.compiled(function) && self.returns[function].get() < RETURNS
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

    /// Runs `function`, which is [`Self::compiled`]: [`DONE`], [`FAILED`], or
    /// the instruction from which the VM must go on.
    ///
    /// # Safety
    /// `frame` has the function's registers, its arguments first; the rest of
    /// them own nothing. So do all up to `context.end`. The other parts of
    /// `context` are what they say, and the host's functions can be called.
    pub unsafe fn enter(&self, function: usize, context: &mut Context, frame: *mut V) -> i64 {
        match self.entries[function] {
            Some(entry) => entry(context, frame),
            None => 0,
        }
    }
}

impl Drop for Native {
    fn drop(&mut self) {
        if let Some(module) = self.module.take() {
            // SAFETY: the entries, the only pointers into it, go with it.
            unsafe { module.free_memory() }
        }
    }
}
