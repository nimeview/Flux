//! Runs `flux_ir::flat` code: functions the flat compiler covers.
//!
//! One loop runs any number of flat calls, each frame a window of one register
//! stack, so a call between two of them does not recurse here. Everything
//! else (a function without flat code, a compiled one, the library) goes
//! through the executor, which may come back here with a stack of its own.
//!
//! This is the only module that reads registers and code unchecked. That is
//! sound because [`FlatCode::new`] keeps only functions `flux_ir::flat::verify`
//! accepts, and a frame is entered only once the stack holds all its registers.

use std::sync::Arc;

use flux_ir::flat::{self, Bits, Cmp, FlatFn, Op, Shape};
use flux_value::{ArithError, BitOp, FloatWidth, IntWidth, NumOp};

use super::place::{self, Key};
use super::values::{display_fn_name, index_value, to_runtime};
use super::{Executor, Function};
use crate::graph::RuntimeValue;

const _: () = assert!(std::mem::size_of::<Op>() == 8);

thread_local! {
    static ENABLED: std::cell::Cell<bool> =
        std::cell::Cell::new(std::env::var_os("FLUX_OLD_VM").is_none());
}

/// Whether executors made on this thread from now on use flat code. Off, the
/// tree-walking VM runs everything (also with `FLUX_OLD_VM` set): for
/// comparing the two while both exist.
#[doc(hidden)]
pub fn set_flat_enabled(on: bool) {
    ENABLED.with(|e| e.set(on));
}

/// A program's flat code, with what its instructions refer to by number.
pub(super) struct FlatCode {
    fns: Vec<Option<FlatFn>>,
    consts: Vec<RuntimeValue>,
    names: Vec<String>,
    shapes: Vec<Shape>,
    /// Every function, for calls to those without flat code.
    functions: Vec<Arc<Function>>,
    /// Per function: the JIT compiled it, so a call must offer it that first.
    native: Vec<bool>,
}

impl FlatCode {
    pub(super) fn new(
        program: &flux_ir::CompiledProgram,
        functions: Vec<Arc<Function>>,
        native: Vec<bool>,
    ) -> Self {
        let mut code = Self {
            fns: program.functions.iter().map(|_| None).collect(),
            consts: Vec::new(),
            names: Vec::new(),
            shapes: Vec::new(),
            functions,
            native,
        };
        if !ENABLED.with(std::cell::Cell::get) {
            return code;
        }
        // It recurses over expressions, which can nest deeply.
        let flat = stacker::maybe_grow(16 << 20, 64 << 20, || flat::compile(program));
        code.fns = flat
            .fns
            .iter()
            .map(|f| {
                let f = f.as_ref()?;
                let checked = flat::verify(f, &flat);
                debug_assert!(checked.is_ok(), "{checked:?}");
                checked.is_ok().then(|| f.clone())
            })
            .collect();
        code.consts = flat.consts.iter().map(to_runtime).collect();
        code.names = flat.names;
        code.shapes = flat.shapes;
        code
    }

    pub(super) fn has(&self, index: usize) -> bool {
        self.fns.get(index).is_some_and(Option::is_some)
    }

    pub(super) fn covered(&self) -> usize {
        self.fns.iter().flatten().count()
    }
}

/// A caller to come back to.
struct Frame {
    function: u32,
    /// The instruction after the call.
    pc: u32,
    base: u32,
    /// The caller's register for the result.
    d: u16,
}

/// Kept for reuse: an allocation per call from the tree-walking VM would
/// cost more than a small function.
#[derive(Default)]
pub(super) struct FlatStack {
    /// Between runs no register holds a shared value.
    regs: Vec<RuntimeValue>,
    frames: Vec<Frame>,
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
fn is_plain(v: &RuntimeValue) -> bool {
    matches!(
        v,
        RuntimeValue::Int { .. }
            | RuntimeValue::Float { .. }
            | RuntimeValue::Bool(_)
            | RuntimeValue::Char(_)
            | RuntimeValue::Unit
    )
}

/// The cases the loop does not handle itself, as the VM computes them.
#[inline(never)]
fn arith(op: NumOp, a: &RuntimeValue, b: &RuntimeValue) -> Result<RuntimeValue, ArithError> {
    if let (NumOp::Add, RuntimeValue::String(a), RuntimeValue::String(b)) = (op, a, b) {
        return Ok(RuntimeValue::String(flux_value::concat_strings(a, b)?));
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
        RuntimeValue::Array(mut items) => {
            // Copying numbers out of a shared array is the same and cheaper.
            if items.first().is_none_or(is_plain) || Arc::get_mut(&mut items).is_some() {
                RuntimeValue::Array(items)
            } else {
                RuntimeValue::array(items.to_vec())
            }
        }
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

fn field(v: &RuntimeValue, name: &str) -> RuntimeValue {
    let found = match v {
        RuntimeValue::UserStruct(s) => s.fields.get(name).cloned(),
        _ => None,
    };
    debug_assert!(found.is_some(), "no field `{name}` in {v:?}");
    found.unwrap_or(RuntimeValue::Unit)
}

impl Executor {
    /// How many functions run as flat code, of how many.
    #[doc(hidden)]
    pub fn flat_functions(&self) -> (usize, usize) {
        (self.flat.covered(), self.program.functions.len())
    }

    /// Runs function `index`, which has flat code. The caller has counted
    /// the call; `args` are as many as its parameters.
    pub(super) fn run_flat(&mut self, index: usize, args: &[RuntimeValue]) -> RuntimeValue {
        let mut stack = self.flat_stacks.pop().unwrap_or_default();
        let value = self.run_flat_on(&mut stack, index, args);
        if self.flat_stacks.len() < super::LOCALS_POOL_LIMIT {
            self.flat_stacks.push(stack);
        }
        value
    }

    fn run_flat_on(
        &mut self,
        stack: &mut FlatStack,
        index: usize,
        args: &[RuntimeValue],
    ) -> RuntimeValue {
        let code = Arc::clone(&self.flat);
        let code = &*code;
        let FlatStack { regs, frames } = stack;
        let Some(mut f) = code.fns[index].as_ref() else {
            return RuntimeValue::Unit;
        };
        let mut function = index;
        if regs.len() < usize::from(f.regs) {
            regs.resize(usize::from(f.regs), RuntimeValue::Unit);
        }
        for (reg, arg) in regs.iter_mut().zip(args) {
            *reg = arg.clone();
        }
        let mut base = 0usize;
        // The frame's first register. Derived again whenever `regs` may have
        // moved; between those points nothing else touches `regs`.
        let mut frame = regs.as_mut_ptr();
        let mut pc = 0usize;

        // SAFETY (both): `verify` bounds every register by `f.regs` and every
        // jump by `f.code`, the last instruction does not fall through, and
        // `base + f.regs <= regs.len()` whenever `f` runs.
        macro_rules! r {
            ($r:expr) => {
                *unsafe { &mut *frame.add(usize::from($r)) }
            };
        }
        // Two reads may name one register, so a read borrows it shared.
        macro_rules! at {
            ($r:expr) => {
                *unsafe { &*frame.add(usize::from($r)) }
            };
        }
        macro_rules! span {
            ($a:expr, $n:expr) => {
                unsafe { std::slice::from_raw_parts_mut(frame.add(usize::from($a)), $n) }
            };
        }
        macro_rules! take {
            ($r:expr) => {
                std::mem::replace(&mut r!($r), RuntimeValue::Unit)
            };
        }
        // A temporary is moved out, a local copied.
        macro_rules! value {
            ($r:expr) => {
                if $r >= f.locals {
                    take!($r)
                } else {
                    at!($r).clone()
                }
            };
        }
        // Releases a temporary an instruction has only looked at.
        macro_rules! release {
            ($r:expr) => {
                if $r >= f.locals && !is_plain(&at!($r)) {
                    r!($r) = RuntimeValue::Unit;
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
        macro_rules! set {
            ($d:expr, $result:expr) => {
                match $result {
                    Ok(v) => r!($d) = v,
                    Err(e) => fail!(e),
                }
            };
        }
        macro_rules! arith {
            ($op:ident, $d:expr, $a:expr, $b:expr, $checked:ident, $float:tt) => {
                match (&at!($a), &at!($b)) {
                    (&int64!(x), &int64!(y)) => match (x as i64).$checked(y as i64) {
                        Some(n) => r!($d) = int(n),
                        // Also a zero divisor: the shared rules tell them apart.
                        None => set!($d, flux_value::binary_i64(NumOp::$op, x as i64, y as i64)),
                    },
                    (&float64!(x), &float64!(y)) => {
                        r!($d) = float(f64::from_bits(x) $float f64::from_bits(y))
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
            // SAFETY: see above.
            let op = unsafe { *f.code.get_unchecked(pc) };
            pc += 1;
            match op {
                Op::Copy { d, a } => {
                    let v = at!(a).clone();
                    r!(d) = v;
                }
                Op::Take { d, a } => {
                    let v = take!(a);
                    r!(d) = v;
                }
                Op::Drop { a, n } => span!(a, usize::from(n)).fill(RuntimeValue::Unit),
                Op::Small { d, k } => r!(d) = int(i64::from(k)),
                Op::Const { d, k } => r!(d) = code.consts[usize::from(k)].clone(),

                Op::Add { d, a, b } => arith!(Add, d, a, b, checked_add, +),
                Op::Sub { d, a, b } => arith!(Sub, d, a, b, checked_sub, -),
                Op::Mul { d, a, b } => arith!(Mul, d, a, b, checked_mul, *),
                Op::Div { d, a, b } => arith!(Div, d, a, b, checked_div, /),
                Op::Rem { d, a, b } => arith!(Rem, d, a, b, checked_rem, %),
                Op::AddSmall { d, a, k } => match &at!(a) {
                    &int64!(x) => match (x as i64).checked_add(i64::from(k)) {
                        Some(n) => r!(d) = int(n),
                        None => fail!(ArithError::Overflow),
                    },
                    a => set!(d, arith(NumOp::Add, a, &int(i64::from(k)))),
                },
                Op::SubSmall { d, a, k } => match &at!(a) {
                    &int64!(x) => match (x as i64).checked_sub(i64::from(k)) {
                        Some(n) => r!(d) = int(n),
                        None => fail!(ArithError::Overflow),
                    },
                    a => set!(d, arith(NumOp::Sub, a, &int(i64::from(k)))),
                },
                Op::Neg { d, a } => match &at!(a) {
                    &float64!(x) => r!(d) = float(-f64::from_bits(x)),
                    a => set!(d, flux_value::negate(a)),
                },
                Op::Not { d, a } => {
                    let v = at!(a).as_bool().unwrap_or(false);
                    r!(d) = RuntimeValue::Bool(!v);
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
                    r!(d) = RuntimeValue::Bool(v);
                }
                Op::ToInt { d, a } => match &at!(a) {
                    &int64!(x) => r!(d) = int(x as i64),
                    a => set!(d, flux_value::cast(a, "Int64")),
                },
                Op::ToFloat { d, a } => match &at!(a) {
                    &int64!(x) => r!(d) = float(x as i64 as f64),
                    &float64!(x) => r!(d) = float(f64::from_bits(x)),
                    a => set!(d, flux_value::cast(a, "Float64")),
                },
                Op::Cast { d, a, ty } => {
                    let v = flux_value::cast(&at!(a), &code.names[usize::from(ty)]);
                    release!(a);
                    set!(d, v)
                }

                Op::Jump { t } => pc = usize::from(t),
                Op::JumpIf { when, a, t } => {
                    if at!(a).as_bool().unwrap_or(false) == when {
                        pc = usize::from(t);
                    }
                }
                Op::JumpCmp { c, a, b, t } => {
                    if test!(c, a, b) {
                        pc = usize::from(t);
                    }
                }
                Op::JumpNot { c, a, b, t } => {
                    if !test!(c, a, b) {
                        pc = usize::from(t);
                    }
                }
                Op::JumpCmpSmall { c, a, k, t } => {
                    if test_small!(c, a, k) {
                        pc = usize::from(t);
                    }
                }
                Op::JumpNotSmall { c, a, k, t } => {
                    if !test_small!(c, a, k) {
                        pc = usize::from(t);
                    }
                }

                Op::Array { d, a, n } => {
                    let items = span!(a, usize::from(n))
                        .iter_mut()
                        .map(|v| std::mem::replace(v, RuntimeValue::Unit))
                        .collect();
                    r!(d) = RuntimeValue::array(items);
                }
                Op::Index { d, a, i } => {
                    let found = match (&at!(a), &at!(i)) {
                        (RuntimeValue::Array(items), &int64!(at)) => usize::try_from(at as i64)
                            .ok()
                            .and_then(|at| items.get(at).cloned())
                            .ok_or(ArithError::IndexOutOfBounds),
                        (a, i) => index_value(a, i),
                    };
                    release!(i);
                    set!(d, found)
                }
                Op::SetIndex { a, i, v } => {
                    let v = value!(v);
                    match (&mut r!(a), &at!(i)) {
                        (RuntimeValue::Array(items), &int64!(at)) => {
                            let at = usize::try_from(at as i64)
                                .ok()
                                .filter(|&at| at < items.len());
                            let Some(at) = at else {
                                fail!(ArithError::IndexOutOfBounds)
                            };
                            Arc::make_mut(items)[at] = v;
                        }
                        (root, i) => {
                            if let Err(e) = place::update(root, &[Key::Index(i.clone())], v) {
                                fail!(e)
                            }
                        }
                    }
                    release!(i);
                }
                Op::Push { a, v } => {
                    let v = value!(v);
                    if let RuntimeValue::Array(items) = &mut r!(a) {
                        if items.len() as u64 >= flux_value::MAX_COLLECTION_LEN {
                            fail!(ArithError::AllocationLimit)
                        }
                        Arc::make_mut(items).push(v);
                    } else {
                        let args = [take!(a), v];
                        let result = self.call_function("push", &args);
                        if self.trap.is_some() {
                            break;
                        }
                        r!(a) = result;
                    }
                }
                Op::Len { d, a } => {
                    if let RuntimeValue::Array(items) = &at!(a) {
                        let n = items.len() as i64;
                        r!(d) = int(n);
                    } else {
                        let result = self.call_function("len", span!(a, 1));
                        if self.trap.is_some() {
                            break;
                        }
                        r!(d) = result;
                    }
                }
                Op::Sqrt { d, a } => {
                    if let &float64!(x) = &at!(a) {
                        r!(d) = float(f64::from_bits(x).sqrt());
                    } else {
                        let result = self.call_function("sqrt", span!(a, 1));
                        if self.trap.is_some() {
                            break;
                        }
                        r!(d) = result;
                    }
                }
                Op::Struct { d, a, s } => {
                    let shape = &code.shapes[usize::from(s)];
                    let values = span!(a, shape.fields.len())
                        .iter_mut()
                        .map(|v| std::mem::replace(v, RuntimeValue::Unit));
                    let fields =
                        flux_value::Fields::from_pairs(shape.fields.iter().cloned().zip(values));
                    r!(d) = RuntimeValue::user_struct(shape.type_name.clone(), fields);
                }
                Op::Field { d, a, f: name } => {
                    let v = field(&at!(a), &code.names[usize::from(name)]);
                    r!(d) = v;
                }

                Op::ForStart { a } => {
                    let items = loop_items(take!(a));
                    r!(a) = items;
                    r!(a + 1) = int(0);
                }
                Op::ForNext { d, a, t } => {
                    let at = match at!(a + 1) {
                        int64!(at) => at as usize,
                        _ => usize::MAX,
                    };
                    if let Some(item) = next_item(&mut r!(a), at) {
                        r!(a + 1) = int(at as i64 + 1);
                        r!(d) = item;
                        pc = usize::from(t);
                    }
                }

                Op::Call { d, a, f: callee } => {
                    let callee = usize::from(callee);
                    // Compiled code that failed once is not tried again.
                    let native = code.native[callee] && !self.vm_only;
                    match &code.fns[callee] {
                        Some(next) if !native => {
                            if self.call_depth >= flux_value::MAX_CALL_DEPTH {
                                fail!(ArithError::CallDepthExceeded)
                            }
                            self.call_depth += 1;
                            frames.push(Frame {
                                function: function as u32,
                                pc: pc as u32,
                                base: base as u32,
                                d,
                            });
                            base += usize::from(a);
                            function = callee;
                            f = next;
                            pc = 0;
                            let need = base + usize::from(f.regs);
                            if need > regs.len() {
                                regs.resize(need.max(regs.len() * 2), RuntimeValue::Unit);
                            }
                            // SAFETY: `base + f.regs <= regs.len()` from here on.
                            frame = unsafe { regs.as_mut_ptr().add(base) };
                        }
                        _ => {
                            let func = &code.functions[callee];
                            let args = span!(a, func.params.len());
                            let result = self.call_user(&func.name, func, args);
                            args.fill(RuntimeValue::Unit);
                            if self.trap.is_some() {
                                break;
                            }
                            r!(d) = result;
                        }
                    }
                }
                Op::CallNamed { argc, d, a, name } => {
                    let args = span!(a, usize::from(argc));
                    let result = self.call_function(&code.names[usize::from(name)], args);
                    args.fill(RuntimeValue::Unit);
                    if self.trap.is_some() {
                        break;
                    }
                    r!(d) = result;
                }
                Op::Return { a } => {
                    let value = take!(a);
                    for &reg in &f.release {
                        r!(reg) = RuntimeValue::Unit;
                    }
                    let Some(caller) = frames.pop() else {
                        return value;
                    };
                    self.call_depth -= 1;
                    function = caller.function as usize;
                    pc = caller.pc as usize;
                    base = caller.base as usize;
                    let Some(back) = code.fns[function].as_ref() else {
                        return value;
                    };
                    f = back;
                    // SAFETY: the caller's frame fitted when it was entered,
                    // and `regs` never shrinks while code runs.
                    frame = unsafe { regs.as_mut_ptr().add(base) };
                    r!(caller.d) = value;
                }
            }
        }

        // A runtime error: name each frame, innermost first, as returning
        // through them one by one would.
        loop {
            if let Some(f) = &code.fns[function] {
                if let Some(err) = &mut self.trap {
                    if err.pending_loc.is_none() {
                        err.pending_loc = f.locs[pc - 1];
                    }
                }
                self.push_trace_frame(display_fn_name(&f.name), None);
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
