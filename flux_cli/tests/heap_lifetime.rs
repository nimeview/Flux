//! Values under repeated compiled work: what is no longer reachable must be
//! released, and executors must not disturb each other.

use std::sync::Arc;
use std::thread;

use flux_cli::pipeline::{compile_with_mode, source_from};
use flux_runtime::{ExecutionMode, Executor, RuntimeValue};

// Each tick allocates an array, an enum, and a new distinct string
// (`trail` grows by one character), all unreachable after the next tick.
// `kept` stays, and each tick hands it around.
const PROGRAM: &str = "\
enum Shape { Circle(Int), Of([Int]), Empty }
event Tick(n: Int)
let mut total = 0
let mut trail = \"\"
let mut kept = [1, 2, 3]
fn area(s: Shape) -> Int { match s { Circle(r) => r * r, Of(xs) => xs[0], Empty => 0 } }
fn sum(xs: [Int]) -> Int {
  let mut acc = 0
  for x in xs { acc = acc + x }
  acc
}
on Tick(n) {
  let same = kept
  total = sum([n, n + 1, n + 2]) + area(Circle(n)) + sum(same) + area(Of(same)) - 7
  trail = trail + \"x\"
}
";

fn executor(mode: ExecutionMode) -> Executor {
    flux_jit::native::hot_after(1);
    compile_with_mode(source_from("heap.fl", PROGRAM), mode)
        .unwrap_or_else(|f| panic!("{:?}", f.diagnostics.errors))
        .executor
}

fn tick(executor: &mut Executor, n: i64) {
    executor.emit("Tick", RuntimeValue::int_i64(n));
    assert!(
        executor.runtime_error().is_none(),
        "{:?}",
        executor.runtime_error()
    );
}

fn expected_total(n: i64) -> RuntimeValue {
    RuntimeValue::int_i64(3 * n + 3 + n * n)
}

/// How many values hold the array `kept` is.
fn holders(executor: &Executor) -> usize {
    match executor.get_value("kept") {
        Some(RuntimeValue::Array(items)) => Arc::strong_count(&items) - 1,
        other => panic!("{other:?}"),
    }
}

#[test]
fn compiled_code_releases_what_it_held() {
    let mut jit = executor(ExecutionMode::Jit);
    tick(&mut jit, 0);
    let before = holders(&jit);
    for n in 1..2100 {
        tick(&mut jit, n);
    }
    assert_eq!(holders(&jit), before);
    let compiled = jit.jit_stats().unwrap().compiled;
    for name in ["on Tick", "sum", "area"] {
        assert!(compiled.iter().any(|c| c == name), "{compiled:?}");
    }
    assert_eq!(jit.get_value("total"), Some(expected_total(2099)));
    assert_eq!(
        jit.get_value("trail"),
        Some(RuntimeValue::string("x".repeat(2100)))
    );
}

#[test]
fn values_are_identical_to_the_vm() {
    let mut vm = executor(ExecutionMode::Vm);
    let mut jit = executor(ExecutionMode::Jit);
    for n in [0, 1, 7, -3, 40] {
        tick(&mut vm, n);
        tick(&mut jit, n);
        assert_eq!(jit.get_value("total"), vm.get_value("total"), "n={n}");
        assert_eq!(jit.get_value("trail"), vm.get_value("trail"), "n={n}");
    }
}

#[test]
fn concurrent_jit_executors_do_not_disturb_each_other() {
    thread::scope(|scope| {
        for worker in 0..4i64 {
            scope.spawn(move || {
                let mut jit = executor(ExecutionMode::Jit);
                for i in 0..500 {
                    let n = worker * 1000 + i;
                    tick(&mut jit, n);
                    assert_eq!(jit.get_value("total"), Some(expected_total(n)));
                }
                assert_eq!(
                    jit.get_value("trail"),
                    Some(RuntimeValue::string("x".repeat(500)))
                );
            });
        }
    });
}
