//! The flat bytecode compiler: what it covers, and that `verify` refuses
//! code the interpreter could not run safely.

use flux_diagnostics::{DiagnosticBag, SourceId};
use flux_ir::flat::{compile, verify, Cmp, FlatFn, FlatProgram, Op, Place, Step};

fn flat(src: &str) -> FlatProgram {
    let mut diags = DiagnosticBag::new();
    let ast = flux_syntax::parse_program(SourceId(0), src, &mut diags).unwrap();
    let hir = flux_hir::lower_program(&ast, &mut diags).unwrap();
    let mut ir = flux_ir::lower_to_ir(&hir, SourceId(0), &mut diags).unwrap();
    flux_ir::resolve_locals(&mut ir);
    let flat = compile(&ir);
    for f in flat.fns.iter().flatten() {
        assert_eq!(verify(f, &flat), Ok(()), "{f:?}");
    }
    flat
}

fn covered(src: &str) -> bool {
    flat(src).fns[0].is_some()
}

#[test]
fn covers_numbers_loops_calls_arrays_and_tuples() {
    assert!(covered(
        "fn fib(n: Int) -> Int { if n < 2 { n } else { fib(n - 1) + fib(n - 2) } }"
    ));
    assert!(covered(
        "import collections { push, len, range }\nfn f(n: Int) -> (Int, Float) {\n    let mut xs: [Int] = []\n    for i in range(0, n) {\n        if i == 3 { continue }\n        if i > 7 && i % 2 == 0 { break }\n        xs = push(xs, i * i)\n    }\n    let mut k = 0\n    while k < len(xs) {\n        xs[k] += 1\n        k = k + 1\n    }\n    (xs[0], 1.5)\n}"
    ));
}

#[test]
fn leaves_reactive_reads_and_closures_to_the_vm() {
    assert!(!covered("let mut a = 1\ntrack fn f() -> Int { a + 1 }"));
    assert!(!covered(
        "import collections { map }\nfn f(k: Int) -> [Int] { map([1, 2], |x| x + k) }"
    ));
}

#[test]
fn a_comparison_and_its_branch_are_one_instruction() {
    let p = flat("fn f(n: Int) -> Int { if n < 2 { 1 } else { 5 } }");
    let code = &p.fns[0].as_ref().unwrap().code;
    assert!(
        matches!(
            code[0],
            Op::JumpNotSmall {
                c: Cmp::Lt,
                a: 0,
                k: 2,
                ..
            }
        ),
        "{code:?}"
    );
}

#[test]
fn verify_refuses_what_would_leave_a_frame_or_a_table() {
    let program = flat("fn g(a: Int, b: Int) -> Int { a + b }");
    let with = |code: Vec<Op>| {
        let f = FlatFn {
            name: "t".into(),
            params: 0,
            locals: 1,
            regs: 2,
            locs: vec![None; code.len()],
            code,
            release: vec![0],
            names: Vec::new(),
            hints: Vec::new(),
            places: vec![Place(vec![Step::Index, Step::Index])],
        };
        verify(&f, &program)
    };
    let ret = Op::Return { a: 0 };
    assert!(with(vec![ret]).is_ok());
    let bad = [
        vec![],
        vec![Op::Small { d: 0, k: 1 }],
        vec![Op::Copy { d: 2, a: 0 }, ret],
        vec![Op::Jump { t: 2 }, ret],
        vec![Op::Const { d: 0, k: 999 }, ret],
        vec![
            Op::Cast {
                d: 0,
                a: 0,
                ty: 999,
            },
            ret,
        ],
        vec![Op::Call { d: 0, a: 0, f: 9 }, ret],
        // `g` takes two arguments; only one register is left.
        vec![Op::Call { d: 0, a: 1, f: 0 }, ret],
        vec![Op::Array { d: 0, a: 1, n: 2 }, ret],
        vec![Op::Struct { d: 0, a: 0, s: 999 }, ret],
        vec![Op::ForStart { a: 1 }, ret],
        vec![Op::SetIndex { a: 0, i: 0, v: 1 }, ret],
        vec![Op::SetIndex { a: 0, i: 1, v: 0 }, ret],
        vec![Op::Push { a: 0, v: 0 }, ret],
        vec![Op::Variant { d: 0, e: 9 }, ret],
        vec![Op::EnumFields { d: 0, a: 0, e: 9 }, ret],
        vec![Op::PayloadField { d: 0, a: 0, f: 9 }, ret],
        vec![Op::Unwrap { a: 0, t: 7 }, ret],
        vec![
            Op::SetPlace {
                p: 1,
                a: 0,
                i: 1,
                v: 1,
            },
            ret,
        ],
        // The place takes two indices: one is past the frame, or is `a`.
        vec![
            Op::SetPlace {
                p: 0,
                a: 0,
                i: 1,
                v: 1,
            },
            ret,
        ],
        vec![
            Op::SetPlace {
                p: 0,
                a: 1,
                i: 0,
                v: 1,
            },
            ret,
        ],
    ];
    for code in bad {
        let shown = format!("{code:?}");
        assert!(with(code).is_err(), "accepted {shown}");
    }
}
