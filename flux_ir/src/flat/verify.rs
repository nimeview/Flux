use super::{FlatFn, FlatProgram, Op, Shape, Step};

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
    // An operand's name is used with its hint.
    let name = |n: u16| usize::from(n) < f.names.len() && usize::from(n) < f.hints.len();
    let shape = |a: u16, s: &Shape| {
        let n = s.order.len();
        span(a, n) && s.names.len() == n && s.order.iter().all(|at| usize::from(*at) < n)
    };
    let node = |n: u16| usize::from(n) < program.nodes;
    let place = |p: u16, i: u16| {
        f.places.get(usize::from(p)).filter(|p| {
            let named =
                |s: &Step| matches!(s, Step::Index) || matches!(s, Step::Field(n) if name(*n));
            span(i, p.keys()) && p.steps.iter().all(named)
        })
    };
    let of_source = |p: u16, i: u16| {
        let source = place(p, i).and_then(|p| p.source);
        source.is_some_and(|source| node(source.n))
    };
    let params = |f: u16| program.params.get(usize::from(f)).map(|&n| usize::from(n));
    for (at, op) in f.code.iter().enumerate() {
        if op.target().is_some_and(|t| t >= f.code.len()) {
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
            | Op::Sqrt { d, a }
            | Op::Wrap { d, a, .. }
            | Op::Payload { d, a } => one(d) && one(a),
            Op::Unwrap { a, .. } => one(a),
            Op::Variant { d, e } => one(d) && usize::from(e) < program.variants.len(),
            Op::Enum { d, a, e } => one(d) && one(a) && usize::from(e) < program.variants.len(),
            Op::EnumFields { d, a, e } => {
                let v = program.variants.get(usize::from(e));
                let fields = v.and_then(|v| program.shapes.get(usize::from(v.fields?)));
                one(d) && fields.is_some_and(|s| shape(a, s))
            }
            Op::JumpVariant { a, n, .. } => one(a) && name(n),
            Op::IndexField { f, d, a, i } => one(d) && one(a) && one(i) && name(f.into()),
            Op::SetPlace { p, a, i, v } => place(p.into(), i).is_some_and(|p| {
                let keys = usize::from(i)..usize::from(i) + p.keys();
                one(a) && one(v) && a != v && !keys.contains(&usize::from(a))
            }),
            Op::SourcePart { d, p, i } => one(d) && of_source(p, i),
            Op::SetSource { p, i, v } => one(v) && of_source(p, i),
            Op::Read { d: r, n, .. } | Op::Write { a: r, n, .. } | Op::LetGo { a: r, n, .. } => {
                one(r) && node(n)
            }
            Op::Member { d, a, n } => one(d) && one(a) && node(n),
            Op::Emit { argc, a, n } => span(a, usize::from(argc)) && name(n),
            Op::EmitMember { argc, a, n } => span(a, usize::from(argc) + 1) && name(n),
            Op::Closure { count, d, a, n } => one(d) && span(a, usize::from(count)) && name(n),
            Op::CallValue { argc, d, a } => one(d) && span(a, usize::from(argc) + 1),
            Op::Construct { argc, d, a, t } => {
                one(d) && span(a, usize::from(argc)) && usize::from(t) < program.templates
            }
            Op::CallMember { d, a, f } => one(d) && params(f).is_some_and(|n| span(a, n + 1)),
            Op::Small { d, .. } => one(d),
            Op::Const { d, k } => one(d) && (k as usize) < program.consts.len(),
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
            Op::SetIndex { a, i, v } => one(a) && one(i) && one(v) && a != i && a != v,
            Op::Cast { d, a, ty: n }
            | Op::Field { d, a, f: n }
            | Op::IsVariant { d, a, n }
            | Op::PayloadField { d, a, f: n } => one(d) && one(a) && name(n),
            Op::Jump { .. } => true,
            Op::JumpIf { a, .. }
            | Op::JumpCmpSmall { a, .. }
            | Op::JumpNotSmall { a, .. }
            | Op::Return { a } => one(a),
            Op::JumpCmp { a, b, .. } | Op::JumpNot { a, b, .. } => one(a) && one(b),
            // What is stored is read while `a` is being written.
            Op::Push { a, v } => one(a) && one(v) && a != v,
            Op::Array { d, a, n } => one(d) && span(a, usize::from(n)),
            Op::Extend { d, a, n } => one(d) && d < a && span(a, usize::from(n)),
            Op::Struct { d, a, s } => {
                one(d)
                    && program
                        .shapes
                        .get(usize::from(s))
                        .is_some_and(|s| shape(a, s))
            }
            Op::ForStart { a } => span(a, 2),
            Op::ForNext { d, a, .. } => one(d) && span(a, 2),
            Op::Call { d, a, f } => one(d) && params(f).is_some_and(|n| span(a, n)),
            Op::CallNamed {
                argc,
                d,
                a,
                name: n,
            }
            | Op::Library {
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
