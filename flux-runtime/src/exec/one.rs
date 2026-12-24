//! One instruction at a time: what compiled code leaves to the VM, and what
//! the VM's loop does so seldom that its own code need not hold it.

use flux_ir::flat::{Bits, Cmp, FlatFn, Op, Wrap};
use flux_value::{ArithError, BitOp, NumOp, Payload};

use super::flat::{
    append, arith, compare, copy, extend, field, find_place, int, is_variant, loop_items,
    new_closure, new_enum, new_struct, payload_field, set_place, FlatCode,
};
use super::place::{self, Key};
use super::values::{extract_variant_payload, index_value};
use super::Executor;
use crate::graph::RuntimeValue;

/// The registers of one frame, as the instructions use them.
struct Regs<'a> {
    all: &'a mut [RuntimeValue],
    locals: u16,
}

impl Regs<'_> {
    fn get(&self, r: u16) -> &RuntimeValue {
        &self.all[usize::from(r)]
    }

    fn get_mut(&mut self, r: u16) -> &mut RuntimeValue {
        &mut self.all[usize::from(r)]
    }

    fn put(&mut self, r: u16, v: RuntimeValue) {
        self.all[usize::from(r)] = v;
    }

    fn take(&mut self, r: u16) -> RuntimeValue {
        std::mem::replace(self.get_mut(r), RuntimeValue::Unit)
    }

    /// A temporary is moved out, a local copied.
    fn value(&mut self, r: u16) -> RuntimeValue {
        if r >= self.locals {
            self.take(r)
        } else {
            copy(self.get(r))
        }
    }

    /// Releases a temporary an instruction has only looked at.
    fn release(&mut self, r: u16) {
        if r >= self.locals {
            self.put(r, RuntimeValue::Unit);
        }
    }

    fn span(&mut self, a: u16, n: usize) -> &mut [RuntimeValue] {
        let a = usize::from(a);
        &mut self.all[a..a + n]
    }

    fn collect(&mut self, a: u16, n: usize) -> Vec<RuntimeValue> {
        let values = self.span(a, n).iter_mut();
        values
            .map(|v| std::mem::replace(v, RuntimeValue::Unit))
            .collect()
    }

    /// Releases the temporaries that were a place's indices.
    fn release_keys(&mut self, i: u16, n: usize) {
        (i..i + n as u16).for_each(|r| self.release(r));
    }
}

/// A field's name, with where it probably is.
fn name(f: &FlatFn, n: u16) -> (flux_value::Name, usize) {
    let n = usize::from(n);
    (f.names[n], usize::from(f.hints[n]))
}

impl Executor {
    /// Does instruction `at` of function `function`, whose registers are
    /// `regs`: the number of the next one, or `None` after a runtime error,
    /// which does not name the function yet.
    #[inline(never)]
    pub(super) fn one(
        &mut self,
        code: &FlatCode,
        function: usize,
        at: usize,
        regs: &mut [RuntimeValue],
    ) -> Option<usize> {
        let f = code.function(function)?;
        match self.do_one(code, f, function, at, regs) {
            Ok(next) if self.trap.is_none() => Some(next),
            Ok(_) => None,
            Err(e) => {
                self.raise(e);
                None
            }
        }
    }

    /// [`Self::one`]; an error may also be in `self.trap` already, and then
    /// what is returned does not matter.
    fn do_one(
        &mut self,
        code: &FlatCode,
        f: &FlatFn,
        function: usize,
        at: usize,
        regs: &mut [RuntimeValue],
    ) -> Result<usize, ArithError> {
        let mut r = Regs {
            all: regs,
            locals: f.locals,
        };
        let next = at + 1;
        let jump = |when: bool, t: u16| Ok(if when { usize::from(t) } else { next });
        // Reads two registers, and releases those that are temporaries.
        let two = |r: &mut Regs<'_>, a: u16, b: u16, c: Cmp| {
            let is = compare(c, r.get(a), r.get(b));
            r.release(a);
            r.release(b);
            is
        };
        let (d, v) = match f.code[at] {
            Op::Const { d, k } => (d, code.constant(k as usize).clone()),
            Op::Add { d, a, b }
                if (a >= f.locals || a == d)
                    && a != b
                    && matches!(
                        (r.get(a), r.get(b)),
                        (RuntimeValue::String(_), RuntimeValue::String(_))
                    ) =>
            {
                let mut v = r.take(a);
                append(&mut v, r.get(b))?;
                r.release(b);
                (d, v)
            }
            op @ (Op::Add { d, a, b }
            | Op::Sub { d, a, b }
            | Op::Mul { d, a, b }
            | Op::Div { d, a, b }
            | Op::Rem { d, a, b }) => {
                let op = match op {
                    Op::Add { .. } => NumOp::Add,
                    Op::Sub { .. } => NumOp::Sub,
                    Op::Mul { .. } => NumOp::Mul,
                    Op::Div { .. } => NumOp::Div,
                    _ => NumOp::Rem,
                };
                let v = arith(op, r.get(a), r.get(b));
                r.release(a);
                r.release(b);
                (d, v?)
            }
            Op::AddSmall { d, a, k } => (d, arith(NumOp::Add, r.get(a), &int(k.into()))?),
            Op::SubSmall { d, a, k } => (d, arith(NumOp::Sub, r.get(a), &int(k.into()))?),
            Op::Neg { d, a } => (d, flux_value::negate(r.get(a))?),
            Op::Not { d, a } => {
                let v = r.get(a).as_bool().unwrap_or(false);
                (d, RuntimeValue::Bool(!v))
            }
            Op::Bits { op, d, a, b } => (d, flux_value::bitwise(bits(op), r.get(a), r.get(b))?),
            Op::BitNot { d, a } => (d, flux_value::bit_not(r.get(a))?),
            Op::Compare { c, d, a, b } => (d, RuntimeValue::Bool(two(&mut r, a, b, c))),
            Op::ToInt { d, a } => (d, flux_value::cast(r.get(a), "Int64")?),
            Op::ToFloat { d, a } => (d, flux_value::cast(r.get(a), "Float64")?),
            Op::Cast { d, a, ty } => {
                let v = flux_value::cast(r.get(a), &f.names[usize::from(ty)]);
                r.release(a);
                (d, v?)
            }

            Op::JumpIf { when, a, t } => {
                return jump(r.get(a).as_bool().unwrap_or(false) == when, t)
            }
            Op::JumpCmp { c, a, b, t } => return jump(two(&mut r, a, b, c), t),
            Op::JumpNot { c, a, b, t } => return jump(!two(&mut r, a, b, c), t),
            Op::JumpCmpSmall { c, a, k, t } => {
                return jump(compare(c, r.get(a), &int(k.into())), t)
            }
            Op::JumpNotSmall { c, a, k, t } => {
                return jump(!compare(c, r.get(a), &int(k.into())), t)
            }

            Op::Array { d, a, n } => (d, RuntimeValue::array(r.collect(a, n.into()))),
            Op::Extend { d, a, n } => {
                let mut array = r.take(d);
                extend(&mut array, r.span(a, n.into()));
                (d, array)
            }
            Op::Index { d, a, i } => {
                let v = index_value(r.get(a), r.get(i));
                r.release(i);
                (d, v?)
            }
            Op::SetIndex { a, i, v } => {
                let (v, key) = (r.value(v), copy(r.get(i)));
                place::update(r.get_mut(a), &[Key::Index(key)], v)?;
                r.release(i);
                return Ok(next);
            }
            Op::Push { a, v } => {
                let args = [r.take(a), r.value(v)];
                (a, self.call_function("push", &args))
            }
            Op::Len { d, a } => (d, self.call_function("len", r.span(a, 1))),
            Op::Sqrt { d, a } => (d, self.call_function("sqrt", r.span(a, 1))),
            Op::Struct { d, a, s } => {
                let shape = code.shape(s.into());
                (d, new_struct(shape, r.span(a, shape.order.len())))
            }
            Op::Field { d, a, f: n } => (d, copy(field(r.get(a), name(f, n)))),
            Op::IndexField { f: n, d, a, i } => {
                let v = index_value(r.get(a), r.get(i));
                r.release(i);
                (d, copy(field(&v?, name(f, n.into()))))
            }
            Op::SetPlace { p, a, i, v } => {
                let place = &f.places[usize::from(p)];
                let v = r.value(v);
                let keys: Vec<_> = r.span(i, place.keys()).to_vec();
                match find_place(r.get_mut(a), &place.steps, &keys, f)? {
                    Some(part) => *part = v,
                    None => set_place(r.get_mut(a), &place.steps, &keys, v, f)?,
                }
                r.release_keys(i, keys.len());
                return Ok(next);
            }

            Op::Variant { d, e } => (d, code.unit(e.into()).clone()),
            Op::Enum { d, a, e } => {
                let payload = Payload::One(r.value(a));
                (d, new_enum(code.variant(e.into()), payload))
            }
            Op::EnumFields { d, a, e } => {
                let variant = code.variant(e.into());
                let shape = variant.fields.ok_or(ArithError::Internal)?;
                let shape = code.shape(shape.into());
                let fields = shape.fields(r.span(a, shape.order.len()));
                (d, new_enum(variant, Payload::Fields(fields)))
            }
            Op::Wrap { w, d, a } => {
                let v = Box::new(r.value(a));
                let v = match w {
                    Wrap::Some => RuntimeValue::Option(Some(v)),
                    Wrap::Ok => RuntimeValue::Ok(v),
                    Wrap::Err => RuntimeValue::Err(v),
                };
                (d, v)
            }
            Op::IsVariant { d, a, n } => {
                let is = is_variant(r.get(a), &f.names[usize::from(n)]);
                (d, RuntimeValue::Bool(is))
            }
            Op::JumpVariant { when, a, n, t } => {
                let is = is_variant(r.get(a), &f.names[usize::from(n)]);
                r.release(a);
                return jump(is == when, t);
            }
            Op::Payload { d, a } => (d, extract_variant_payload(Some(r.get(a)), None)),
            Op::PayloadField { d, a, f: n } => (d, payload_field(r.get(a), name(f, n))),
            Op::Unwrap { a, t } => match r.take(a) {
                RuntimeValue::Ok(v) | RuntimeValue::Option(Some(v)) => {
                    r.put(a, *v);
                    return jump(true, t);
                }
                failed => (a, failed),
            },

            Op::ForStart { a } => {
                let items = loop_items(r.take(a));
                r.put(a, items);
                (a + 1, int(0))
            }
            Op::ForNext { d, a, t } => {
                let at = r.get(a + 1).as_int().map_or(usize::MAX, |at| at as usize);
                let Some(item) = r.get_mut(a).next_item(at) else {
                    return Ok(next);
                };
                r.put(a + 1, int(at as i64 + 1));
                r.put(d, item);
                return jump(true, t);
            }

            Op::Call { d, a, f: callee } => {
                let func = code.called(callee.into());
                let args = r.span(a, func.params.len());
                let v = self.call_user(&func.name, func, args);
                args.fill(RuntimeValue::Unit);
                (d, v)
            }
            Op::Library { argc, d, a, name } => {
                let args = r.span(a, argc.into());
                let direct = code.library(function, name.into());
                let v = match direct.and_then(|call| call(args)) {
                    Some(v) => v,
                    None => self.call_library(&f.names[usize::from(name)], args),
                };
                args.fill(RuntimeValue::Unit);
                (d, v)
            }
            Op::CallNamed { argc, d, a, name } => {
                let args = r.span(a, argc.into());
                let v = self.call_function(&f.names[usize::from(name)], args);
                args.fill(RuntimeValue::Unit);
                (d, v)
            }
            Op::Closure { count, d, a, n } => {
                let captured = r.span(a, count.into());
                (d, new_closure(f.names[usize::from(n)], captured))
            }
            Op::CallValue { argc, d, a } => {
                let callee = r.take(a);
                let mut callback = self
                    .callback(&callee, argc.into())
                    .ok_or(ArithError::Internal)?;
                let args = r.span(a + 1, argc.into());
                let v = self.call_callback(&mut callback, args);
                self.done_with(callback);
                args.fill(RuntimeValue::Unit);
                (d, v)
            }

            Op::Read { own, d, n } => match self.read_node(own, n) {
                Some(v) => (d, copy(v)),
                None => return Ok(next),
            },
            Op::Write { own, a, n } => {
                let v = r.value(a);
                self.write_node(own, n, v);
                return Ok(next);
            }
            Op::LetGo { own, a, n } => {
                if let Some(id) = self.node_at(own, n) {
                    self.let_go(id, Some(r.get(a)));
                }
                return Ok(next);
            }
            Op::SourcePart { d, p, i } => {
                let place = &f.places[usize::from(p)];
                (d, self.source_part(place, r.span(i, place.keys()), f)?)
            }
            Op::SetSource { p, i, v } => {
                let place = &f.places[usize::from(p)];
                let v = r.value(v);
                let result = self.set_source_part(place, r.span(i, place.keys()), v, f);
                r.release_keys(i, place.keys());
                result?;
                return Ok(next);
            }
            Op::Emit { argc, a, n } => {
                let values = r.collect(a, argc.into());
                self.emit_values(&f.names[usize::from(n)], values);
                return Ok(next);
            }
            Op::Member { d, a, n } => (d, self.read_member_at(r.get(a), n.into())),
            Op::Construct { argc, d, a, t } => {
                let args = r.collect(a, argc.into());
                (d, self.construct(t.into(), args))
            }
            Op::CallMember { d, a, f: callee } => {
                let func = code.called(callee.into());
                let args = r.span(a, func.params.len() + 1);
                let v = self.call_member_fn(func, args);
                args.fill(RuntimeValue::Unit);
                (d, v)
            }
            Op::EmitMember { argc, a, n } => {
                let values = r.collect(a, usize::from(argc) + 1);
                self.emit_member(&f.names[usize::from(n)], values);
                return Ok(next);
            }

            // Compiled code does these itself, always.
            Op::Copy { .. }
            | Op::Take { .. }
            | Op::Drop { .. }
            | Op::Small { .. }
            | Op::Jump { .. }
            | Op::Return { .. } => return Err(ArithError::Internal),
        };
        if self.trap.is_none() {
            r.put(d, v);
        }
        Ok(next)
    }
}

pub(super) fn bits(op: Bits) -> BitOp {
    match op {
        Bits::And => BitOp::And,
        Bits::Or => BitOp::Or,
        Bits::Xor => BitOp::Xor,
        Bits::Shl => BitOp::Shl,
        Bits::Shr => BitOp::Shr,
    }
}
