//! Where a [`Value`] and what it points to keep things in memory, for code
//! that is compiled while a program runs.
//!
//! [`Value`] itself is `repr(u8)`: a byte for the variant, then its fields as
//! C would lay them out. Rust does not promise the insides of `Arc` and
//! `Vec`, so those offsets are found by looking at real ones.

use crate::{EnumValue, Fields, FloatWidth, IntWidth, Name, Names, Payload, StructValue, Value};
use std::mem::offset_of;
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
    /// The first byte of a struct.
    pub structure: u8,
    /// From the pointer of a struct: the address of its list of names
    /// ([`Names::address`]).
    pub names: i32,
    /// Up to [`INSIDE`] fields are there; of more, their address is there.
    pub inside: i32,
    pub outside: i32,
    /// The first byte of an enum, and of the variants of `Option` and
    /// `Result`. Those three hold a box, or for `None` a null pointer;
    /// everything else that owns something is counted (see [`HOLDERS`]).
    pub enumeration: u8,
    pub option: u8,
    pub ok: u8,
    pub err: u8,
    /// From the pointer of an enum: its variant's name ([`Name::address`]),
    /// the byte that tells what it carries, and for [`Self::carries_fields`]
    /// what the three above are for a struct.
    pub variant: i32,
    pub carries: i32,
    pub carries_fields: u8,
    pub enum_names: i32,
    pub enum_inside: i32,
    pub enum_outside: i32,
}

/// How many fields a struct keeps inside itself.
pub const INSIDE: usize = 2;
/// From the pointer of an array or struct: how many values hold it, and how
/// many weak pointers there are, plus one. Both are 1 when only one value
/// refers to it, which may then change it.
pub const HOLDERS: i32 = 0;
pub const WEAK: i32 = 8;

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
        // SAFETY: two words that come before what is shared.
        let holders = unsafe { (shared as *const [usize; 2]).read() };
        if start < 16 || holders != [2, 1] {
            return None;
        }
        // SAFETY: a `Vec` is three words, each of them initialized.
        let words = unsafe { (vec as *const [usize; 3]).read() };
        let place = |word: usize| {
            let at = words.iter().position(|w| *w == word)?;
            Some(start + at as i32 * 8)
        };
        let structure = Structure::find()?;
        let [option] = head(&Value::Option(None));
        let [ok] = head(&Value::Ok(Box::new(Value::Unit)));
        let [err] = head(&Value::Err(Box::new(Value::Unit)));
        let [enumeration] = head(&Value::user_enum("a", "b", Payload::None));
        if [ok, err] != [option + 1, option + 2] {
            return None;
        }
        let fields = Payload::Fields(Fields::default());
        // SAFETY: the enum is `repr(u8)`, so its first byte is its variant.
        let carries_fields = unsafe { std::ptr::from_ref(&fields).cast::<u8>().read() };
        // From where a value's `Fields` are to where an enum's are.
        let Payload::Fields(inner) = &fields else {
            return None;
        };
        let inner = std::ptr::from_ref(inner) as usize - std::ptr::from_ref(&fields) as usize;
        let carries = start + i32::try_from(offset_of!(EnumValue, payload)).ok()?;
        let from = carries + i32::try_from(inner).ok()? - structure.fields;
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
            structure: structure.tag,
            names: structure.names,
            inside: structure.inside,
            outside: structure.outside,
            enumeration,
            option,
            ok,
            err,
            variant: start + i32::try_from(offset_of!(EnumValue, variant)).ok()?,
            carries,
            carries_fields,
            enum_names: structure.names + from,
            enum_inside: structure.inside + from,
            enum_outside: structure.outside + from,
        })
    }
}

struct Structure {
    tag: u8,
    /// Its `Fields`.
    fields: i32,
    names: i32,
    inside: i32,
    outside: i32,
}

impl Structure {
    fn find() -> Option<Self> {
        let make = |names: &[&str]| {
            let names: Vec<Name> = names.iter().map(|n| Name::from(*n)).collect();
            let values = names.iter().map(|_| Value::Unit);
            Arc::new(StructValue {
                type_name: names[0],
                fields: Fields::new(Names::new(&names), values),
            })
        };
        let (two, three) = (make(&["a", "b"]), make(&["a", "b", "c"]));
        let shared = Value::UserStruct(Arc::clone(&two));
        let [tag] = head(&shared);
        // SAFETY: a struct's bytes from `DATA` on are its pointer.
        let pointer = unsafe {
            std::ptr::from_ref(&shared)
                .cast::<u8>()
                .add(DATA as usize)
                .cast::<usize>()
                .read()
        };
        let start = (Arc::as_ptr(&two) as usize).checked_sub(pointer)?;
        let fields = start + offset_of!(StructValue, fields);
        let values = fields + offset_of!(Fields, values);
        let size = std::mem::size_of::<smallvec::SmallVec<[Value; INSIDE]>>();
        let first = |s: &StructValue| s.fields.values.as_ptr() as usize;
        let inside = first(&two).checked_sub(pointer)?;
        if inside < values || inside >= values + size {
            return None;
        }
        // Where a word of `three` is the address of its values.
        let from = Arc::as_ptr(&three) as usize - start;
        let outside = (values..values + size).step_by(8).find(|at| {
            // SAFETY: inside the living struct, and aligned. A word that is
            // not in use may be anything, which a volatile read allows for.
            let word = unsafe { ((from + at) as *const usize).read_volatile() };
            word == first(&three)
        })?;
        Some(Self {
            tag,
            fields: i32::try_from(fields).ok()?,
            names: i32::try_from(fields + offset_of!(Fields, names)).ok()?,
            inside: i32::try_from(inside).ok()?,
            outside: i32::try_from(outside).ok()?,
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
    fn compiled_code_finds_fields() {
        let l = Layout::find().unwrap();
        for all in [
            &["p"][..],
            &["p", "q"],
            &["p", "q", "r"],
            &["p", "q", "r", "s"],
        ] {
            let names: Vec<Name> = all.iter().map(|n| Name::from(*n)).collect();
            let names = Names::new(&names);
            let values = (0..all.len()).map(|i| Value::int_i64(i as i64 + 5));
            let mut v = Value::user_struct("P", Fields::new(names, values));
            // Also as a copy, and after a change.
            for change in [false, true] {
                if let (true, Value::UserStruct(s)) = (change, &mut v) {
                    let shared = Arc::clone(s);
                    *Arc::make_mut(s).fields.at_mut(0).unwrap() = Value::int_i64(5);
                    drop(shared);
                }
                assert_eq!(head(&v), [l.structure]);
                // SAFETY: the offsets are those of a living struct.
                unsafe {
                    let word = |at: usize| (at as *const usize).read();
                    let s = word(std::ptr::from_ref(&v) as usize + DATA as usize);
                    assert_eq!(word(s + HOLDERS as usize), 1);
                    assert_eq!(word(s + WEAK as usize), 1);
                    assert_eq!(word(s + l.names as usize), names.address());
                    let values = if all.len() > INSIDE {
                        word(s + l.outside as usize)
                    } else {
                        s + l.inside as usize
                    };
                    let last = (values as *const Value).add(all.len() - 1);
                    assert_eq!(*last, Value::int_i64(all.len() as i64 + 4));
                }
            }
        }
    }

    #[test]
    fn compiled_code_finds_what_an_enum_carries() {
        let l = Layout::find().unwrap();
        for all in [&["p", "q"][..], &["p", "q", "r"]] {
            let names: Vec<Name> = all.iter().map(|n| Name::from(*n)).collect();
            let names = Names::new(&names);
            let values = (0..all.len()).map(|i| Value::int_i64(i as i64 + 5));
            let fields = Payload::Fields(Fields::new(names, values));
            let v = Value::user_enum("T", "V", fields);
            assert_eq!(head(&v), [l.enumeration]);
            // SAFETY: the offsets are those of a living enum.
            unsafe {
                let word = |at: usize| (at as *const usize).read();
                let e = word(std::ptr::from_ref(&v) as usize + DATA as usize);
                assert_eq!(word(e + HOLDERS as usize), 1);
                assert_eq!(word(e + l.variant as usize), Name::from("V").address());
                let carries = ((e + l.carries as usize) as *const u8).read();
                assert_eq!(carries, l.carries_fields);
                assert_eq!(word(e + l.enum_names as usize), names.address());
                let values = if all.len() > INSIDE {
                    word(e + l.enum_outside as usize)
                } else {
                    e + l.enum_inside as usize
                };
                let last = (values as *const Value).add(all.len() - 1);
                assert_eq!(*last, Value::int_i64(all.len() as i64 + 4));
            }
        }
        for other in [Payload::None, Payload::One(Value::Unit)] {
            // SAFETY: the enum is `repr(u8)`.
            let carries = unsafe { std::ptr::from_ref(&other).cast::<u8>().read() };
            assert_ne!(carries, l.carries_fields);
        }
        let word = |v: &Value| {
            let v = std::ptr::from_ref(v).cast::<u8>();
            // SAFETY: an `Option`'s second word is a box or null.
            unsafe { v.add(DATA as usize).cast::<usize>().read() }
        };
        assert_eq!(word(&Value::Option(None)), 0);
        assert_ne!(word(&Value::Option(Some(Box::new(Value::Unit)))), 0);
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
