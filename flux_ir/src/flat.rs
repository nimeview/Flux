//! Flat register bytecode for functions.
//!
//! [`compile`] turns a function's nested IR into one array of small
//! instructions with jumps, over numbered registers. A function that uses
//! something it does not cover yet has no flat code, and the tree-walking VM
//! runs it; the two must behave exactly alike.
//!
//! A frame's registers are its local slots, then its temporaries. A value a
//! temporary holds is moved out when it is used, so nothing outlives its use:
//! when an instance or a shared array is released is visible to programs.
//!
//! [`verify`] checks what the interpreter relies on without checking again:
//! every register, jump, constant, name, and function is in range.

mod compile;
mod verify;

pub use compile::compile;
pub use verify::verify;

use std::sync::Arc;

use crate::{IrValue, SourceLoc};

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
        k: u16,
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
        t: u16,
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
    /// Calls what is not a user function, by name.
    CallNamed {
        argc: u8,
        d: Reg,
        a: Reg,
        name: u16,
    },
    Return {
        a: Reg,
    },
}

/// A struct's type and field names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shape {
    pub type_name: Arc<str>,
    pub fields: Vec<Arc<str>>,
}

#[derive(Debug, Clone)]
pub struct FlatFn {
    pub name: String,
    pub params: u16,
    /// Registers below this are locals, the rest temporaries.
    pub locals: u16,
    pub regs: u16,
    pub code: Vec<Op>,
    /// Per instruction: the statement it belongs to.
    pub locs: Vec<Option<SourceLoc>>,
    /// Locals that may hold more than a number or Boolean when it returns.
    pub release: Vec<Reg>,
}

#[derive(Debug, Clone, Default)]
pub struct FlatProgram {
    /// Per entry of `CompiledProgram::functions`: its code, if covered.
    pub fns: Vec<Option<FlatFn>>,
    /// Per function: how many parameters it takes.
    pub params: Vec<u16>,
    pub consts: Vec<IrValue>,
    pub names: Vec<String>,
    pub shapes: Vec<Shape>,
}

impl Op {
    /// The jump target, if the instruction has one.
    pub fn target(&self) -> Option<u16> {
        match *self {
            Op::Jump { t }
            | Op::JumpIf { t, .. }
            | Op::JumpCmp { t, .. }
            | Op::JumpNot { t, .. }
            | Op::JumpCmpSmall { t, .. }
            | Op::JumpNotSmall { t, .. }
            | Op::ForNext { t, .. } => Some(t),
            _ => None,
        }
    }

    pub(crate) fn target_mut(&mut self) -> Option<&mut u16> {
        match self {
            Op::Jump { t }
            | Op::JumpIf { t, .. }
            | Op::JumpCmp { t, .. }
            | Op::JumpNot { t, .. }
            | Op::JumpCmpSmall { t, .. }
            | Op::JumpNotSmall { t, .. }
            | Op::ForNext { t, .. } => Some(t),
            _ => None,
        }
    }
}
