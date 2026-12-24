//! Values on their way to another thread.

use std::rc::Rc;
use std::sync::Arc;

use crate::{
    ClosureValue, Fields, FloatWidth, InstanceRef, IntWidth, Map, Name, Names, Payload, Value,
};

/// A copy of some values that shares nothing with them. A [`Value`] counts
/// its holders without a thought for other threads, so it stays on the thread
/// that made it; this can be sent, and gives equal values where it arrives.
#[derive(Debug, Default)]
pub struct SentValues {
    /// Each value after its parts, so that neither making them nor dropping
    /// this needs more stack for deeper values.
    steps: Vec<Step>,
}

/// Makes one value, out of as many of the last ones made as it says.
#[derive(Debug)]
enum Step {
    Int {
        width: IntWidth,
        bits: u64,
    },
    Float {
        width: FloatWidth,
        bits: u64,
    },
    Bool(bool),
    Char(u32),
    Unit,
    String(Box<str>),
    Bytes(Box<[u8]>),
    Array(usize),
    Struct(Name, Names),
    Enum(Name, Name),
    EnumOne(Name, Name),
    EnumFields(Name, Name, Names),
    Closure(Name, usize),
    None,
    Some,
    Ok,
    Err,
    /// So many keys, each followed by its value.
    Map(usize),
    /// The same instance: it lives until every thread lets go of it.
    Instance(Arc<InstanceRef>),
}

impl SentValues {
    pub fn new(values: &[Value]) -> Self {
        let mut sent = Self::default();
        values.iter().for_each(|v| sent.add(v));
        sent
    }

    fn add(&mut self, value: &Value) {
        let step = match value {
            Value::Int { width, bits } => Step::Int {
                width: *width,
                bits: *bits,
            },
            Value::Float { width, bits } => Step::Float {
                width: *width,
                bits: *bits,
            },
            Value::Bool(b) => Step::Bool(*b),
            Value::Char(c) => Step::Char(*c),
            Value::Unit => Step::Unit,
            Value::String(s) => Step::String(s.as_str().into()),
            Value::Bytes(b) => Step::Bytes(b.as_slice().into()),
            Value::Option(None) => Step::None,
            Value::Instance(i) => Step::Instance(Arc::clone(i)),
            _ => crate::deep_recursion(|| self.add_parts(value)),
        };
        self.steps.push(step);
    }

    /// Adds the parts of `value`, and gives the step that puts them together.
    fn add_parts(&mut self, value: &Value) -> Step {
        match value {
            Value::Array(items) => {
                items.iter().for_each(|v| self.add(v));
                Step::Array(items.len())
            }
            Value::UserStruct(s) => {
                s.fields.values().for_each(|v| self.add(v));
                Step::Struct(s.type_name, s.fields.names())
            }
            Value::UserEnum(e) => match &e.payload {
                Payload::None => Step::Enum(e.type_name, e.variant),
                Payload::One(v) => {
                    self.add(v);
                    Step::EnumOne(e.type_name, e.variant)
                }
                Payload::Fields(fields) => {
                    fields.values().for_each(|v| self.add(v));
                    Step::EnumFields(e.type_name, e.variant, fields.names())
                }
            },
            Value::Closure(c) => {
                c.captured.iter().for_each(|v| self.add(v));
                Step::Closure(c.function, c.captured.len())
            }
            Value::Option(Some(v)) => {
                self.add(v);
                Step::Some
            }
            Value::Ok(v) => {
                self.add(v);
                Step::Ok
            }
            Value::Err(v) => {
                self.add(v);
                Step::Err
            }
            Value::Map(entries) => {
                for (key, v) in entries.iter() {
                    self.add(key);
                    self.add(v);
                }
                Step::Map(entries.len())
            }
            _ => unreachable!("`add` handles values without parts"),
        }
    }

    /// The values, for this thread.
    pub fn into_values(self) -> Vec<Value> {
        let mut made: Vec<Value> = Vec::new();
        for step in self.steps {
            let mut last = |n: usize| made.split_off(made.len() - n);
            let mut one = || Box::new(last(1).remove(0));
            let value = match step {
                Step::Int { width, bits } => Value::Int { width, bits },
                Step::Float { width, bits } => Value::Float { width, bits },
                Step::Bool(b) => Value::Bool(b),
                Step::Char(c) => Value::Char(c),
                Step::Unit => Value::Unit,
                Step::String(s) => Value::string(&*s),
                Step::Bytes(b) => Value::Bytes(Rc::new(b.into_vec())),
                Step::Array(n) => Value::array(last(n)),
                Step::Struct(name, names) => {
                    Value::user_struct(name, Fields::new(names, last(names.len())))
                }
                Step::Enum(name, variant) => Value::user_enum(name, variant, Payload::None),
                Step::EnumOne(name, variant) => {
                    Value::user_enum(name, variant, Payload::One(*one()))
                }
                Step::EnumFields(name, variant, names) => {
                    let fields = Fields::new(names, last(names.len()));
                    Value::user_enum(name, variant, Payload::Fields(fields))
                }
                Step::Closure(function, n) => Value::Closure(Rc::new(ClosureValue {
                    function,
                    captured: last(n),
                })),
                Step::None => Value::Option(None),
                Step::Some => Value::Option(Some(one())),
                Step::Ok => Value::Ok(one()),
                Step::Err => Value::Err(one()),
                Step::Map(n) => {
                    let mut entries = Map::new();
                    let mut parts = last(2 * n).into_iter();
                    while let (Some(key), Some(v)) = (parts.next(), parts.next()) {
                        // They were in a map, so they fit in one.
                        let _ = entries.insert(key, v);
                    }
                    Value::Map(Rc::new(entries))
                }
                Step::Instance(i) => Value::Instance(Rc::new(i)),
            };
            made.push(value);
        }
        made
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::InstanceMailbox;

    fn one_of_each() -> Vec<Value> {
        let fields = |names: &[&str]| {
            let pairs = names.iter().zip(1..);
            Fields::from_pairs(pairs.map(|(name, i)| ((*name).into(), Value::int_i64(i))))
        };
        let mut map = Map::new();
        map.insert(Value::string("b"), Value::array(vec![Value::Unit]))
            .unwrap();
        map.insert(Value::string("a"), Value::Bool(true)).unwrap();
        vec![
            Value::Int {
                width: IntWidth::U8,
                bits: 200,
            },
            Value::float_f64(0.5),
            Value::Char(1078),
            Value::string("a text longer than what fits inside"),
            Value::array(vec![]),
            Value::array(vec![
                Value::string("x"),
                Value::array(vec![Value::int_i64(3)]),
            ]),
            Value::Bytes(Rc::new(vec![1, 2])),
            Value::user_struct("P", fields(&["x", "y"])),
            Value::tuple(vec![Value::int_i64(1), Value::string("t"), Value::Unit]),
            Value::user_enum("E", "None", Payload::None),
            Value::user_enum("E", "One", Payload::One(Value::Bool(false))),
            Value::user_enum("E", "Three", Payload::Fields(fields(&["a", "b", "c"]))),
            Value::Closure(Rc::new(ClosureValue {
                function: "f".into(),
                captured: vec![Value::int_i64(9), Value::string("c")],
            })),
            Value::Option(None),
            Value::Option(Some(Box::new(Value::Ok(Box::new(Value::int_i64(1)))))),
            Value::Err(Box::new(Value::string("e"))),
            Value::Map(Rc::new(map)),
        ]
    }

    #[test]
    fn what_arrives_equals_what_was_sent() {
        let sent = SentValues::new(&one_of_each());
        std::thread::spawn(move || assert_eq!(sent.into_values(), one_of_each()))
            .join()
            .unwrap();
    }

    #[test]
    fn a_deep_value_can_be_sent_or_dropped_on_the_way() {
        let mut deep = Value::Unit;
        for _ in 0..200_000 {
            deep = Value::user_enum("List", "Node", Payload::One(deep));
        }
        let sent = SentValues::new(std::slice::from_ref(&deep));
        assert_eq!(sent.into_values(), [deep.clone()]);
        drop(SentValues::new(&[deep]));
    }

    #[test]
    fn an_instance_lives_until_every_thread_lets_go() {
        let mailbox = Arc::new(InstanceMailbox::default());
        let here = Value::Instance(Rc::new(Arc::new(InstanceRef {
            id: 7,
            type_name: "C".into(),
            mailbox: Arc::clone(&mailbox),
        })));
        let sent = SentValues::new(&[here.clone(), here.clone()]);
        drop(here);
        assert!(mailbox.is_empty());
        std::thread::spawn(move || drop(sent.into_values()))
            .join()
            .unwrap();
        assert_eq!(mailbox.take(), [7]);
    }
}
