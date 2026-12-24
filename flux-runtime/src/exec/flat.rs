//! The VM: runs `flux_ir::flat` code.
//!
//! One loop runs any number of flat calls, each frame a window of one register
//! stack, so a call between two of them does not recurse here. Everything
//! else (a function the JIT compiled, the library, a component's code) goes
//! through the executor, which may come back here with a stack of its own.
//!
//! This is the only module that reads registers and code unchecked. That is
//! sound because [`FlatCode::new`] keeps only functions `flux_ir::flat::verify`
//! accepts, and a frame is entered only once the stack holds all its registers.

use std::sync::Arc;

use flux_ir::flat::{self, Bits, Cmp, FlatFn, Op, Shape, Step, Variant, Wrap};
use flux_value::{ArithError, BitOp, FloatWidth, IntWidth, Name, NumOp, Payload};

use super::native::{Compiled, Went};
use super::place::{self, Key};
use super::values::{
    display_fn_name, extract_variant_payload, index_value, to_runtime, variant_tag_eq,
};
use super::{Executor, Function};
use crate::error::ExecutorError;
use crate::graph::{NodeId, RuntimeValue};

const _: () = assert!(std::mem::size_of::<Op>() == 8);

/// A program's flat code, with what its instructions refer to by number.
pub(super) struct FlatCode {
    fns: Vec<Option<FlatFn>>,
    /// Per function and name in it: the library function, if called directly.
    library: Vec<Vec<Option<flux_std::Direct>>>,
    consts: Vec<RuntimeValue>,
    shapes: Vec<Shape>,
    variants: Vec<Variant>,
    /// Per variant: its value without a payload, made once.
    units: Vec<RuntimeValue>,
    /// Every function, for calls that take another way than [`Way::Here`].
    functions: Vec<Arc<Function>>,
    /// Per function: how a call must treat it.
    ways: Vec<Way>,
    bodies: flat::Bodies,
}

/// How to call a function.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Way {
    /// In a frame of the caller's loop.
    Here,
    /// The JIT compiled it, so a call must offer it that first.
    Native,
    /// An `act fn`: outside a batch, a call is one.
    Act,
    /// Both.
    NativeAct,
    /// Its bytecode is compiled: see [`Compiled`].
    Compiled,
}

/// The modes of [`Executor::run_loop`]. In all but the first, long loops and
/// functions called often go on as compiled code.
const PLAIN: u8 = 0;
pub(super) const COUNTING: u8 = 1;
/// Does one instruction, with all it calls, and leaves the number of the next
/// in the stack.
pub(super) const SINGLE: u8 = 2;

impl FlatCode {
    pub(super) fn new(
        program: &flux_ir::CompiledProgram,
        functions: Vec<Arc<Function>>,
        native: Vec<bool>,
        jit: bool,
    ) -> Result<(Self, Compiled), ExecutorError> {
        // It recurses over expressions, which can nest deeply.
        let flat = stacker::maybe_grow(16 << 20, 64 << 20, || flat::compile(program));
        let flat = flat.map_err(|refused| {
            let name = display_fn_name(&refused.name);
            if refused.too_large {
                ExecutorError::TooLarge(name)
            } else {
                ExecutorError::Invalid(format!("no bytecode for `{name}`"))
            }
        })?;
        for f in flat.fns.iter().flatten() {
            flat::verify(f, &flat).map_err(ExecutorError::Invalid)?;
        }
        // An `act fn` needs more than a call.
        let wanted: Vec<bool> = functions.iter().map(|f| jit && !f.act).collect();
        let compiled = if jit {
            Compiled::new(&flat, &wanted)
        } else {
            Compiled::default()
        };
        let ways = functions
            .iter()
            .zip(native)
            .enumerate()
            .map(|(i, (f, native))| match (native, f.act) {
                _ if compiled.may_take(i) => Way::Compiled,
                _ if compiled.has(i) => Way::Here,
                (false, false) => Way::Here,
                (true, false) => Way::Native,
                (false, true) => Way::Act,
                (true, true) => Way::NativeAct,
            })
            .collect();
        let names = |f: &Option<FlatFn>| {
            f.iter()
                .flat_map(|f| &f.names)
                .map(|n| flux_std::direct(n))
                .collect()
        };
        let unit = |v: &Variant| RuntimeValue::user_enum(v.type_name, v.name, Payload::None);
        let code = Self {
            library: flat.fns.iter().map(names).collect(),
            fns: flat.fns,
            consts: flat.consts.iter().map(to_runtime).collect(),
            shapes: flat.shapes,
            units: flat.variants.iter().map(unit).collect(),
            variants: flat.variants,
            functions,
            ways,
            bodies: flat.bodies,
        };
        Ok((code, compiled))
    }

    /// How many registers function `index` has.
    #[cfg(feature = "jit")]
    pub(super) fn regs(&self, index: usize) -> usize {
        self.fns[index].as_ref().map_or(0, |f| f.regs.into())
    }

    #[cfg(feature = "jit")]
    pub(super) fn params(&self, index: usize) -> usize {
        self.fns[index].as_ref().map_or(0, |f| f.params.into())
    }

    pub(super) fn bodies(&self) -> &flat::Bodies {
        &self.bodies
    }
}

/// Register stacks kept for reuse; deeper nesting allocates beyond this.
const STACKS_KEPT: usize = 64;

/// A caller to come back to.
struct Frame {
    function: u32,
    /// The instruction after the call.
    pc: u32,
    base: u32,
    /// The caller's register for the result.
    d: u16,
}

/// Kept for reuse: an allocation per handler or callback would cost more than
/// a small one takes to run.
#[derive(Default)]
pub(super) struct FlatStack {
    /// Between runs no register holds a shared value.
    pub(super) regs: Vec<RuntimeValue>,
    frames: Vec<Frame>,
    /// After a run of one instruction: the number of the next.
    #[cfg_attr(not(feature = "jit"), allow(dead_code))]
    pub(super) next: usize,
}

#[cfg(feature = "jit")]
impl FlatStack {
    /// Exchanges the first registers with `values`.
    pub(super) fn swap(&mut self, values: &mut [RuntimeValue]) {
        if self.regs.len() < values.len() {
            self.regs.resize(values.len(), RuntimeValue::Unit);
        }
        self.regs[..values.len()].swap_with_slice(values);
    }
}

#[inline(always)]
fn int(n: i64) -> RuntimeValue {
    RuntimeValue::Int {
        width: IntWidth::I64,
        bits: n as u64,
    }
}

#[inline(always)]
fn float(n: f64) -> RuntimeValue {
    RuntimeValue::Float {
        width: FloatWidth::F64,
        bits: n.to_bits(),
    }
}

macro_rules! int64 {
    ($bits:pat) => {
        RuntimeValue::Int {
            width: IntWidth::I64,
            bits: $bits,
        }
    };
}

macro_rules! float64 {
    ($bits:pat) => {
        RuntimeValue::Float {
            width: FloatWidth::F64,
            bits: $bits,
        }
    };
}

/// Holds nothing that must be released.
#[inline(always)]
pub(super) fn is_plain(v: &RuntimeValue) -> bool {
    matches!(
        v,
        RuntimeValue::Int { .. }
            | RuntimeValue::Float { .. }
            | RuntimeValue::Bool(_)
            | RuntimeValue::Char(_)
            | RuntimeValue::Unit
    )
}

/// Drops what a register held.
#[cold]
#[inline(never)]
fn release(v: &mut RuntimeValue) {
    *v = RuntimeValue::Unit;
}

#[inline(always)]
fn copy(v: &RuntimeValue) -> RuntimeValue {
    if is_plain(v) {
        // SAFETY: a plain value owns nothing, so its bytes are a copy of it.
        unsafe { std::ptr::read(v) }
    } else {
        v.clone()
    }
}

/// The cases the loop does not handle itself.
#[inline(never)]
fn arith(op: NumOp, a: &RuntimeValue, b: &RuntimeValue) -> Result<RuntimeValue, ArithError> {
    if let (NumOp::Add, RuntimeValue::String(a), RuntimeValue::String(b)) = (op, a, b) {
        return Ok(RuntimeValue::string(flux_value::concat_strings(a, b)?));
    }
    flux_value::binary(op, a, b)
}

#[inline(always)]
fn holds<T: PartialOrd>(c: Cmp, a: T, b: T) -> bool {
    match c {
        Cmp::Eq => a == b,
        Cmp::Ne => a != b,
        Cmp::Lt => a < b,
        Cmp::Le => a <= b,
        Cmp::Gt => a > b,
        Cmp::Ge => a >= b,
    }
}

#[inline(never)]
fn compare(c: Cmp, a: &RuntimeValue, b: &RuntimeValue) -> bool {
    match c {
        Cmp::Eq => flux_value::values_equal(a, b),
        Cmp::Ne => !flux_value::values_equal(a, b),
        _ => flux_value::compare(a, b).is_some_and(|o| match c {
            Cmp::Lt => o.is_lt(),
            Cmp::Le => o.is_le(),
            Cmp::Gt => o.is_gt(),
            _ => o.is_ge(),
        }),
    }
}

/// What a `for` loop goes over: an array nothing else changes, whose elements
/// it can move out one by one.
fn loop_items(items: RuntimeValue) -> RuntimeValue {
    match items {
        // Shared with the variable it came from: a change to that one copies.
        RuntimeValue::Array(_) => items,
        // A map gives `(key, value)` tuples in key order.
        RuntimeValue::Map(entries) => RuntimeValue::array(
            entries
                .values()
                .map(|(key, value)| RuntimeValue::tuple(vec![key.clone(), value.clone()]))
                .collect(),
        ),
        _ => RuntimeValue::array(Vec::new()),
    }
}

fn next_item(items: &mut RuntimeValue, at: usize) -> Option<RuntimeValue> {
    let RuntimeValue::Array(items) = items else {
        return None;
    };
    let item = items.get(at)?;
    if is_plain(item) {
        return Some(item.clone());
    }
    Some(match Arc::get_mut(items) {
        Some(items) => std::mem::replace(&mut items[at], RuntimeValue::Unit),
        None => items[at].clone(),
    })
}

/// Field `name` of a struct.
#[inline(always)]
fn field(v: &RuntimeValue, (name, hint): (Name, usize)) -> &RuntimeValue {
    let found = match v {
        RuntimeValue::UserStruct(s) => s.fields.named(name, hint),
        _ => None,
    };
    debug_assert!(found.is_some(), "no field `{name}` in {v:?}");
    found.unwrap_or(&RuntimeValue::Unit)
}

/// `a + b` where nothing else needs `a`: a string grows in place, so that
/// building one piece by piece does not copy it each time.
#[inline(never)]
fn append(a: &mut RuntimeValue, b: &RuntimeValue) -> Result<(), ArithError> {
    let (RuntimeValue::String(a), RuntimeValue::String(b)) = (a, b) else {
        return Err(ArithError::Internal);
    };
    if a.len() + b.len() > flux_value::MAX_STRING_LEN {
        return Err(ArithError::AllocationLimit);
    }
    a.push_str(b);
    Ok(())
}

#[inline(never)]
fn new_struct(shape: &Shape, values: &mut [RuntimeValue]) -> RuntimeValue {
    RuntimeValue::user_struct(shape.type_name, shape.fields(values))
}

/// Copies `values` into the registers from `at` on.
#[inline(never)]
fn load(regs: &mut [RuntimeValue], at: usize, values: &[RuntimeValue]) {
    for (reg, value) in regs[at..].iter_mut().zip(values) {
        *reg = copy(value);
    }
}

/// Moves `values` to the end of the array `items`.
#[inline(never)]
fn extend(items: &mut RuntimeValue, values: &mut [RuntimeValue]) {
    if let RuntimeValue::Array(items) = items {
        let values = values.iter_mut();
        Arc::make_mut(items).extend(values.map(|v| std::mem::replace(v, RuntimeValue::Unit)));
    }
}

#[inline(never)]
fn new_closure(function: Name, captured: &mut [RuntimeValue]) -> RuntimeValue {
    let captured = captured
        .iter_mut()
        .map(|v| std::mem::replace(v, RuntimeValue::Unit))
        .collect();
    RuntimeValue::Closure(Arc::new(flux_value::ClosureValue { function, captured }))
}

#[inline(never)]
fn new_enum(variant: Variant, payload: Payload) -> RuntimeValue {
    RuntimeValue::user_enum(variant.type_name, variant.name, payload)
}

#[inline]
fn is_variant(v: &RuntimeValue, name: &Name) -> bool {
    match v {
        RuntimeValue::UserEnum(e) => e.variant == *name,
        other => variant_tag_eq(Some(other), name),
    }
}

/// Field `name` of what a variant carries.
#[inline(never)]
fn payload_field(v: &RuntimeValue, (name, hint): (Name, usize)) -> RuntimeValue {
    if let RuntimeValue::UserEnum(e) = v {
        if let Payload::Fields(fields) = &e.payload {
            if let Some(v) = fields.named(name, hint) {
                return v.clone();
            }
        }
    }
    extract_variant_payload(Some(v), Some(&name))
}

/// The part of `root` that `steps` reach through `keys`, ready to be
/// changed; `None` if something other than arrays and structs is on the way.
fn find_place<'a>(
    root: &'a mut RuntimeValue,
    steps: &[Step],
    mut keys: &[RuntimeValue],
    f: &FlatFn,
) -> Result<Option<&'a mut RuntimeValue>, ArithError> {
    let mut part = root;
    for step in steps {
        part = match (step, part) {
            (Step::Field(n), RuntimeValue::UserStruct(s)) => {
                let n = usize::from(*n);
                let names = s.fields.names();
                let Some(at) = names.position(f.names[n], usize::from(f.hints[n])) else {
                    return Ok(None);
                };
                Arc::make_mut(s)
                    .fields
                    .at_mut(at)
                    .ok_or(ArithError::Internal)?
            }
            (Step::Index, RuntimeValue::Array(items)) => {
                let Some((key, rest)) = keys.split_first() else {
                    return Err(ArithError::Internal);
                };
                keys = rest;
                let at = match key {
                    &int64!(at) => Some(at as i64),
                    key => key.as_int(),
                };
                let at = at
                    .and_then(|at| usize::try_from(at).ok())
                    .filter(|&at| at < items.len())
                    .ok_or(ArithError::IndexOutOfBounds)?;
                &mut Arc::make_mut(items)[at]
            }
            _ => return Ok(None),
        };
    }
    Ok(Some(part))
}

/// The part of `root` that `steps` reach through `keys`.
fn part_of(
    root: &RuntimeValue,
    steps: &[Step],
    keys: &[RuntimeValue],
    f: &FlatFn,
) -> Result<RuntimeValue, ArithError> {
    match (steps, root, keys) {
        ([Step::Index], RuntimeValue::Array(items), [int64!(at)]) => usize::try_from(*at as i64)
            .ok()
            .and_then(|at| items.get(at))
            .map(copy)
            .ok_or(ArithError::IndexOutOfBounds),
        _ => place::get(root, &path_of(steps, keys, f)),
    }
}

/// Replaces a part [`find_place`] does not reach.
#[inline(never)]
fn set_place(
    root: &mut RuntimeValue,
    steps: &[Step],
    keys: &[RuntimeValue],
    value: RuntimeValue,
    f: &FlatFn,
) -> Result<(), ArithError> {
    place::update(root, &path_of(steps, keys, f), value)
}

fn path_of<'a>(steps: &[Step], keys: &[RuntimeValue], f: &'a FlatFn) -> Vec<Key<'a>> {
    let mut keys = keys.iter();
    steps
        .iter()
        .filter_map(|step| {
            Some(match step {
                Step::Index => Key::Index(keys.next()?.clone()),
                Step::Field(n) => Key::Field(&f.names[usize::from(*n)]),
            })
        })
        .collect()
}

impl Executor {
    /// Runs function or other body `index`. The caller
    /// has counted the call; `args` are as many as its parameters.
    pub(super) fn run_flat(&mut self, index: usize, args: &[RuntimeValue]) -> RuntimeValue {
        let mut stack = self.flat_stacks.pop().unwrap_or_default();
        let value = if self.compiled.may_take(index) && self.compiled.calls(index) {
            self.run_compiled_on(&mut stack, index, args, &[])
        } else {
            self.run_flat_on(&mut stack, index, args, &[])
        };
        self.keep_flat_stack(stack);
        value
    }

    pub(super) fn keep_flat_stack(&mut self, stack: FlatStack) {
        if self.flat_stacks.len() < STACKS_KEPT {
            self.flat_stacks.push(stack);
        }
    }

    /// Whether a call of function `callee` takes a
    /// frame of the running loop.
    #[inline(always)]
    pub(super) fn calls_here<const MODE: u8>(&self, code: &FlatCode, callee: usize) -> bool {
        // Compiled code that failed once is not tried again.
        match code.ways[callee] {
            Way::Here => true,
            Way::Native => self.vm_only,
            Way::Act => self.in_batch(),
            Way::NativeAct => self.vm_only && self.in_batch(),
            Way::Compiled => MODE == PLAIN || !self.compiled.calls(callee),
        }
    }

    /// The function that calling `callee` with `argc` arguments runs, if a
    /// frame of the running loop can hold it.
    #[inline(never)]
    fn function_of<'a>(
        &self,
        code: &'a FlatCode,
        callee: &RuntimeValue,
        argc: usize,
    ) -> Option<(usize, &'a FlatFn)> {
        let (name, captured) = match callee {
            RuntimeValue::String(name) => (name.as_str(), 0),
            RuntimeValue::Closure(c) => (&*c.function, c.captured.len()),
            _ => return None,
        };
        let index = self.functions.get(name)?.index;
        let f = code.fns.get(index)?.as_ref()?;
        let fits = usize::from(f.params) == argc + captured;
        (fits && self.calls_here::<COUNTING>(code, index)).then_some((index, f))
    }

    /// The graph node an instruction names; without one, raises an error.
    #[inline]
    fn node_at(&mut self, own: bool, n: u16) -> Option<NodeId> {
        if !own {
            return Some(NodeId(n.into()));
        }
        let id = self.own_node(n.into());
        if id.is_none() {
            let name = self.program.nodes[usize::from(n)].name.clone();
            self.unbound(&name);
        }
        id
    }

    #[inline(never)]
    fn write_node(&mut self, own: bool, n: u16, value: RuntimeValue) {
        if let Some(id) = self.node_at(own, n) {
            self.set_source_node(id, value);
        }
    }

    /// The part of a source that `place` names.
    #[inline(never)]
    fn source_part(
        &mut self,
        place: &flat::Place,
        keys: &[RuntimeValue],
        f: &FlatFn,
    ) -> Result<RuntimeValue, ArithError> {
        let source = place.source.and_then(|s| self.node_at(s.own, s.n));
        let id = source.ok_or(ArithError::Internal)?;
        part_of(self.graph.get(id), &place.steps, keys, f)
    }

    /// Replaces the part of a source that `place` names. The source lets go
    /// of its value while that happens, so it is changed in place rather
    /// than copied; it gets it back either way.
    #[inline(never)]
    fn set_source_part(
        &mut self,
        place: &flat::Place,
        keys: &[RuntimeValue],
        value: RuntimeValue,
        f: &FlatFn,
    ) -> Result<(), ArithError> {
        let source = place.source.and_then(|s| self.node_at(s.own, s.n));
        let id = source.ok_or(ArithError::Internal)?;
        let held = &mut self.graph.nodes[id.0 as usize].value;
        let mut root = std::mem::replace(held, RuntimeValue::Unit);
        let result = match find_place(&mut root, &place.steps, keys, f) {
            Ok(Some(part)) => {
                *part = value;
                Ok(())
            }
            Ok(None) => set_place(&mut root, &place.steps, keys, value, f),
            Err(e) => Err(e),
        };
        match result {
            Ok(()) => self.set_source_node(id, root),
            Err(_) => self.graph.nodes[id.0 as usize].value = root,
        }
        result
    }

    /// The current value of a reactive value, recording that it was read;
    /// `None` after a runtime error.
    #[inline(never)]
    fn read_node(&mut self, own: bool, n: u16) -> Option<&RuntimeValue> {
        let id = self.node_at(own, n)?;
        self.record_dep(id);
        self.refresh(id);
        if self.trap.is_some() {
            return None;
        }
        Some(self.graph.get(id))
    }

    /// Runs compiled function `index` on registers of the caller's; `more`
    /// are arguments that follow `args`.
    pub(super) fn run_compiled_on(
        &mut self,
        stack: &mut FlatStack,
        index: usize,
        args: &[RuntimeValue],
        more: &[RuntimeValue],
    ) -> RuntimeValue {
        let regs = &mut stack.regs;
        if regs.len() < args.len() + more.len() {
            regs.resize(args.len() + more.len(), RuntimeValue::Unit);
        }
        load(regs, 0, args);
        load(regs, args.len(), more);
        self.run_compiled(regs, 0, index).unwrap_or_else(|| {
            regs.clear();
            RuntimeValue::Unit
        })
    }

    /// Adds function `function`, which runs or called at instruction
    /// `next - 1`, to the trace of the current error.
    pub(super) fn name_frame(&mut self, function: usize, next: usize) {
        let code = Arc::clone(&self.flat);
        let Some(f) = &code.fns[function] else {
            return;
        };
        if let Some(err) = &mut self.trap {
            if err.pending_loc.is_none() {
                err.pending_loc = f.locs[next - 1];
            }
        }
        // Whoever started another body names it.
        if function < code.functions.len() {
            self.push_trace_frame(display_fn_name(&f.name), None);
        }
    }

    /// [`Self::run_flat`] on registers of the caller's; `more` are arguments
    /// that follow `args`.
    pub(super) fn run_flat_on(
        &mut self,
        stack: &mut FlatStack,
        index: usize,
        args: &[RuntimeValue],
        more: &[RuntimeValue],
    ) -> RuntimeValue {
        if self.compiled.turns().is_some() {
            self.run_loop::<COUNTING>(stack, index, 0, args, more)
        } else {
            self.run_loop::<PLAIN>(stack, index, 0, args, more)
        }
    }

    /// Runs from instruction `start` on, whose registers are set when it is
    /// not the first. `MODE` is [`PLAIN`], [`COUNTING`], or [`SINGLE`].
    pub(super) fn run_loop<const MODE: u8>(
        &mut self,
        stack: &mut FlatStack,
        index: usize,
        start: usize,
        args: &[RuntimeValue],
        more: &[RuntimeValue],
    ) -> RuntimeValue {
        let code = Arc::clone(&self.flat);
        let code = &*code;
        let FlatStack { regs, frames, next } = stack;
        let Some(mut f) = code.fns[index].as_ref() else {
            return RuntimeValue::Unit;
        };
        let mut function = index;
        if regs.len() < usize::from(f.regs) {
            regs.resize(usize::from(f.regs), RuntimeValue::Unit);
        }
        load(regs, 0, args);
        load(regs, args.len(), more);
        let mut base = 0usize;
        // The frame's first register. Derived again whenever `regs` may have
        // moved; between those points nothing else touches `regs`.
        let mut frame = regs.as_mut_ptr();
        // The next instruction.
        // SAFETY: `start` is 0 or an instruction compiled code came to.
        let mut ip = unsafe { f.code.as_ptr().add(start) };
        let mut done = false;
        // Turns of loops until one counts as hot.
        let every = match MODE {
            PLAIN => u32::MAX,
            _ => self.compiled.turns().unwrap_or(u32::MAX),
        };
        let mut turns = every;
        // Whether the current error names the function that runs.
        let mut named = false;

        // SAFETY (both): `verify` bounds every register by `f.regs` and every
        // jump by `f.code`, the last instruction does not fall through, and
        // `base + f.regs <= regs.len()` whenever `f` runs.
        macro_rules! r {
            ($r:expr) => {
                *unsafe { &mut *frame.add(usize::from($r)) }
            };
        }
        // Two reads may name one register, so a read borrows it shared.
        // Writes a register. What it held is dropped first, out of the way:
        // nearly always there is nothing to drop.
        macro_rules! put {
            ($r:expr, $v:expr) => {{
                let v = $v;
                let slot: *mut RuntimeValue = &mut r!($r);
                // SAFETY: `slot` is valid; a plain value needs no drop, so
                // overwriting it without one is the same assignment.
                unsafe {
                    if !is_plain(&*slot) {
                        release(&mut *slot);
                    }
                    slot.write(v);
                }
            }};
        }
        // Numbers go straight into the register, and are read and copied
        // field by field. A value put together elsewhere and then moved
        // whole is stored in two pieces and loaded in one, which makes the
        // processor wait for the stores: that took half the running time.
        macro_rules! put_with {
            ($r:expr, $n:expr, $make:expr) => {{
                let n = $n;
                let slot: *mut RuntimeValue = &mut r!($r);
                // SAFETY: as in `put`.
                unsafe {
                    if !is_plain(&*slot) {
                        release(&mut *slot);
                    }
                    slot.write($make(n));
                }
            }};
        }
        macro_rules! put_int {
            ($r:expr, $n:expr) => {
                put_with!($r, $n, int)
            };
        }
        macro_rules! put_float {
            ($r:expr, $n:expr) => {
                put_with!($r, $n, float)
            };
        }
        // Writes a copy of the value behind a reference.
        macro_rules! put_copy {
            ($r:expr, $v:expr) => {
                match $v {
                    &int64!(n) => put_int!($r, n as i64),
                    &float64!(n) => put_float!($r, f64::from_bits(n)),
                    v => put!($r, copy(v)),
                }
            };
        }
        // Stores the value of a register into a part of another value.
        macro_rules! store {
            ($part:expr, $v:expr) => {
                match &at!($v) {
                    &int64!(n) => *$part = int(n as i64),
                    &float64!(n) => *$part = float(f64::from_bits(n)),
                    _ => *$part = value!($v),
                }
            };
        }
        macro_rules! goto {
            ($t:expr) => {
                // SAFETY: `verify` bounds every jump by `f.code`; a caller's
                // `pc` came from its own code.
                ip = unsafe { f.code.as_ptr().add($t as usize) }
            };
        }
        macro_rules! pc {
            () => {
                // SAFETY: `ip` points into `f.code`, or one past its end.
                unsafe { ip.offset_from(f.code.as_ptr()) as usize }
            };
        }
        macro_rules! at {
            ($r:expr) => {
                *unsafe { &*frame.add(usize::from($r)) }
            };
        }
        // A field's name, with where it probably is.
        macro_rules! name {
            ($n:expr) => {{
                let n = usize::from($n);
                (f.names[n], usize::from(f.hints[n]))
            }};
        }
        macro_rules! span {
            ($a:expr, $n:expr) => {
                unsafe { std::slice::from_raw_parts_mut(frame.add(usize::from($a)), $n) }
            };
        }
        macro_rules! take {
            ($r:expr) => {{
                let slot: *mut RuntimeValue = &mut r!($r);
                // SAFETY: `slot` is valid, and its value moves out once.
                unsafe {
                    let v = slot.read();
                    slot.write(RuntimeValue::Unit);
                    v
                }
            }};
        }
        // A temporary is moved out, a local copied.
        macro_rules! value {
            ($r:expr) => {
                if $r >= f.locals {
                    take!($r)
                } else {
                    copy(&at!($r))
                }
            };
        }
        // Releases a temporary an instruction has only looked at.
        macro_rules! release {
            ($r:expr) => {
                if $r >= f.locals && !is_plain(&at!($r)) {
                    put!($r, RuntimeValue::Unit);
                }
            };
        }
        // Leaves the loop with a runtime error.
        macro_rules! fail {
            ($e:expr) => {{
                self.raise($e);
                break;
            }};
        }
        // Starts a frame of function `$callee` whose first registers are the
        // caller's from `$a` on.
        macro_rules! enter {
            ($callee:expr, $next:expr, $a:expr, $d:expr) => {{
                self.call_depth += 1;
                frames.push(Frame {
                    function: function as u32,
                    pc: pc!() as u32,
                    base: base as u32,
                    d: $d,
                });
                base += usize::from($a);
                function = $callee;
                f = $next;
                ip = f.code.as_ptr();
                let need = base + usize::from(f.regs);
                if need > regs.len() {
                    regs.resize(need.max(regs.len() * 2), RuntimeValue::Unit);
                }
                // SAFETY: `base + f.regs <= regs.len()` from here on.
                frame = unsafe { regs.as_mut_ptr().add(base) };
            }};
        }
        // Moves the `$n` values from `$a` on into a vector.
        macro_rules! collect {
            ($a:expr, $n:expr) => {
                span!($a, $n)
                    .iter_mut()
                    .map(|v| std::mem::replace(v, RuntimeValue::Unit))
                    .collect::<Vec<_>>()
            };
        }
        // Leaves the loop if what just ran raised an error.
        macro_rules! check {
            () => {
                if self.trap.is_some() {
                    break;
                }
            };
        }
        // Goes back to the caller with `$value`, or out with it.
        macro_rules! leave {
            ($value:expr, $make:expr, $put:ident) => {{
                let value = $value;
                for &reg in &f.release {
                    if !is_plain(&at!(reg)) {
                        release(&mut r!(reg));
                    }
                }
                let Some(caller) = frames.pop() else {
                    return $make(value);
                };
                self.call_depth -= 1;
                function = caller.function as usize;
                base = caller.base as usize;
                let Some(back) = code.fns[function].as_ref() else {
                    return $make(value);
                };
                f = back;
                goto!(caller.pc);
                // SAFETY: the caller's frame fitted when it was entered, and
                // `regs` never shrinks while code runs.
                frame = unsafe { regs.as_mut_ptr().add(base) };
                $put!(caller.d, value)
            }};
        }
        // Goes to instruction `$t` of the function. Back, that is a turn of a
        // loop; after many, compiled code may take over.
        macro_rules! jump {
            ($t:expr) => {{
                let t = $t as usize;
                // On its own, so that the plain loop has none of it even
                // before it is optimized.
                if MODE != PLAIN {
                    let back = t < pc!();
                    goto!(t);
                    if back {
                        turns -= 1;
                        if turns == 0 {
                            turns = every;
                            let went = self.hot_loop(regs, base, function, t);
                            // SAFETY: as in `enter`; `regs` may have moved.
                            frame = unsafe { regs.as_mut_ptr().add(base) };
                            match went {
                                Went::On(next) => goto!(next),
                                Went::Done(v) => leave!(v, std::convert::identity, put),
                                Went::Failed => {
                                    named = true;
                                    break;
                                }
                            }
                        }
                    }
                } else {
                    goto!(t);
                }
            }};
        }
        macro_rules! set {
            ($d:expr, $result:expr) => {
                match $result {
                    Ok(v) => put!($d, v),
                    Err(e) => fail!(e),
                }
            };
        }
        macro_rules! arith {
            ($op:ident, $d:expr, $a:expr, $b:expr, $checked:ident, $float:tt) => {
                match (&at!($a), &at!($b)) {
                    (&int64!(x), &int64!(y)) => match (x as i64).$checked(y as i64) {
                        Some(n) => put_int!($d, n),
                        // Also a zero divisor: the shared rules tell them apart.
                        None => set!($d, flux_value::binary_i64(NumOp::$op, x as i64, y as i64)),
                    },
                    (&float64!(x), &float64!(y)) => {
                        put_float!($d, f64::from_bits(x) $float f64::from_bits(y))
                    }
                    (a, b) => {
                        let result = arith(NumOp::$op, a, b);
                        release!($a);
                        release!($b);
                        set!($d, result)
                    }
                }
            };
        }
        macro_rules! test {
            ($c:expr, $a:expr, $b:expr) => {
                match (&at!($a), &at!($b)) {
                    (&int64!(x), &int64!(y)) => holds($c, x as i64, y as i64),
                    (&float64!(x), &float64!(y)) => holds($c, f64::from_bits(x), f64::from_bits(y)),
                    (a, b) => {
                        let result = compare($c, a, b);
                        release!($a);
                        release!($b);
                        result
                    }
                }
            };
        }
        macro_rules! test_small {
            ($c:expr, $a:expr, $k:expr) => {
                match &at!($a) {
                    &int64!(x) => holds($c, x as i64, i64::from($k)),
                    a => compare($c, a, &int(i64::from($k))),
                }
            };
        }

        loop {
            if MODE == SINGLE {
                if done && frames.is_empty() {
                    *next = pc!();
                    return RuntimeValue::Unit;
                }
                done = true;
            }
            // SAFETY: see above.
            let op = unsafe { &*ip };
            // At most one past the end.
            ip = unsafe { ip.add(1) };
            // Through the reference: each arm loads the operands it has, and
            // the registers stay free for `ip` and `frame`.
            match *op {
                Op::Copy { d, a } => {
                    put_copy!(d, &at!(a))
                }
                Op::Take { d, a } => match &at!(a) {
                    v if is_plain(v) => put_copy!(d, v),
                    _ => put!(d, take!(a)),
                },
                Op::Drop { a, n } => span!(a, usize::from(n)).fill(RuntimeValue::Unit),
                Op::Small { d, k } => put_int!(d, i64::from(k)),
                Op::Const { d, k } => put!(d, code.consts[k as usize].clone()),

                Op::Add { d, a, b } => match (&at!(a), &at!(b)) {
                    // Only a string's owner may be written: a temporary, or
                    // the variable the result goes to.
                    (RuntimeValue::String(_), RuntimeValue::String(_))
                        if (a >= f.locals || a == d) && a != b =>
                    {
                        if let Err(e) = append(&mut r!(a), &at!(b)) {
                            fail!(e)
                        }
                        release!(b);
                        if a != d {
                            let v = take!(a);
                            put!(d, v);
                        }
                    }
                    _ => arith!(Add, d, a, b, checked_add, +),
                },
                Op::Sub { d, a, b } => arith!(Sub, d, a, b, checked_sub, -),
                Op::Mul { d, a, b } => arith!(Mul, d, a, b, checked_mul, *),
                Op::Div { d, a, b } => arith!(Div, d, a, b, checked_div, /),
                Op::Rem { d, a, b } => arith!(Rem, d, a, b, checked_rem, %),
                Op::AddSmall { d, a, k } => match &at!(a) {
                    &int64!(x) => match (x as i64).checked_add(i64::from(k)) {
                        Some(n) => put_int!(d, n),
                        None => fail!(ArithError::Overflow),
                    },
                    a => set!(d, arith(NumOp::Add, a, &int(i64::from(k)))),
                },
                Op::SubSmall { d, a, k } => match &at!(a) {
                    &int64!(x) => match (x as i64).checked_sub(i64::from(k)) {
                        Some(n) => put_int!(d, n),
                        None => fail!(ArithError::Overflow),
                    },
                    a => set!(d, arith(NumOp::Sub, a, &int(i64::from(k)))),
                },
                Op::Neg { d, a } => match &at!(a) {
                    &float64!(x) => put_float!(d, -f64::from_bits(x)),
                    a => set!(d, flux_value::negate(a)),
                },
                Op::Not { d, a } => {
                    let v = at!(a).as_bool().unwrap_or(false);
                    put!(d, RuntimeValue::Bool(!v));
                }
                Op::Bits { op, d, a, b } => {
                    let op = match op {
                        Bits::And => BitOp::And,
                        Bits::Or => BitOp::Or,
                        Bits::Xor => BitOp::Xor,
                        Bits::Shl => BitOp::Shl,
                        Bits::Shr => BitOp::Shr,
                    };
                    set!(d, flux_value::bitwise(op, &at!(a), &at!(b)))
                }
                Op::BitNot { d, a } => set!(d, flux_value::bit_not(&at!(a))),
                Op::Compare { c, d, a, b } => {
                    let v = test!(c, a, b);
                    put!(d, RuntimeValue::Bool(v));
                }
                Op::ToInt { d, a } => match &at!(a) {
                    &int64!(x) => put_int!(d, x as i64),
                    a => set!(d, flux_value::cast(a, "Int64")),
                },
                Op::ToFloat { d, a } => match &at!(a) {
                    &int64!(x) => put_float!(d, x as i64 as f64),
                    &float64!(x) => put_float!(d, f64::from_bits(x)),
                    a => set!(d, flux_value::cast(a, "Float64")),
                },
                Op::Cast { d, a, ty } => {
                    let v = flux_value::cast(&at!(a), &f.names[usize::from(ty)]);
                    release!(a);
                    set!(d, v)
                }

                Op::Jump { t } => jump!(t),
                Op::JumpIf { when, a, t } => {
                    if at!(a).as_bool().unwrap_or(false) == when {
                        jump!(t);
                    }
                }
                Op::JumpCmp { c, a, b, t } => {
                    if test!(c, a, b) {
                        jump!(t);
                    }
                }
                Op::JumpNot { c, a, b, t } => {
                    if !test!(c, a, b) {
                        jump!(t);
                    }
                }
                Op::JumpCmpSmall { c, a, k, t } => {
                    if test_small!(c, a, k) {
                        jump!(t);
                    }
                }
                Op::JumpNotSmall { c, a, k, t } => {
                    if !test_small!(c, a, k) {
                        jump!(t);
                    }
                }

                Op::Array { d, a, n } => {
                    let items = span!(a, usize::from(n))
                        .iter_mut()
                        .map(|v| std::mem::replace(v, RuntimeValue::Unit))
                        .collect();
                    put!(d, RuntimeValue::array(items));
                }
                Op::Extend { d, a, n } => {
                    extend(&mut r!(d), span!(a, usize::from(n)));
                }
                Op::Index { d, a, i } => {
                    if let (RuntimeValue::Array(items), &int64!(at)) = (&at!(a), &at!(i)) {
                        let at = usize::try_from(at as i64).ok();
                        match at.and_then(|at| items.get(at)) {
                            Some(v) => put_copy!(d, v),
                            None => fail!(ArithError::IndexOutOfBounds),
                        }
                    } else {
                        let found = index_value(&at!(a), &at!(i));
                        release!(i);
                        set!(d, found)
                    }
                }
                Op::SetIndex { a, i, v } => {
                    match (&mut r!(a), &at!(i)) {
                        (RuntimeValue::Array(items), &int64!(at)) => {
                            let at = usize::try_from(at as i64)
                                .ok()
                                .filter(|&at| at < items.len());
                            let Some(at) = at else {
                                fail!(ArithError::IndexOutOfBounds)
                            };
                            store!(&mut Arc::make_mut(items)[at], v);
                        }
                        (root, i) => {
                            let v = value!(v);
                            if let Err(e) = place::update(root, &[Key::Index(i.clone())], v) {
                                fail!(e)
                            }
                        }
                    }
                    release!(i);
                }
                Op::Push { a, v } => {
                    if let RuntimeValue::Array(items) = &mut r!(a) {
                        if items.len() as u64 >= flux_value::MAX_COLLECTION_LEN {
                            fail!(ArithError::AllocationLimit)
                        }
                        let items = Arc::make_mut(items);
                        match at!(v) {
                            int64!(n) => items.push(int(n as i64)),
                            float64!(n) => items.push(float(f64::from_bits(n))),
                            _ => items.push(value!(v)),
                        }
                    } else {
                        let args = [take!(a), value!(v)];
                        let result = self.call_function("push", &args);
                        if self.trap.is_some() {
                            break;
                        }
                        put!(a, result);
                    }
                }
                Op::Len { d, a } => {
                    if let RuntimeValue::Array(items) = &at!(a) {
                        let n = items.len() as i64;
                        put_int!(d, n);
                    } else {
                        let result = self.call_function("len", span!(a, 1));
                        if self.trap.is_some() {
                            break;
                        }
                        put!(d, result);
                    }
                }
                Op::Sqrt { d, a } => {
                    if let &float64!(x) = &at!(a) {
                        put_float!(d, f64::from_bits(x).sqrt());
                    } else {
                        let result = self.call_function("sqrt", span!(a, 1));
                        if self.trap.is_some() {
                            break;
                        }
                        put!(d, result);
                    }
                }
                Op::Struct { d, a, s } => {
                    let shape = &code.shapes[usize::from(s)];
                    put!(d, new_struct(shape, span!(a, shape.order.len())));
                }
                Op::Field { d, a, f: name } => {
                    put_copy!(d, field(&at!(a), name!(name)))
                }
                Op::IndexField { f: name, d, a, i } => {
                    let name = name!(name);
                    if let (RuntimeValue::Array(items), &int64!(at)) = (&at!(a), &at!(i)) {
                        let at = usize::try_from(at as i64).ok();
                        match at.and_then(|at| items.get(at)) {
                            Some(v) => put_copy!(d, field(v, name)),
                            None => fail!(ArithError::IndexOutOfBounds),
                        }
                    } else {
                        let found = index_value(&at!(a), &at!(i));
                        release!(i);
                        set!(d, found.map(|v| field(&v, name).clone()))
                    }
                }
                Op::SetPlace { p, a, i, v } => {
                    let place = &f.places[usize::from(p)];
                    let keys = span!(i, place.keys());
                    let result = match find_place(&mut r!(a), &place.steps, keys, f) {
                        Ok(Some(part)) => {
                            store!(part, v);
                            Ok(())
                        }
                        Ok(None) => set_place(&mut r!(a), &place.steps, keys, value!(v), f),
                        Err(e) => Err(e),
                    };
                    if i >= f.locals {
                        for key in keys.iter_mut().filter(|k| !is_plain(k)) {
                            *key = RuntimeValue::Unit;
                        }
                    }
                    if let Err(e) = result {
                        fail!(e)
                    }
                }

                Op::Variant { d, e } => {
                    let v = code.units[usize::from(e)].clone();
                    put!(d, v);
                }
                Op::Enum { d, a, e } => {
                    let payload = Payload::One(value!(a));
                    put!(d, new_enum(code.variants[usize::from(e)], payload));
                }
                Op::EnumFields { d, a, e } => {
                    let variant = code.variants[usize::from(e)];
                    if let Some(shape) = variant.fields {
                        let shape = &code.shapes[usize::from(shape)];
                        let values = span!(a, shape.order.len());
                        let fields = Payload::Fields(shape.fields(values));
                        put!(d, new_enum(variant, fields));
                    }
                }
                Op::Wrap { w, d, a } => {
                    let v = Box::new(value!(a));
                    put!(
                        d,
                        match w {
                            Wrap::Some => RuntimeValue::Option(Some(v)),
                            Wrap::Ok => RuntimeValue::Ok(v),
                            Wrap::Err => RuntimeValue::Err(v),
                        }
                    );
                }
                Op::IsVariant { d, a, n } => {
                    let v = is_variant(&at!(a), &f.names[usize::from(n)]);
                    put!(d, RuntimeValue::Bool(v));
                }
                Op::JumpVariant { when, a, n, t } => {
                    let is = is_variant(&at!(a), &f.names[usize::from(n)]);
                    release!(a);
                    if is == when {
                        jump!(t);
                    }
                }
                Op::Payload { d, a } => {
                    let v = extract_variant_payload(Some(&at!(a)), None);
                    put!(d, v);
                }
                Op::PayloadField { d, a, f: name } => {
                    let v = payload_field(&at!(a), name!(name));
                    put!(d, v);
                }
                Op::Unwrap { a, t } => match take!(a) {
                    RuntimeValue::Ok(v) | RuntimeValue::Option(Some(v)) => {
                        put!(a, *v);
                        jump!(t);
                    }
                    failed => put!(a, failed),
                },

                Op::ForStart { a } => {
                    let items = loop_items(take!(a));
                    put!(a, items);
                    put_int!(a + 1, 0);
                }
                Op::ForNext { d, a, t } => {
                    let at = match at!(a + 1) {
                        int64!(at) => at as usize,
                        _ => usize::MAX,
                    };
                    if let Some(item) = next_item(&mut r!(a), at) {
                        put_int!(a + 1, at as i64 + 1);
                        put!(d, item);
                        jump!(t);
                    }
                }

                Op::Call { d, a, f: callee } => {
                    let callee = usize::from(callee);
                    match &code.fns[callee] {
                        Some(next) if self.calls_here::<MODE>(code, callee) => {
                            if self.call_depth >= flux_value::MAX_CALL_DEPTH {
                                fail!(ArithError::CallDepthExceeded)
                            }
                            enter!(callee, next, a, d);
                        }
                        Some(_) if MODE != PLAIN && code.ways[callee] == Way::Compiled => {
                            if self.call_depth >= flux_value::MAX_CALL_DEPTH {
                                fail!(ArithError::CallDepthExceeded)
                            }
                            self.call_depth += 1;
                            let result = self.run_compiled(regs, base + usize::from(a), callee);
                            self.call_depth -= 1;
                            // SAFETY: as in `enter`; `regs` may have moved.
                            frame = unsafe { regs.as_mut_ptr().add(base) };
                            match result {
                                Some(v) => put!(d, v),
                                None => break,
                            }
                        }
                        _ => {
                            let func = &code.functions[callee];
                            let args = span!(a, func.params.len());
                            let result = self.call_user(&func.name, func, args);
                            args.fill(RuntimeValue::Unit);
                            if self.trap.is_some() {
                                break;
                            }
                            put!(d, result);
                        }
                    }
                }
                Op::CallNamed { argc, d, a, name } => {
                    let args = span!(a, usize::from(argc));
                    let result = self.call_function(&f.names[usize::from(name)], args);
                    args.fill(RuntimeValue::Unit);
                    if self.trap.is_some() {
                        break;
                    }
                    put!(d, result);
                }
                Op::Library { argc, d, a, name } => {
                    let args = span!(a, usize::from(argc));
                    let name = usize::from(name);
                    let direct = code.library[function][name].and_then(|call| call(args));
                    let result = match direct {
                        Some(value) => value,
                        None => self.call_library(&f.names[name], args),
                    };
                    args.fill(RuntimeValue::Unit);
                    if self.trap.is_some() {
                        break;
                    }
                    put!(d, result);
                }

                Op::Closure { count, d, a, n } => {
                    let captured = span!(a, usize::from(count));
                    put!(d, new_closure(f.names[usize::from(n)], captured));
                }
                Op::CallValue { argc, d, a } => {
                    let callee = take!(a);
                    let argc = usize::from(argc);
                    let target = self.function_of(code, &callee, argc);
                    if let Some((index, next)) = target {
                        if self.call_depth >= flux_value::MAX_CALL_DEPTH {
                            fail!(ArithError::CallDepthExceeded)
                        }
                        enter!(index, next, a + 1, d);
                        // Its captures follow its own parameters.
                        if let RuntimeValue::Closure(closure) = &callee {
                            load(regs, base + argc, &closure.captured);
                            // SAFETY: as in `enter`; `regs` was borrowed.
                            frame = unsafe { regs.as_mut_ptr().add(base) };
                        }
                    } else {
                        let Some(mut callback) = self.callback(&callee, argc) else {
                            fail!(ArithError::Internal)
                        };
                        let args = span!(a + 1, argc);
                        let result = self.call_callback(&mut callback, args);
                        args.fill(RuntimeValue::Unit);
                        check!();
                        put!(d, result);
                    }
                }

                Op::Read { own, d, n } => match self.read_node(own, n) {
                    Some(v) => put_copy!(d, v),
                    None => break,
                },
                Op::Write { own, a, n } => {
                    let v = value!(a);
                    self.write_node(own, n, v);
                    check!();
                }
                Op::LetGo { own, a, n } => {
                    let Some(id) = self.node_at(own, n) else {
                        break;
                    };
                    self.let_go(id, Some(&at!(a)));
                }
                Op::SourcePart { d, p, i } => {
                    let place = &f.places[usize::from(p)];
                    let part = self.source_part(place, span!(i, place.keys()), f);
                    set!(d, part)
                }
                Op::SetSource { p, i, v } => {
                    let place = &f.places[usize::from(p)];
                    let v = value!(v);
                    let keys = span!(i, place.keys());
                    let result = self.set_source_part(place, keys, v, f);
                    if i >= f.locals {
                        for key in keys.iter_mut().filter(|k| !is_plain(k)) {
                            *key = RuntimeValue::Unit;
                        }
                    }
                    if let Err(e) = result {
                        fail!(e)
                    }
                    check!();
                }
                Op::Emit { argc, a, n } => {
                    let values = collect!(a, usize::from(argc));
                    self.emit_values(&f.names[usize::from(n)], values);
                    check!();
                }

                Op::Member { d, a, n } => {
                    let v = self.read_member_at(&at!(a), usize::from(n));
                    check!();
                    put!(d, v);
                }
                Op::Construct { argc, d, a, t } => {
                    let args = collect!(a, usize::from(argc));
                    let v = self.construct(usize::from(t), args);
                    check!();
                    put!(d, v);
                }
                Op::CallMember { d, a, f: callee } => {
                    let func = &code.functions[usize::from(callee)];
                    let args = span!(a, func.params.len() + 1);
                    let result = self.call_member_fn(func, args);
                    args.fill(RuntimeValue::Unit);
                    check!();
                    put!(d, result);
                }
                Op::EmitMember { argc, a, n } => {
                    let values = collect!(a, usize::from(argc) + 1);
                    self.emit_member(&f.names[usize::from(n)], values);
                    check!();
                }
                // A number is read before its register can be reused.
                Op::Return { a } => match at!(a) {
                    int64!(n) => leave!(n as i64, int, put_int),
                    float64!(n) => leave!(f64::from_bits(n), float, put_float),
                    _ => leave!(take!(a), std::convert::identity, put),
                },
            }
        }

        let mut pc = pc!();
        // A runtime error: name each frame, innermost first, as returning
        // through them one by one would.
        loop {
            if MODE == PLAIN || !std::mem::take(&mut named) {
                self.name_frame(function, pc);
            }
            let Some(caller) = frames.pop() else {
                break;
            };
            self.call_depth -= 1;
            function = caller.function as usize;
            pc = caller.pc as usize;
        }
        regs.clear();
        RuntimeValue::Unit
    }
}
