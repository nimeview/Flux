//! Where a [`Value`] and what it points to keep things in memory, for code
//! that is compiled while a program runs.
//!
//! [`Value`] itself is `repr(u8)`: a byte for the variant, then its fields as
//! C would lay them out. Rust does not promise the insides of `Arc` and
//! `Vec`, so those offsets are found by looking at real ones.

use crate::{FloatWidth, IntWidth, Value};
use std::sync::Arc;

/// Where the bits of a number and the pointer of anything shared are.
pub const DATA: i32 = 8;
/// Where a Boolean is.
pub const TRUTH: i32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    /// The first two bytes of an `Int64` and of a `Float64`.
    pub int64: u16,
    pub float64: u16,
    /// The first byte of a Boolean, of `()`, and of an array. A value whose
    /// first byte is above `unit` owns something.
    pub boolean: u8,
    pub unit: u8,
    pub array: u8,
    /// From the pointer of an array: the address of its elements, and how
    /// many there are.
    pub items: i32,
    pub len: i32,
}

/// The first `N` bytes of `v`, all of which `v`'s variant uses.
fn head<const N: usize>(v: &Value) -> [u8; N] {
    // SAFETY: callers name a variant whose first `N` bytes hold a value, and
    // `N` is at most the size of a `Value`.
    unsafe { std::ptr::from_ref(v).cast::<[u8; N]>().read() }
}

impl Layout {
    /// `None` if something is not where compiled code can use it.
    pub fn find() -> Option<Self> {
        if cfg!(not(target_pointer_width = "64")) || std::mem::size_of::<Value>() != 16 {
            return None;
        }
        // The parts differ from each other, so that each is found once.
        let mut items = Vec::with_capacity(9);
        items.extend([Value::Unit, Value::Unit, Value::Unit]);
        let first = items.as_ptr() as usize;
        let items = Arc::new(items);
        let array = Value::Array(Arc::clone(&items));
        let [boolean] = head(&Value::Bool(true));
        let [unit] = head(&Value::Unit);
        let [array_tag] = head(&array);
        // SAFETY: an array's bytes from `DATA` on are its pointer.
        let shared = unsafe {
            std::ptr::from_ref(&array)
                .cast::<u8>()
                .add(DATA as usize)
                .cast::<usize>()
                .read()
        };
        let vec = Arc::as_ptr(&items) as usize;
        let start = i32::try_from(vec.checked_sub(shared)?).ok()?;
        // SAFETY: a `Vec` is three words, each of them initialized.
        let words = unsafe { (vec as *const [usize; 3]).read() };
        let place = |word: usize| {
            let at = words.iter().position(|w| *w == word)?;
            Some(start + at as i32 * 8)
        };
        Some(Self {
            int64: u16::from_ne_bytes(head(&Value::Int {
                width: IntWidth::I64,
                bits: 0,
            })),
            float64: u16::from_ne_bytes(head(&Value::Float {
                width: FloatWidth::F64,
                bits: 0,
            })),
            boolean,
            unit,
            array: array_tag,
            items: place(first)?,
            len: place(3)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compiled_code_finds_numbers_and_elements() {
        let l = Layout::find().expect("a layout compiled code can use");
        let at = |v: &Value, from: i32| {
            let v = std::ptr::from_ref(v).cast::<u8>();
            // SAFETY: a number's or an array's second word is initialized.
            unsafe { v.add(from as usize).cast::<u64>().read() }
        };
        assert_eq!(at(&Value::int_i64(-7), DATA), -7i64 as u64);
        let half = Value::Float {
            width: FloatWidth::F64,
            bits: 0.5f64.to_bits(),
        };
        assert_eq!(at(&half, DATA), 0.5f64.to_bits());
        for b in [false, true] {
            assert_eq!(head(&Value::Bool(b)), [l.boolean, u8::from(b)]);
        }
        let xs = Value::array(vec![Value::int_i64(5), Value::int_i64(6)]);
        let shared = at(&xs, DATA) as *const u8;
        // SAFETY: the offsets are those of a living array.
        unsafe {
            assert_eq!(shared.add(l.len as usize).cast::<usize>().read(), 2);
            let items = shared.add(l.items as usize).cast::<*const Value>().read();
            assert_eq!(*items.add(1), Value::int_i64(6));
        }
    }

    #[test]
    fn only_values_above_unit_own_something() {
        let l = Layout::find().unwrap();
        let first = |v: &Value| head::<1>(v)[0];
        for v in [
            Value::int_i64(1),
            Value::Char(97),
            Value::Bool(true),
            Value::Unit,
        ] {
            assert!(first(&v) <= l.unit, "{v:?}");
        }
        for v in [
            Value::string("a"),
            Value::array(vec![]),
            Value::Option(None),
            Value::Ok(Box::new(Value::Unit)),
        ] {
            assert!(first(&v) > l.unit, "{v:?}");
        }
    }
}
