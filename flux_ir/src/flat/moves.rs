//! A copy of a local that nothing reads again becomes a move.
//!
//! Without this a `mut` parameter is copied on its first write: the caller's
//! `xs = f(xs)` and the function's own `let mut ys = xs` would each keep a
//! second holder of the array.

use super::{FlatFn, FlatProgram, Op, Reg};

/// Above this many (instruction, 64 registers) pairs the pass is skipped.
const LIMIT: usize = 1 << 18;

pub(super) fn move_last_uses(f: &mut FlatFn, program: &FlatProgram) {
    let copies = |op: &Op| matches!(op, Op::Copy { a, .. } if *a < f.locals);
    if !f.code.iter().any(copies) {
        return;
    }
    // Only locals are copied, so only they matter.
    let words = usize::from(f.locals).div_ceil(64);
    let n = f.code.len();
    if n * words > LIMIT {
        return;
    }
    // Per instruction: the locals read at or after it, before a write.
    let mut live = vec![0u64; (n + 1) * words];
    let mut now = vec![0u64; words];
    loop {
        let mut changed = false;
        for at in (0..n).rev() {
            let op = f.code[at];
            now.fill(0);
            let mut follow = |next: usize| {
                for (w, bits) in now.iter_mut().zip(&live[next * words..]) {
                    *w |= bits;
                }
            };
            if !matches!(op, Op::Jump { .. } | Op::Return { .. }) {
                follow(at + 1);
            }
            if let Some(t) = op.target() {
                follow(t);
            }
            if let Some(d) = op.always_writes().filter(|&d| d < f.locals) {
                now[usize::from(d) / 64] &= !(1 << (d % 64));
            }
            op.reads(f, program, |r| {
                if r < f.locals {
                    now[usize::from(r) / 64] |= 1 << (r % 64);
                }
            });
            let before = &mut live[at * words..(at + 1) * words];
            if before != now {
                before.copy_from_slice(&now);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    for at in 0..n {
        if let Op::Copy { d, a } = f.code[at] {
            let next = live
                .get((at + 1) * words + usize::from(a) / 64)
                .copied()
                .unwrap_or(0);
            if a < f.locals && a != d && next >> (a % 64) & 1 == 0 {
                f.code[at] = Op::Take { d, a };
            }
        }
    }
}

impl Op {
    /// Calls `see` with every register whose value the instruction uses.
    pub fn reads(&self, f: &FlatFn, program: &FlatProgram, mut see: impl FnMut(Reg)) {
        let mut span = |a: Reg, n: usize| {
            for r in usize::from(a)..usize::from(a) + n {
                see(r as Reg);
            }
        };
        match *self {
            Op::Copy { a, .. }
            | Op::Take { a, .. }
            | Op::AddSmall { a, .. }
            | Op::SubSmall { a, .. }
            | Op::Neg { a, .. }
            | Op::Not { a, .. }
            | Op::BitNot { a, .. }
            | Op::ToInt { a, .. }
            | Op::ToFloat { a, .. }
            | Op::Cast { a, .. }
            | Op::JumpIf { a, .. }
            | Op::JumpCmpSmall { a, .. }
            | Op::JumpNotSmall { a, .. }
            | Op::Len { a, .. }
            | Op::Sqrt { a, .. }
            | Op::Field { a, .. }
            | Op::Enum { a, .. }
            | Op::Wrap { a, .. }
            | Op::IsVariant { a, .. }
            | Op::JumpVariant { a, .. }
            | Op::Payload { a, .. }
            | Op::PayloadField { a, .. }
            | Op::Unwrap { a, .. }
            | Op::Write { a, .. }
            | Op::LetGo { a, .. }
            | Op::Member { a, .. }
            | Op::Return { a } => span(a, 1),
            Op::Add { a, b, .. }
            | Op::Sub { a, b, .. }
            | Op::Mul { a, b, .. }
            | Op::Div { a, b, .. }
            | Op::Rem { a, b, .. }
            | Op::Bits { a, b, .. }
            | Op::Compare { a, b, .. }
            | Op::JumpCmp { a, b, .. }
            | Op::JumpNot { a, b, .. }
            | Op::Index { a, i: b, .. }
            | Op::IndexField { a, i: b, .. }
            | Op::Push { a, v: b } => {
                span(a, 1);
                span(b, 1);
            }
            Op::SetIndex { a, i, v } => {
                span(a, 1);
                span(i, 1);
                span(v, 1);
            }
            Op::SetPlace { p, a, i, v } => {
                span(a, 1);
                span(v, 1);
                let keys = f.places.get(usize::from(p)).map_or(0, Place::keys);
                span(i, keys);
            }
            Op::Array { a, n, .. } => span(a, usize::from(n)),
            Op::Extend { d, a, n } => {
                span(d, 1);
                span(a, usize::from(n));
            }
            Op::Struct { a, s, .. } => {
                let fields = program.shapes.get(usize::from(s));
                span(a, fields.map_or(0, |s| s.order.len()));
            }
            Op::EnumFields { a, e, .. } => {
                let v = program.variants.get(usize::from(e));
                let fields = v.and_then(|v| program.shapes.get(usize::from(v.fields?)));
                span(a, fields.map_or(0, |s| s.order.len()));
            }
            Op::ForStart { a } => span(a, 1),
            Op::ForNext { a, .. } => span(a, 2),
            Op::Call { a, f, .. } => {
                let params = program.params.get(usize::from(f)).copied();
                span(a, params.map_or(0, usize::from));
            }
            Op::CallNamed { a, argc, .. }
            | Op::Library { a, argc, .. }
            | Op::Closure { a, count: argc, .. }
            | Op::Construct { a, argc, .. }
            | Op::Emit { a, argc, .. } => span(a, usize::from(argc)),
            Op::CallValue { a, argc, .. } | Op::EmitMember { a, argc, .. } => {
                span(a, usize::from(argc) + 1);
            }
            Op::CallMember { a, f, .. } => {
                let params = program.params.get(usize::from(f)).copied();
                span(a, params.map_or(0, usize::from) + 1);
            }
            Op::SourcePart { p, i, .. } => {
                span(i, f.places.get(usize::from(p)).map_or(0, Place::keys));
            }
            Op::SetSource { p, i, v } => {
                span(v, 1);
                span(i, f.places.get(usize::from(p)).map_or(0, Place::keys));
            }
            Op::Drop { .. }
            | Op::Small { .. }
            | Op::Const { .. }
            | Op::Variant { .. }
            | Op::Read { .. }
            | Op::Jump { .. } => {}
        }
    }

    /// The register it replaces on every path, if it is one alone.
    pub fn always_writes(&self) -> Option<Reg> {
        match *self {
            Op::Copy { d, .. }
            | Op::Take { d, .. }
            | Op::Small { d, .. }
            | Op::Const { d, .. }
            | Op::Add { d, .. }
            | Op::Sub { d, .. }
            | Op::Mul { d, .. }
            | Op::Div { d, .. }
            | Op::Rem { d, .. }
            | Op::AddSmall { d, .. }
            | Op::SubSmall { d, .. }
            | Op::Neg { d, .. }
            | Op::Not { d, .. }
            | Op::Bits { d, .. }
            | Op::BitNot { d, .. }
            | Op::Compare { d, .. }
            | Op::ToInt { d, .. }
            | Op::ToFloat { d, .. }
            | Op::Cast { d, .. }
            | Op::Array { d, .. }
            | Op::Index { d, .. }
            | Op::IndexField { d, .. }
            | Op::Len { d, .. }
            | Op::Sqrt { d, .. }
            | Op::Struct { d, .. }
            | Op::Field { d, .. }
            | Op::Variant { d, .. }
            | Op::Enum { d, .. }
            | Op::EnumFields { d, .. }
            | Op::Wrap { d, .. }
            | Op::IsVariant { d, .. }
            | Op::Payload { d, .. }
            | Op::PayloadField { d, .. }
            | Op::Call { d, .. }
            | Op::CallNamed { d, .. }
            | Op::Closure { d, .. }
            | Op::CallValue { d, .. }
            | Op::Read { d, .. }
            | Op::SourcePart { d, .. }
            | Op::Member { d, .. }
            | Op::Construct { d, .. }
            | Op::CallMember { d, .. }
            | Op::Library { d, .. } => Some(d),
            // `ForNext` and `Unwrap` write only on one of their paths.
            _ => None,
        }
    }
}

use super::Place;
