use super::{FlatFn, FlatProgram, Op};

/// Checks that `f` cannot leave its registers, its code, or `program`'s
/// tables. The interpreter does not check these again.
pub fn verify(f: &FlatFn, program: &FlatProgram) -> Result<(), String> {
    let fail = |at: usize, what: &str| Err(format!("`{}`, instruction {at}: {what}", f.name));
    if f.params > f.locals || f.locals > f.regs {
        return fail(0, "bad frame");
    }
    if f.locs.len() != f.code.len() {
        return fail(0, "bad locations");
    }
    if f.release.iter().any(|&r| r >= f.regs) {
        return fail(0, "bad release list");
    }
    // Running past the end is impossible if the last instruction never
    // falls through.
    if !matches!(f.code.last(), Some(Op::Return { .. } | Op::Jump { .. })) {
        return fail(f.code.len(), "code does not end");
    }
    let regs = usize::from(f.regs);
    let one = |r: u16| usize::from(r) < regs;
    let span = |a: u16, n: usize| usize::from(a) + n <= regs;
    let name = |n: u16| usize::from(n) < program.names.len();
    for (at, op) in f.code.iter().enumerate() {
        if op.target().is_some_and(|t| usize::from(t) >= f.code.len()) {
            return fail(at, "jump out of the code");
        }
        let ok = match *op {
            Op::Copy { d, a }
            | Op::Take { d, a }
            | Op::AddSmall { d, a, .. }
            | Op::SubSmall { d, a, .. }
            | Op::Neg { d, a }
            | Op::Not { d, a }
            | Op::BitNot { d, a }
            | Op::ToInt { d, a }
            | Op::ToFloat { d, a }
            | Op::Len { d, a }
            | Op::Sqrt { d, a } => one(d) && one(a),
            Op::Small { d, .. } => one(d),
            Op::Const { d, k } => one(d) && usize::from(k) < program.consts.len(),
            Op::Drop { a, n } => span(a, usize::from(n)),
            Op::Add { d, a, b }
            | Op::Sub { d, a, b }
            | Op::Mul { d, a, b }
            | Op::Div { d, a, b }
            | Op::Rem { d, a, b }
            | Op::Bits { d, a, b, .. }
            | Op::Compare { d, a, b, .. }
            | Op::Index { d, a, i: b } => one(d) && one(a) && one(b),
            // It holds both `a` and `i` at once.
            Op::SetIndex { a, i, v } => one(a) && one(i) && one(v) && a != i,
            Op::Cast { d, a, ty: n } | Op::Field { d, a, f: n } => one(d) && one(a) && name(n),
            Op::Jump { .. } => true,
            Op::JumpIf { a, .. }
            | Op::JumpCmpSmall { a, .. }
            | Op::JumpNotSmall { a, .. }
            | Op::Return { a } => one(a),
            Op::JumpCmp { a, b, .. } | Op::JumpNot { a, b, .. } | Op::Push { a, v: b } => {
                one(a) && one(b)
            }
            Op::Array { d, a, n } => one(d) && span(a, usize::from(n)),
            Op::Struct { d, a, s } => {
                one(d)
                    && program
                        .shapes
                        .get(usize::from(s))
                        .is_some_and(|s| span(a, s.fields.len()))
            }
            Op::ForStart { a } => span(a, 2),
            Op::ForNext { d, a, .. } => one(d) && span(a, 2),
            Op::Call { d, a, f } => {
                let f = usize::from(f);
                f < program.fns.len()
                    && one(d)
                    && program
                        .params
                        .get(f)
                        .is_some_and(|&n| span(a, usize::from(n)))
            }
            Op::CallNamed {
                argc,
                d,
                a,
                name: n,
            } => one(d) && span(a, usize::from(argc)) && name(n),
        };
        if !ok {
            return fail(at, "operand out of range");
        }
    }
    Ok(())
}
