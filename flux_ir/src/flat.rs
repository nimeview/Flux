//! Flat register bytecode, which the VM runs.
//!
//! [`compile`] turns the nested IR of each function, derived value, handler,
//! watch, and initialization statement into one array of small instructions
//! with jumps, over numbered registers.
//!
//! A frame's registers are its local slots, then its temporaries. A value a
//! temporary holds is moved out when it is used, so nothing outlives its use:
//! when an instance or a shared array is released is visible to programs.
//!
//! [`verify`] checks what the interpreter relies on without checking again:
//! every register, jump, constant, name, and function is in range.

mod compile;
mod moves;
mod verify;

pub use compile::compile;
pub use verify::verify;

use crate::{IrValue, SourceLoc};
use flux_value::{Fields, Name, Names, Value};

/// A register of the running frame.
pub type Reg = u16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Arith {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Bits {
    And,
    Or,
    Xor,
    Shl,
    Shr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Cmp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

/// One instruction. `d` is the register written, `a` and `b` those read, `t`
/// the index of the instruction to jump to. A `k` is a small `Int64`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    /// Copies a local.
    Copy {
        d: Reg,
        a: Reg,
    },
    /// Moves a value out of `a`.
    Take {
        d: Reg,
        a: Reg,
    },
    /// Releases `n` temporaries from `a` on.
    Drop {
        a: Reg,
        n: u16,
    },
    Small {
        d: Reg,
        k: i16,
    },
    Const {
        d: Reg,
        k: u32,
    },

    Add {
        d: Reg,
        a: Reg,
        b: Reg,
    },
    Sub {
        d: Reg,
        a: Reg,
        b: Reg,
    },
    Mul {
        d: Reg,
        a: Reg,
        b: Reg,
    },
    Div {
        d: Reg,
        a: Reg,
        b: Reg,
    },
    Rem {
        d: Reg,
        a: Reg,
        b: Reg,
    },
    AddSmall {
        d: Reg,
        a: Reg,
        k: i16,
    },
    SubSmall {
        d: Reg,
        a: Reg,
        k: i16,
    },
    Neg {
        d: Reg,
        a: Reg,
    },
    Not {
        d: Reg,
        a: Reg,
    },
    Bits {
        op: Bits,
        d: Reg,
        a: Reg,
        b: Reg,
    },
    BitNot {
        d: Reg,
        a: Reg,
    },
    Compare {
        c: Cmp,
        d: Reg,
        a: Reg,
        b: Reg,
    },

    ToInt {
        d: Reg,
        a: Reg,
    },
    ToFloat {
        d: Reg,
        a: Reg,
    },
    /// Cast to the type called `names[ty]`.
    Cast {
        d: Reg,
        a: Reg,
        ty: u16,
    },

    Jump {
        t: u32,
    },
    /// Jumps when the Boolean in `a` is `when`.
    JumpIf {
        when: bool,
        a: Reg,
        t: u16,
    },
    /// Jumps when `a c b` is true. NaN makes every comparison but `!=`
    /// false, so there is no jump on an opposite comparison: see `JumpNot`.
    JumpCmp {
        c: Cmp,
        a: Reg,
        b: Reg,
        t: u16,
    },
    /// Jumps when `a c b` is false.
    JumpNot {
        c: Cmp,
        a: Reg,
        b: Reg,
        t: u16,
    },
    JumpCmpSmall {
        c: Cmp,
        a: Reg,
        k: i16,
        t: u16,
    },
    JumpNotSmall {
        c: Cmp,
        a: Reg,
        k: i16,
        t: u16,
    },

    /// An array of the `n` values from `a` on.
    Array {
        d: Reg,
        a: Reg,
        n: u16,
    },
    /// Appends the `n` values from `a` on to the array in `d`, which is a
    /// long literal being built.
    Extend {
        d: Reg,
        a: Reg,
        n: u16,
    },
    Index {
        d: Reg,
        a: Reg,
        i: Reg,
    },
    /// Replaces element `i` of the array or map in local `a`.
    SetIndex {
        a: Reg,
        i: Reg,
        v: Reg,
    },
    /// `a = push(a, v)`.
    Push {
        a: Reg,
        v: Reg,
    },
    Len {
        d: Reg,
        a: Reg,
    },
    Sqrt {
        d: Reg,
        a: Reg,
    },
    /// A struct or tuple of shape `shapes[s]` from the values from `a` on.
    Struct {
        d: Reg,
        a: Reg,
        s: u16,
    },
    /// Field `names[f]` of a struct or tuple.
    Field {
        d: Reg,
        a: Reg,
        f: u16,
    },
    /// `a[i].f`, without holding the struct between the two.
    IndexField {
        f: u8,
        d: Reg,
        a: Reg,
        i: Reg,
    },
    /// Replaces the part `places[p]` of local `a`, whose indices are in the
    /// registers from `i` on, with `v`.
    SetPlace {
        p: u8,
        a: Reg,
        i: Reg,
        v: Reg,
    },

    /// Variant `variants[e]`, which carries nothing.
    Variant {
        d: Reg,
        e: u16,
    },
    /// Variant `variants[e]` with the payload `a`.
    Enum {
        d: Reg,
        a: Reg,
        e: u16,
    },
    /// Struct variant `variants[e]`, its fields' values from `a` on.
    EnumFields {
        d: Reg,
        a: Reg,
        e: u16,
    },
    /// `Some(a)`, `Ok(a)`, or `Err(a)`.
    Wrap {
        w: Wrap,
        d: Reg,
        a: Reg,
    },
    /// Whether `a` is the variant called `names[n]`.
    IsVariant {
        d: Reg,
        a: Reg,
        n: u16,
    },
    /// Jumps when whether `a` is the variant `names[n]` is `when`.
    JumpVariant {
        when: bool,
        a: Reg,
        n: u16,
        t: u16,
    },
    /// What the variant in `a` carries.
    Payload {
        d: Reg,
        a: Reg,
    },
    /// Field `names[f]` of what the variant in `a` carries.
    PayloadField {
        d: Reg,
        a: Reg,
        f: u16,
    },
    /// Replaces `Ok(v)` or `Some(v)` in `a` by `v` and jumps; `Err` and
    /// `None` stay, and the next instruction runs.
    Unwrap {
        a: Reg,
        t: u16,
    },

    /// Makes `a` an array only this loop holds, and `a + 1` the position 0.
    ForStart {
        a: Reg,
    },
    /// The next element of `a` goes to `d` and the loop to `t`, if any is left.
    ForNext {
        d: Reg,
        a: Reg,
        t: u16,
    },

    /// Calls function `f` with its arguments from `a` on, which become the
    /// first registers of its frame.
    Call {
        d: Reg,
        a: Reg,
        f: u16,
    },
    /// Calls a library function that calls nothing back.
    Library {
        argc: u8,
        d: Reg,
        a: Reg,
        name: u16,
    },
    /// Calls what is neither, by name.
    CallNamed {
        argc: u8,
        d: Reg,
        a: Reg,
        name: u16,
    },
    Return {
        a: Reg,
    },

    /// A closure over function `names[n]`, capturing the `count` values from
    /// `a` on.
    Closure {
        count: u8,
        d: Reg,
        a: Reg,
        n: u16,
    },
    /// Calls the function value in `a` with the `argc` arguments after it.
    CallValue {
        argc: u8,
        d: Reg,
        a: Reg,
    },

    /// Reads reactive value `n`.
    Read {
        own: bool,
        d: Reg,
        n: u16,
    },
    /// Writes reactive source `n`.
    Write {
        own: bool,
        a: Reg,
        n: u16,
    },
    /// Before `n = push(n, v)`: if source `n` still holds the array or map in
    /// `a`, it lets go, so that the call changes it in place.
    LetGo {
        own: bool,
        a: Reg,
        n: u16,
    },
    /// Reads the part `places[p]` of its source, leaving the indices, which
    /// are in the registers from `i` on.
    SourcePart {
        d: Reg,
        p: u16,
        i: Reg,
    },
    /// Replaces the part `places[p]` of its source with `v`.
    SetSource {
        p: u16,
        i: Reg,
        v: Reg,
    },
    /// Emits event `names[n]` with the `argc` values from `a` on.
    Emit {
        argc: u8,
        a: Reg,
        n: u16,
    },

    /// Reads member `n` of the instance in `a`.
    Member {
        d: Reg,
        a: Reg,
        n: u16,
    },
    /// A new instance of component `t` from the `argc` values from `a` on.
    Construct {
        argc: u8,
        d: Reg,
        a: Reg,
        t: u16,
    },
    /// Calls function `f` of the instance in `a`, with the arguments after it.
    CallMember {
        d: Reg,
        a: Reg,
        f: u16,
    },
    /// Emits event `names[n]` of the instance in `a`: `argc` values with it.
    EmitMember {
        argc: u8,
        a: Reg,
        n: u16,
    },
}

/// A reactive value, by its index in `CompiledProgram::nodes`. An `own` one
/// is a member of the instance whose code runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Node {
    pub own: bool,
    pub n: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Wrap {
    Some,
    Ok,
    Err,
}

/// A struct's type and field names.
#[derive(Debug, Clone, PartialEq)]
pub struct Shape {
    pub type_name: Name,
    pub names: Names,
    /// Per field: its value's place among those the code computes.
    pub order: Vec<u16>,
}

impl Shape {
    /// A struct's fields, taking their values out of `values`.
    #[inline]
    pub fn fields(&self, values: &mut [Value]) -> Fields {
        let mut take = |at: &u16| std::mem::replace(&mut values[usize::from(*at)], Value::Unit);
        match *self.order {
            [a, b] => Fields::two(self.names, take(&a), take(&b)),
            _ => Fields::new(self.names, self.order.iter().map(take)),
        }
    }
}

/// One variant of an enum, as an instruction builds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Variant {
    pub type_name: Name,
    pub name: Name,
    /// The shape of its fields, for a struct variant.
    pub fields: Option<u16>,
}

/// One step into a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// The next of the place's indices.
    Index,
    /// Field `names[_]`.
    Field(u16),
}

/// A part of a value that is assigned: `[i].x`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    pub steps: Vec<Step>,
    /// The source it is a part of, unless a register holds the whole value.
    pub source: Option<Node>,
}

impl Place {
    /// How many indices it takes.
    pub fn keys(&self) -> usize {
        self.steps.iter().filter(|s| **s == Step::Index).count()
    }
}

#[derive(Debug, Clone)]
pub struct FlatFn {
    pub name: String,
    pub params: u16,
    /// Registers below this are locals, the rest temporaries.
    pub locals: u16,
    pub regs: u16,
    pub code: Vec<Op>,
    pub names: Vec<Name>,
    /// Per name: where a struct probably has the field. Only a hint.
    pub hints: Vec<u16>,
    pub places: Vec<Place>,
    /// Per instruction: the statement it belongs to.
    pub locs: Vec<Option<SourceLoc>>,
    /// Locals that may hold more than a number or Boolean when it returns.
    pub release: Vec<Reg>,
}

/// Where in [`FlatProgram::fns`] the code that is not a function's begins.
/// Entry `i` of a kind is at its start plus `i`.
#[derive(Debug, Clone, Default)]
pub struct Bodies {
    /// Derived values, by index in `CompiledProgram::nodes`.
    pub nodes: usize,
    pub watches: usize,
    /// Handlers take the event's values they name as parameters.
    pub handlers: usize,
    /// Each statement of the modules' initialization.
    pub init: usize,
    /// Per component: each statement of its initialization.
    pub templates: Vec<usize>,
}

/// Code that [`compile`] cannot turn into instructions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    /// The function, value, or event whose code it is.
    pub name: String,
    /// It is too large; otherwise lowering produced something unexpected.
    pub too_large: bool,
}

#[derive(Debug, Clone, Default)]
pub struct FlatProgram {
    /// Per entry of `CompiledProgram::functions`: its code. Then the other
    /// bodies, which only the executor starts; `None` for a node that is not
    /// a derived value.
    pub fns: Vec<Option<FlatFn>>,
    pub bodies: Bodies,
    /// How many reactive values and components the program has.
    pub nodes: usize,
    pub templates: usize,
    /// Per function: how many parameters it takes.
    pub params: Vec<u16>,
    pub consts: Vec<IrValue>,
    pub shapes: Vec<Shape>,
    pub variants: Vec<Variant>,
}

impl Op {
    /// The jump target, if the instruction has one.
    pub fn target(&self) -> Option<usize> {
        match *self {
            Op::Jump { t } => Some(t as usize),
            Op::JumpIf { t, .. }
            | Op::JumpCmp { t, .. }
            | Op::JumpNot { t, .. }
            | Op::JumpCmpSmall { t, .. }
            | Op::JumpNotSmall { t, .. }
            | Op::JumpVariant { t, .. }
            | Op::Unwrap { t, .. }
            | Op::ForNext { t, .. } => Some(usize::from(t)),
            _ => None,
        }
    }

    pub(crate) fn set_target(&mut self, to: usize) -> Result<(), std::num::TryFromIntError> {
        match self {
            Op::Jump { t } => *t = u32::try_from(to)?,
            Op::JumpIf { t, .. }
            | Op::JumpCmp { t, .. }
            | Op::JumpNot { t, .. }
            | Op::JumpCmpSmall { t, .. }
            | Op::JumpNotSmall { t, .. }
            | Op::JumpVariant { t, .. }
            | Op::Unwrap { t, .. }
            | Op::ForNext { t, .. } => *t = u16::try_from(to)?,
            _ => {}
        }
        Ok(())
    }
}
