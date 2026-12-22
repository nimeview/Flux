//! Language-level numeric semantics shared by the VM and the JIT slow path.
//!
//! Both engines call into this module for every case outside the JIT's
//! `Int64`/`Float64` fast path, so they cannot disagree on edge cases:
//!
//! - Integer `+ - * / %` compute exactly and fail with [`ArithError::Overflow`]
//!   when the result does not fit the promoted width ([`promote_int`]).
//! - Integer `/` truncates toward zero; `%` takes the sign of the dividend.
//!   A zero divisor fails with [`ArithError::DivByZero`].
//! - Any float operand makes the operation IEEE 754 (`x / 0.0` is `inf`/`NaN`);
//!   the result is `Float32` only when no operand is `Float64`.
//! - Integers compare exactly; comparisons involving a float use IEEE rules.
//! - Numeric casts fail with [`ArithError::CastOutOfRange`] instead of wrapping.

use std::cmp::Ordering;

use crate::ops::{float_from_f64, float_to_f64, int_to_i64};
use crate::width::{FloatWidth, IntWidth};
use crate::{Fields, Payload, Value};

/// Binary arithmetic operator. The discriminant is part of the JIT host ABI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum NumOp {
    Add = 0,
    Sub = 1,
    Mul = 2,
    Div = 3,
    Rem = 4,
}

impl NumOp {
    pub fn from_code(code: u64) -> Option<Self> {
        Some(match code {
            0 => Self::Add,
            1 => Self::Sub,
            2 => Self::Mul,
            3 => Self::Div,
            4 => Self::Rem,
            _ => return None,
        })
    }
}

/// A language-level runtime error raised by arithmetic or casts.
/// The discriminant is carried in JIT error values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ArithError {
    DivByZero = 1,
    Overflow = 2,
    CastOutOfRange = 3,
    InvalidCast = 4,
    /// Operand kinds the type checker should have rejected.
    InvalidOperands = 5,
    /// A collection would exceed [`crate::MAX_COLLECTION_LEN`] elements.
    AllocationLimit = 6,
    /// `assert`/`assert_eq` failed (details: `flux_std::take_failure_detail`).
    AssertionFailed = 7,
    /// More than [`crate::MAX_CALL_DEPTH`] nested function calls.
    CallDepthExceeded = 8,
    /// A broken compiler invariant (e.g. an unbound name at run time); a bug
    /// in Flux, reported instead of continuing with a made-up value.
    Internal = 9,
    /// An array index outside `0..len` (`xs[i]`, `set(xs, i, v)`).
    IndexOutOfBounds = 10,
    /// `m[k]` for a key the map does not have.
    KeyNotFound = 11,
    /// `exit(code)`: stops the program (not a failure; the command line
    /// exits with the code, see `flux_std::take_exit_code`).
    Exit = 12,
    /// `exit` with a code outside `0..=255`.
    BadExitStatus = 13,
    /// A derived value read itself while it was being computed, through
    /// instances the compiler could not see connected.
    ReactiveCycle = 14,
    /// A module binding was read, while modules initialize, before its
    /// initial value was set: through an instance made for it.
    ReadBeforeInit = 15,
    /// An instance's member would hold the instance itself, directly or
    /// through instances it holds: nothing could ever release it.
    InstanceHoldsItself = 16,
    /// A host function (`extern fn`) reported a failure.
    HostFailed = 17,
}

impl ArithError {
    pub fn from_code(code: u64) -> Self {
        match code {
            1 => Self::DivByZero,
            2 => Self::Overflow,
            3 => Self::CastOutOfRange,
            4 => Self::InvalidCast,
            6 => Self::AllocationLimit,
            7 => Self::AssertionFailed,
            8 => Self::CallDepthExceeded,
            9 => Self::Internal,
            10 => Self::IndexOutOfBounds,
            11 => Self::KeyNotFound,
            12 => Self::Exit,
            13 => Self::BadExitStatus,
            14 => Self::ReactiveCycle,
            15 => Self::ReadBeforeInit,
            16 => Self::InstanceHoldsItself,
            17 => Self::HostFailed,
            _ => Self::InvalidOperands,
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::DivByZero => "integer division by zero",
            Self::Overflow => "integer overflow",
            Self::CastOutOfRange => "numeric cast out of range",
            Self::InvalidCast => "invalid cast",
            Self::InvalidOperands => "invalid operands for arithmetic",
            Self::AllocationLimit => "allocation limit exceeded",
            Self::AssertionFailed => "assertion failed",
            Self::CallDepthExceeded => "call depth limit exceeded (10000 nested calls)",
            Self::Internal => "internal error (a bug in Flux; please report it)",
            Self::IndexOutOfBounds => "index out of bounds",
            Self::KeyNotFound => "key not found",
            Self::Exit => "exit",
            Self::BadExitStatus => "exit status must be 0..=255",
            Self::ReactiveCycle => "a derived value depends on itself",
            Self::ReadBeforeInit => "a binding was read before its initial value was set",
            Self::HostFailed => "a host function failed",
            Self::InstanceHoldsItself => {
                "an instance cannot hold itself, directly or through the instances it holds"
            }
        }
    }
}

impl std::fmt::Display for ArithError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for ArithError {}

/// Result width of an integer operation on mixed widths: the higher-ranked operand.
pub fn promote_int(a: IntWidth, b: IntWidth) -> IntWidth {
    use IntWidth::*;
    let rank = |w: IntWidth| -> u8 {
        match w {
            I8 => 1,
            U8 => 2,
            I16 => 3,
            U16 => 4,
            I32 => 5,
            U32 => 6,
            I64 => 7,
            U64 => 8,
        }
    };
    if rank(a) >= rank(b) {
        a
    } else {
        b
    }
}

pub fn int_to_i128(width: IntWidth, bits: u64) -> i128 {
    if width.is_signed() {
        int_to_i64(width, bits) as i128
    } else {
        bits as i128
    }
}

fn int_range(width: IntWidth) -> (i128, i128) {
    let bits = width.bits() as u32;
    if width.is_signed() {
        (-(1i128 << (bits - 1)), (1i128 << (bits - 1)) - 1)
    } else {
        (0, (1i128 << bits) - 1)
    }
}

/// Build an integer of `width` from an exact value, or `None` if it does not fit.
pub fn int_from_i128(width: IntWidth, n: i128) -> Option<Value> {
    let (min, max) = int_range(width);
    if n < min || n > max {
        return None;
    }
    let mask = if width.bits() == 64 {
        u64::MAX
    } else {
        (1u64 << width.bits()) - 1
    };
    Some(Value::Int {
        width,
        bits: (n as u64) & mask,
    })
}

enum Num {
    Int(IntWidth, i128),
    Float(FloatWidth, f64),
}

fn num(v: &Value) -> Option<Num> {
    match v {
        Value::Int { width, bits } => Some(Num::Int(*width, int_to_i128(*width, *bits))),
        Value::Float { width, bits } => Some(Num::Float(*width, float_to_f64(*width, *bits))),
        _ => None,
    }
}

fn float_parts(n: &Num) -> (Option<FloatWidth>, f64) {
    match n {
        Num::Int(_, i) => (None, *i as f64),
        Num::Float(w, f) => (Some(*w), *f),
    }
}

fn float_result_width(a: Option<FloatWidth>, b: Option<FloatWidth>) -> FloatWidth {
    match (a, b) {
        (Some(FloatWidth::F64), _) | (_, Some(FloatWidth::F64)) => FloatWidth::F64,
        (Some(FloatWidth::F32), _) | (_, Some(FloatWidth::F32)) => FloatWidth::F32,
        (None, None) => FloatWidth::F64,
    }
}

/// Apply a binary arithmetic operator to two numeric values.
pub fn binary(op: NumOp, a: &Value, b: &Value) -> Result<Value, ArithError> {
    if let (Some(x), Some(y)) = (as_i64(a), as_i64(b)) {
        return binary_i64(op, x, y);
    }
    if let (Some(x), Some(y)) = (as_f64(a), as_f64(b)) {
        return Ok(binary_f64(op, x, y));
    }
    let (na, nb) = match (num(a), num(b)) {
        (Some(na), Some(nb)) => (na, nb),
        _ => return Err(ArithError::InvalidOperands),
    };
    if let (Num::Int(wa, x), Num::Int(wb, y)) = (&na, &nb) {
        let width = promote_int(*wa, *wb);
        let exact = match op {
            NumOp::Add => x + y,
            NumOp::Sub => x - y,
            NumOp::Mul => x.checked_mul(*y).ok_or(ArithError::Overflow)?,
            NumOp::Div | NumOp::Rem if *y == 0 => return Err(ArithError::DivByZero),
            NumOp::Div => x / y,
            NumOp::Rem => x % y,
        };
        return int_from_i128(width, exact).ok_or(ArithError::Overflow);
    }
    let (wa, x) = float_parts(&na);
    let (wb, y) = float_parts(&nb);
    let r = match op {
        NumOp::Add => x + y,
        NumOp::Sub => x - y,
        NumOp::Mul => x * y,
        NumOp::Div => x / y,
        NumOp::Rem => x % y,
    };
    Ok(float_from_f64(float_result_width(wa, wb), r))
}

/// `Int64` operands: the common case, without widening to `i128`.
fn as_i64(v: &Value) -> Option<i64> {
    match v {
        Value::Int {
            width: IntWidth::I64,
            bits,
        } => Some(*bits as i64),
        _ => None,
    }
}

/// `Float64` operands: the common case, without going through [`Num`].
fn as_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Float {
            width: FloatWidth::F64,
            bits,
        } => Some(f64::from_bits(*bits)),
        _ => None,
    }
}

/// IEEE arithmetic on two `Float64`s; it never fails.
#[inline]
pub fn binary_f64(op: NumOp, x: f64, y: f64) -> Value {
    Value::float_f64(match op {
        NumOp::Add => x + y,
        NumOp::Sub => x - y,
        NumOp::Mul => x * y,
        NumOp::Div => x / y,
        NumOp::Rem => x % y,
    })
}

/// Same results as the `i128` path: an out-of-range result (including
/// `MIN / -1`) is `Overflow`, and `MIN % -1` is `0`.
pub fn binary_i64(op: NumOp, x: i64, y: i64) -> Result<Value, ArithError> {
    let r = match op {
        NumOp::Add => x.checked_add(y),
        NumOp::Sub => x.checked_sub(y),
        NumOp::Mul => x.checked_mul(y),
        NumOp::Div | NumOp::Rem if y == 0 => return Err(ArithError::DivByZero),
        NumOp::Div => x.checked_div(y),
        NumOp::Rem => Some(x.wrapping_rem(y)),
    };
    r.map(Value::int_i64).ok_or(ArithError::Overflow)
}

/// Unary minus.
pub fn negate(v: &Value) -> Result<Value, ArithError> {
    match num(v) {
        Some(Num::Int(w, n)) => int_from_i128(w, -n).ok_or(ArithError::Overflow),
        Some(Num::Float(w, f)) => Ok(float_from_f64(w, -f)),
        None => Err(ArithError::InvalidOperands),
    }
}

/// Ordering of numbers, or of strings by Unicode code point; `None` when either
/// side is NaN or the two cannot be ordered.
pub fn compare(a: &Value, b: &Value) -> Option<Ordering> {
    if let (Value::String(x), Value::String(y)) = (a, b) {
        return Some(x.as_str().cmp(y.as_str()));
    }
    if let (Some(x), Some(y)) = (as_i64(a), as_i64(b)) {
        return Some(x.cmp(&y));
    }
    if let (Some(x), Some(y)) = (as_f64(a), as_f64(b)) {
        return x.partial_cmp(&y);
    }
    match (num(a)?, num(b)?) {
        (Num::Int(_, x), Num::Int(_, y)) => Some(x.cmp(&y)),
        // An integer and a float compare by their exact values, not through
        // a rounded conversion: `2^53 + 1` is greater than `2^53` as a float.
        (Num::Int(_, x), Num::Float(_, y)) => int_float_cmp(x, y),
        (Num::Float(_, x), Num::Int(_, y)) => int_float_cmp(y, x).map(Ordering::reverse),
        (na, nb) => float_parts(&na).1.partial_cmp(&float_parts(&nb).1),
    }
}

/// The exact order of the integer `i` and the float `f`; `None` for `NaN`.
pub fn int_float_cmp(i: i128, f: f64) -> Option<Ordering> {
    if f.is_nan() {
        return None;
    }
    let whole = f.trunc();
    // Beyond every integer width (and infinities): the float's sign decides.
    if whole.abs() >= 1.7e38 {
        return Some(if f > 0.0 {
            Ordering::Less
        } else {
            Ordering::Greater
        });
    }
    // `whole` is an integer below 2^127, so this conversion is exact.
    Some(i.cmp(&(whole as i128)).then_with(|| {
        let fraction = f - whole;
        if fraction > 0.0 {
            Ordering::Less
        } else if fraction < 0.0 {
            Ordering::Greater
        } else {
            Ordering::Equal
        }
    }))
}

fn fields_equal(a: &Fields, b: &Fields) -> bool {
    a.names() == b.names() && a.values().zip(b.values()).all(|(x, y)| values_equal(x, y))
}

/// Language equality (`==`): numeric values compare by value across widths,
/// floats follow IEEE (`NaN != NaN`, `0.0 == -0.0`), everything else structurally.
///
/// Compound values (arrays, `Option`, `Result`, structs, enums) are equal
/// when their parts are, by these same rules: a nested `NaN` is unequal too.
pub fn values_equal(a: &Value, b: &Value) -> bool {
    if let (Some(x), Some(y)) = (as_i64(a), as_i64(b)) {
        return x == y;
    }
    if let (Some(x), Some(y)) = (as_f64(a), as_f64(b)) {
        return x == y;
    }
    if let (Some(_), Some(_)) = (num(a), num(b)) {
        return compare(a, b) == Some(Ordering::Equal);
    }
    let both = |x: Option<&Value>, y: Option<&Value>| match (x, y) {
        (Some(x), Some(y)) => values_equal(x, y),
        (None, None) => true,
        _ => false,
    };
    match (a, b) {
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y.iter()).all(|(x, y)| values_equal(x, y))
        }
        (Value::Option(x), Value::Option(y)) => both(x.as_deref(), y.as_deref()),
        (Value::Ok(x), Value::Ok(y)) | (Value::Err(x), Value::Err(y)) => values_equal(x, y),
        (Value::UserStruct(a), Value::UserStruct(b)) => crate::deep_recursion(|| {
            a.type_name == b.type_name && fields_equal(&a.fields, &b.fields)
        }),
        (Value::UserEnum(a), Value::UserEnum(b)) => crate::deep_recursion(|| {
            a.type_name == b.type_name
                && a.variant == b.variant
                && match (&a.payload, &b.payload) {
                    (Payload::None, Payload::None) => true,
                    (Payload::One(x), Payload::One(y)) => values_equal(x, y),
                    (Payload::Fields(x), Payload::Fields(y)) => fields_equal(x, y),
                    _ => false,
                }
        }),
        (Value::Map(x), Value::Map(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, (_, v))| y.get(k).is_some_and(|(_, w)| values_equal(v, w)))
        }
        _ => a == b,
    }
}

/// Cast a runtime value to the named Flux type (`Int32`, `Float64`, `Char`, …).
pub fn cast(v: &Value, ty: &str) -> Result<Value, ArithError> {
    if let Some(width) = IntWidth::from_name(ty) {
        let n: i128 = match v {
            Value::Int { width, bits } => int_to_i128(*width, *bits),
            Value::Float { width, bits } => {
                let f = float_to_f64(*width, *bits).trunc();
                // 1.7e38 < 2^127 bounds every Flux integer width, so this keeps
                // the `as i128` conversion exact; NaN and inf are rejected here.
                if f.is_nan() || f.abs() >= 1.7e38 {
                    return Err(ArithError::CastOutOfRange);
                }
                f as i128
            }
            Value::Char(c) => *c as i128,
            Value::Bool(b) => *b as i128,
            _ => return Err(ArithError::InvalidCast),
        };
        return int_from_i128(width, n).ok_or(ArithError::CastOutOfRange);
    }
    if let Some(width) = FloatWidth::from_name(ty) {
        let f = match v {
            Value::Int { width, bits } => int_to_i128(*width, *bits) as f64,
            Value::Float { width, bits } => float_to_f64(*width, *bits),
            Value::Char(c) => *c as f64,
            Value::Bool(b) => f64::from(*b),
            _ => return Err(ArithError::InvalidCast),
        };
        return Ok(float_from_f64(width, f));
    }
    match ty {
        "Char" => match v {
            Value::Int { width, bits } => u32::try_from(int_to_i128(*width, *bits))
                .ok()
                .and_then(char::from_u32)
                .map(|c| Value::Char(c as u32))
                .ok_or(ArithError::CastOutOfRange),
            Value::Char(c) => Ok(Value::Char(*c)),
            _ => Err(ArithError::InvalidCast),
        },
        "Bool" => match v {
            Value::Bool(b) => Ok(Value::Bool(*b)),
            Value::Int { width, bits } => Ok(Value::Bool(int_to_i128(*width, *bits) != 0)),
            _ => Err(ArithError::InvalidCast),
        },
        "String" if matches!(v, Value::String(_)) => Ok(v.clone()),
        "Unit" if matches!(v, Value::Unit) => Ok(v.clone()),
        _ => Err(ArithError::InvalidCast),
    }
}

/// A bit operation on two integers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BitOp {
    And,
    Or,
    Xor,
    Shl,
    Shr,
}

/// `a & b`, `a | b`, `a ^ b` in the wider of the two integer types, and
/// `a << n`, `a >> n` in `a`'s type (bits shifted out are dropped; `>>` keeps
/// a signed value's sign). A shift by a negative amount or by the type's
/// width or more is an overflow.
pub fn bitwise(op: BitOp, a: &Value, b: &Value) -> Result<Value, ArithError> {
    let (
        Value::Int {
            width: wa,
            bits: xa,
        },
        Value::Int {
            width: wb,
            bits: xb,
        },
    ) = (a, b)
    else {
        return Err(ArithError::InvalidOperands);
    };
    let (wa, wb) = (*wa, *wb);
    let x = int_to_i128(wa, *xa);
    let y = int_to_i128(wb, *xb);
    let result = match op {
        BitOp::And | BitOp::Or | BitOp::Xor => {
            let width = promote_int(wa, wb);
            let mask = (1i128 << width.bits()) - 1;
            let (ux, uy) = (x & mask, y & mask);
            let raw = match op {
                BitOp::And => ux & uy,
                BitOp::Or => ux | uy,
                _ => ux ^ uy,
            };
            return Ok(from_raw_bits(width, raw as u128 as u64));
        }
        BitOp::Shl | BitOp::Shr => {
            let bits = i128::from(wa.bits());
            if y < 0 || y >= bits {
                return Err(ArithError::Overflow);
            }
            let n = y as u32;
            match op {
                BitOp::Shl => {
                    let mask = (1i128 << wa.bits()) - 1;
                    return Ok(from_raw_bits(wa, (((x & mask) << n) & mask) as u64));
                }
                _ => x >> n,
            }
        }
    };
    int_from_i128(wa, result).ok_or(ArithError::Overflow)
}

/// `!x` on an integer: every bit flipped, in `x`'s type.
pub fn bit_not(v: &Value) -> Result<Value, ArithError> {
    let Value::Int { width, bits } = v else {
        return Err(ArithError::InvalidOperands);
    };
    let mask = if width.bits() == 64 {
        u64::MAX
    } else {
        (1u64 << width.bits()) - 1
    };
    Ok(from_raw_bits(*width, !bits & mask))
}

/// The integer of `width` whose low bits are `raw`.
fn from_raw_bits(width: IntWidth, raw: u64) -> Value {
    let mask = if width.bits() == 64 {
        u64::MAX
    } else {
        (1u64 << width.bits()) - 1
    };
    Value::Int {
        width,
        bits: raw & mask,
    }
}
