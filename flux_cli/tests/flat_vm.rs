//! The VM: values, runtime errors, and their traces, for written and generated
//! programs. `recorded` holds what each must give.

mod recorded;

use flux_cli::pipeline::{compile_with_mode, source_from};
use flux_runtime::{ExecutionMode, RuntimeValue};
use recorded::Recorded;

static WRITTEN: Recorded = Recorded::new("written.txt");
static GENERATED: Recorded = Recorded::new("generated.txt");

/// Two lines before every program.
const IMPORTS: &str =
    "import collections { len, map, push, range, reduce, set }\nimport testing { assert }\n";

/// Calls `calls` one after another: each one's value, or its error with the
/// trace.
fn run_on(src: &str, calls: &[&str], mode: ExecutionMode) -> Vec<String> {
    let mut executor = match compile_with_mode(source_from("t.fl", src), mode) {
        Ok(compiled) => compiled.executor,
        Err(failed) => {
            // An error while the module initializes is one of the results.
            let shown = format!("{:?}", failed.diagnostics.errors);
            assert!(shown.contains("untime"), "did not compile:\n{src}\n{shown}");
            return vec![shown];
        }
    };
    let shown = |name: &&str| match executor.call(name, &[]) {
        Ok(v) => v.display_string(),
        Err(e) => format!("{e:#}"),
    };
    calls.iter().map(shown).collect()
}

/// What the calls give, on the VM and with the JIT.
fn results(src: &str, calls: &[&str]) -> (String, Vec<String>) {
    let src = format!("{IMPORTS}{src}");
    let vm = run_on(&src, calls, ExecutionMode::Vm);
    let jit = run_on(&src, calls, ExecutionMode::Jit);
    assert_eq!(vm, jit, "the JIT differs on\n{src}");
    // Compiled code must be able to go back to the VM anywhere.
    let every = 1 + src.len() as u64 % 40;
    flux_jit::native::fail_every(every);
    flux_jit::native::hot_after(1 + src.len() as u32 % 3);
    let jit = run_on(&src, calls, ExecutionMode::Jit);
    flux_jit::native::fail_every(0);
    flux_jit::native::hot_after(0);
    assert_eq!(vm, jit, "every {every}th check fails in\n{src}");
    (format!("{src}\n{}", calls.join(" ")), vm)
}

fn run_calls(src: &str, calls: &[&str]) -> Vec<String> {
    let (program, results) = results(src, calls);
    WRITTEN.check(&program, &results.join("\n"));
    results
}

fn run(src: &str) -> String {
    run_calls(src, &["top"]).remove(0)
}

#[test]
fn an_error_through_the_library_has_the_whole_trace() {
    // `through` goes through the library and a closure to `deep`.
    let src = "fn deep(n: Int) -> Int {\n    let z = n - 3\n    10 / z\n}\n\
fn through(n: Int) -> Int {\n    let xs = map([n], |x| deep(x))\n    xs[0]\n}\n\
fn top() -> Int {\n    let mut i = 0\n    while i < 9 {\n        i += through(i) - through(i) + 1\n    }\n    i\n}\n";
    let error = run(src);
    assert!(error.contains("integer division by zero"), "{error}");
    for frame in ["deep (t.fl:5:5)", "through (t.fl:8:5)", "top (t.fl:14:9)"] {
        assert!(error.contains(frame), "no {frame} in\n{error}");
    }
}

#[test]
fn every_failing_operation_is_reported_where_it_is() {
    let cases = [
        ("9223372036854775807 + n", "integer overflow"),
        ("(0 - 9223372036854775807) - n - n", "integer overflow"),
        ("9223372036854775807 * (n + 1)", "integer overflow"),
        ("n / (n - 1)", "integer division by zero"),
        ("n % (n - 1)", "integer division by zero"),
        ("[1, 2][n + 1]", "index out of bounds"),
        ("[1, 2][0 - n]", "index out of bounds"),
        ("n << 64", "integer overflow"),
        ("(n * 300) as UInt8 as Int", "numeric cast out of range"),
        ("(1e300 * n as Float) as Int", "numeric cast out of range"),
        (
            "(if n == 1 { assert(n == 2)\n 1 } else { 2 })",
            "assertion failed",
        ),
        (
            "(if n == 1 { let mut xs = [n]\n xs[n] = 4\n 1 } else { 2 })",
            "index out of bounds",
        ),
        (
            "(if n == 1 { let mut xs = [n]\n xs[n] += 4\n 1 } else { 2 })",
            "index out of bounds",
        ),
        ("(0 - n) as UInt64 as Int", "numeric cast out of range"),
    ];
    for (expr, message) in cases {
        let src = format!(
            "fn f(n: Int) -> Int {{\n    let a = n\n    if a == 1 {{\n        let b = {expr}\n        return b\n    }}\n    a\n}}\nfn top() -> Int {{ f(1) }}\n"
        );
        let error = run(&src);
        assert!(error.contains(message), "{expr}: {error}");
        assert!(error.contains("at f (t.fl:"), "{expr}: {error}");
    }
}

#[test]
fn endless_recursion_is_an_error_not_a_crash() {
    let flat = run("fn f(n: Int) -> Int { f(n + 1) + 1 }\nfn top() -> Int { f(0) }\n");
    assert!(flat.contains("call depth limit exceeded"), "{flat}");
    // Each level goes through the library, which calls back.
    let mixed = run("fn f(n: Int) -> Int { g(n + 1) + 1 }\n\
fn g(n: Int) -> Int { reduce([n], 0, |a, x| a + f(x)) }\n\
fn top() -> Int { f(0) }\n");
    assert!(mixed.contains("call depth limit exceeded"), "{mixed}");
    // The last allowed depth works.
    assert_eq!(
        run(
            "fn f(n: Int) -> Int { if n == 0 { 0 } else { 1 + f(n - 1) } }\nfn top() -> Int { f(9998) }\n"),
        "9998"
    );
}

#[test]
fn arrays_are_values() {
    let src = "fn grow(xs: [Int]) -> [Int] {\n    let mut ys = xs\n    ys[0] = 9\n    ys = push(ys, 7)\n    ys\n}\n\
fn top() -> ([Int], [Int], [Int], [[Int]]) {\n    let a = [1, 2]\n    let mut b = a\n    b[1] = 5\n    let c = grow(b)\n    let mut grid = [a, a]\n    grid[0] = push(grid[1], 3)\n    let out = (a, b, c, grid)\n    out\n}\n";
    assert_eq!(run(src), "([1, 2], [1, 5], [9, 5, 7], [[1, 2, 3], [1, 2]])");
}

#[test]
fn a_loop_goes_over_what_it_was_given() {
    let src = "fn top() -> ([Int], [String], Int, String) {\n    let mut xs = [1, 2, 3]\n    for x in xs {\n        xs = push(xs, x * 10)\n    }\n\
    let mut names = [\"a\", \"b\"]\n    for name in names {\n        names[0] = name + names[0]\n        names = push(names, name)\n    }\n\
    let mut n = 0\n    let mut keys = \"\"\n    let mut m: Map[String, Int] = Map::new()\n    m[\"x\"] = 1\n    m[\"y\"] = 2\n    for (k, v) in m {\n        n += v\n        keys = keys + k\n    }\n    (xs, names, n, keys)\n}\n";
    assert_eq!(
        run(src),
        "([1, 2, 3, 10, 20, 30], [\"baa\", \"b\", \"a\", \"b\"], 3, \"xy\")"
    );
}

#[test]
fn a_loop_over_a_variable_does_not_see_its_changes() {
    let src = "struct P { n: Int }\nfn top() -> ([Int], [P], [P]) {\n    let mut ps = [P { n: 1 }, P { n: 2 }]\n    let old = ps\n    let mut seen: [Int] = []\n    for p in ps {\n        ps[1].n += 5\n        ps = push(ps, p)\n        seen = push(seen, p.n)\n    }\n    for p in ps {\n        ps = []\n        seen = push(seen, p.n)\n    }\n    let out = (seen, old, ps)\n    out\n}\n";
    assert_eq!(
        run(src),
        "([1, 2, 1, 12, 1, 2], [P { n: 1 }, P { n: 2 }], [])"
    );
}

#[test]
fn a_variable_read_before_a_change_in_one_expression_keeps_its_old_value() {
    let src = "fn top() -> (Int, Int, [Int]) {\n    let mut x = 5\n    let y = x + (if x > 0 {\n        x = 100\n        x\n    } else {\n        1\n    }) + x\n\
    let mut xs = [1, 2, 3]\n    let mut i = 0\n    xs[i] += (if i == 0 {\n        i = 2\n        xs[1] = 50\n        i\n    } else {\n        0\n    })\n    let out = (x, y, xs)\n    out\n}\n";
    assert_eq!(run(src), "(100, 205, [3, 50, 3])");
}

#[test]
fn leaving_nested_loops_and_expressions() {
    let src = "fn f(n: Int) -> String {\n    let mut out = \"\"\n    for a in [\"p\", \"q\", \"r\"] {\n        let mut i = 0\n        while true {\n            i += 1\n            if i == 2 { continue }\n            if i > 4 { break }\n            for b in [\"x\", \"y\"] {\n                if i == n && a == \"q\" {\n                    return out + \"!\" + b\n                }\n                out = out + a + b + (if i == 3 { continue } else { \".\" })\n            }\n        }\n    }\n    out\n}\n\
fn top() -> [String] { [f(1), f(3), f(4), f(9)] }\n";
    let shown = run(src);
    assert!(shown.contains('!'), "{shown}");
}

#[test]
fn maps_keep_their_rules() {
    let src = "fn top() -> (Map[String, Int], Int) {\n    let mut m: Map[String, Int] = Map::new()\n    m[\"a\"] = 1\n    m[\"a\" + \"\"] += 4\n    m[\"b\"] = 2\n    let copy = m\n    m = set(m, \"c\", 3)\n    m[\"b\"] -= 7\n    let out = (m, copy[\"b\"])\n    out\n}\n";
    run(src);
    let missing = run(
        "fn top() -> Int {\n    let mut m: Map[String, Int] = Map::new()\n    m[\"a\"] = 1\n    m[\"z\"] += 1\n    m[\"a\"]\n}\n");
    assert!(missing.contains("key not found"), "{missing}");
}

#[test]
fn not_a_number_fails_every_comparison_but_unequal() {
    let src = "fn t(a: Float, b: Float) -> [Bool] {\n    let mut out: [Bool] = []\n    if a < b { out = push(out, true) } else { out = push(out, false) }\n    if a >= b { out = push(out, true) } else { out = push(out, false) }\n    if !(a < b) { out = push(out, true) } else { out = push(out, false) }\n    if a == b { out = push(out, true) } else { out = push(out, false) }\n    if a != b { out = push(out, true) } else { out = push(out, false) }\n    push(out, a <= b)\n}\n\
fn top() -> [[Bool]] {\n    let nan = 0.0 / 0.0\n    [t(nan, 1.0), t(1.0, nan), t(nan, nan), t(1.0, 2.0), t(0.0, 0.0 - 0.0)]\n}\n";
    run(src);
}

#[test]
fn small_integers_and_float32_keep_their_width() {
    let src = "fn top() -> (UInt8, Int32, Float32, Bool) {\n    let a = 250 as UInt8\n    let b = a - (1 as UInt8)\n    let c = (7 as Int32) * (0 - 3) as Int32\n    let d = (0.1 as Float32) + (0.2 as Float32)\n    let out = (b, c, d, b > a || c < (0 as Int32))\n    out\n}\n";
    run(src);
    let over = run("fn top() -> UInt8 {\n    let a = 250 as UInt8\n    a + (10 as UInt8)\n}\n");
    assert!(over.contains("integer overflow"), "{over}");
}

/// A dropped instance stops reacting. A register that still held it after
/// its function returned would keep it alive.
#[test]
fn no_register_keeps_an_instance() {
    let src = "event Step\nlet mut log: [Int] = []\n\
live fn Probe(id: Int) {\n    on Step {\n        log = push(log, id)\n    }\n}\n\
fn same(p: Probe) -> Probe { p }\n\
fn first(a: Probe, b: Probe) -> Probe {\n    let mut kept = b\n    let all = [same(a), same(b), a]\n    for p in all {\n        for q in [same(p), b] {\n            kept = q\n            if len(all) == 3 { return same(kept) }\n        }\n    }\n    kept\n}\n\
let mut held = [Probe(7)]\n\
act fn step() { emit Step }\n\
act fn swap() { held = [first(Probe(1), Probe(2))] }\n\
act fn top() -> [Int] {\n    log = push(log, 0)\n    log\n}\n";
    let calls = ["step", "swap", "step", "swap", "step", "top"];
    assert_eq!(run_calls(src, &calls)[5], "[7, 1, 1, 0]");
}

#[test]
fn closures_outlive_the_function_that_made_them() {
    let src = "fn adder(k: Int) -> fn(Int) -> Int { |x| x + k }\n\
fn twice(f: fn(Int) -> Int) -> fn(Int) -> Int { |x| f(f(x)) }\n\
fn inc(n: Int) -> Int { n + 1 }\n\
fn apply(f: fn(Int) -> Int, n: Int) -> Int { f(n) }\n\
fn top() -> (Int, Int, Int, [Int], Int) {\n    let mut k = 5\n    let f = adder(k)\n    k = 100\n    let g = twice(f)\n    let fs = [f, g, inc, |x| x * k]\n    \
let mut all: [Int] = []\n    for h in fs { all = push(all, h(1)) }\n    \
let out = (f(1), g(1), apply(inc, 7), all, reduce(map([1, 2, 3], g), 0, |a, b| a * 10 + b))\n    out\n}\n";
    assert_eq!(run(src), "(6, 11, 8, [6, 11, 2, 100], 1233)");
    let failing = "fn div(k: Int) -> fn(Int) -> Int { |x| x / k }\n\
fn top() -> Int {\n    let f = div(0)\n    1 + f(3)\n}\n";
    let error = run(failing);
    assert!(error.contains("<closure>"), "{error}");
    let endless =
        "struct F { f: fn(Int) -> Int }\nfn go(f: fn(Int) -> Int, n: Int) -> Int { f(n) }\n\
fn down(n: Int) -> Int { go(|x| down(x + 1) + 1, n) }\nfn top() -> Int { down(0) }\n";
    assert!(run(endless).contains("call depth limit exceeded"));
}

#[test]
fn a_batch_reads_its_own_writes_and_settles_once() {
    let src = "event Add(n: Int)\nevent Twice(n: Int)\nlet mut xs = [1]\nlet mut log: [Int] = []\n\
let total = reduce(xs, 0, |a, b| a + b)\nlet big = if total > 5 { total } else { 0 }\n\
on Add(n) {\n    xs = push(xs, n)\n    xs[0] += total\n    log = push(log, total)\n}\n\
on Twice(n) {\n    emit Add(n)\n    emit Add(big)\n    log = push(log, 0 - total)\n}\n\
watch total(old) {\n    log = push(log, old * 1000 + total)\n}\n\
act fn both() -> Int {\n    emit Twice(2)\n    let before = total\n    xs[len(xs) - 1] = before\n    inner(3)\n    total\n}\n\
act fn inner(n: Int) { emit Add(n) }\n\
track fn top() -> ([Int], [Int], Int) {\n    let out = (xs, log, big)\n    out\n}\n";
    let results = run_calls(src, &["both", "top", "both", "top"]);
    assert!(results[1].contains("-"), "{results:?}");
}

#[test]
fn a_failed_write_leaves_the_source_as_it_was() {
    for (stmt, message) in [
        ("xs[9] = 1", "index out of bounds"),
        ("xs[9] += 1", "index out of bounds"),
        ("p.t[k] = 1", "index out of bounds"),
        ("m[\"z\"] += 1", "key not found"),
        ("p.n += 9223372036854775807", "integer overflow"),
        ("xs[0] = xs[k]", "index out of bounds"),
        ("xs[0] = d", "integer division by zero"),
    ] {
        let src = format!(
            "struct P {{ n: Int, t: [Int] }}\nlet mut xs = [1, 2]\nlet mut k = 5\nlet mut p = P {{ n: 3, t: [4] }}\n\
let mut m: Map[String, Int] = Map::new()\nlet d = 10 / (k - 7)\n\
act fn fine() {{ p.t[0] += xs[1]\n m[\"a\"] = p.t[0]\n m[\"a\"] *= 2\n p.n = m[\"a\"] }}\n\
act fn bad() -> Int {{\n    k = 7\n    {stmt}\n    1\n}}\n\
track fn top() -> ([Int], P, Map[String, Int]) {{\n    let out = (xs, p, m)\n    out\n}}\n"
        );
        let results = run_calls(&src, &["fine", "top", "bad", "top"]);
        assert!(results[1].contains("P { n: 12, t: [6] }"), "{results:?}");
        assert!(results[2].contains(message), "{stmt}: {results:?}");
        assert!(results[2].contains("at bad (t.fl:"), "{stmt}: {results:?}");
    }
}

#[test]
fn a_changed_parameter_does_not_end_an_instance() {
    // The caller's argument lives until the call returns, the capture as
    // long as its closure.
    let src = "event Step\nlet mut log: [Int] = []\n\
live fn Probe(id: Int) {\n    pub let mut n = id * 10\n    pub derived m = n + len(log)\n    pub event Set(k: Int)\n    on Set(k) { n = k }\n    on Step { log = push(log, id) }\n    pub act fn bump(by: Int) -> Int {\n        n += by\n        m\n    }\n}\n\
act fn change(mut p: Probe) -> Int {\n    p = Probe(2)\n    emit Step\n    p.bump(1)\n}\n\
act fn hold() -> Int {\n    let mut p = Probe(3)\n    let f = || p\n    p = Probe(4)\n    emit Step\n    emit p.Set(7)\n    p.n + f().m\n}\n\
act fn top() -> [Int] {\n    let mut q = Probe(1)\n    let c = change(mut q)\n    log = push(log, c)\n    log = push(log, hold())\n    emit Step\n    log\n}\n";
    run_calls(src, &["top", "top"]);
}

const SHAPES: &str = "struct Q { x: Int, tags: [String] }\nstruct P { n: Int, q: Q }\n\
enum E { A(Int), Pair { b: P, a: Int }, B }\n\
fn p(n: Int) -> P { P { q: Q { tags: [\"t\"], x: n * 2 }, n: n } }\n";

#[test]
fn matches_bind_and_guard() {
    let src = format!(
        "{SHAPES}fn f(e: E) -> Int {{\n    match e {{\n        A(v) if v > 3 => v,\n        A(_) => 0,\n        Pair {{ a, b }} => {{\n            let c = a\n            c + b.q.x\n        }},\n        B => 1\n    }}\n}}\n\
fn lit(n: Int) -> String {{\n    match n {{ 1 => \"one\", 2 => \"two\", k if k < 0 => \"neg\", _ => \"many\" }}\n}}\n\
fn res(r: Result[Int, String]) -> String {{\n    match r {{ Ok(v) => \"ok\", Err(e) => e }}\n}}\n\
fn top() -> ([Int], [String], Bool) {{\n    let e = Pair {{ a: 5, b: p(4) }}\n    let out = ([f(A(9)), f(A(2)), f(e), f(B), f(e)], [lit(1), lit(2), lit(0 - 4), lit(7), res(Ok(1)), res(Err(\"bad\"))], B == B)\n    out\n}}\n"
    );
    assert_eq!(
        run(&src),
        "([9, 0, 13, 1, 13], [\"one\", \"two\", \"neg\", \"many\", \"ok\", \"bad\"], true)"
    );
}

#[test]
fn a_pattern_takes_apart_the_struct_a_variant_carries() {
    // `Dot(Point)` carries a struct, `Box { … }` its own fields.
    let src = "struct Point { x: Int, y: Int }\nenum S { Dot(Point), Box { y: Int, x: Point }, No }\n\
fn f(s: S) -> Int {\n    match s {\n        Dot { x, y } => x * 10 + y,\n        Box { x, y } => x.x + x.y + y,\n        No => 0\n    }\n}\n\
fn top() -> ([Int], [S], Bool) {\n    let q = Point { y: 2, x: 1 }\n    let all = [Dot(q), Box { x: q, y: 7 }, No]\n    let out = ([f(all[0]), f(all[1]), f(all[2])], all, all[1] == Box { y: 7, x: q })\n    out\n}\n";
    assert_eq!(
        run(src),
        "([12, 10, 0], [S::Dot(Point { x: 1, y: 2 }), S::Box { x: Point { x: 1, y: 2 }, y: 7 }, S::No], true)"
    );
}

#[test]
fn a_field_is_found_wherever_its_struct_keeps_it() {
    // `m` is first, second, and third: a remembered place must be checked.
    let src = "struct A { m: Int, z: Int }\nstruct B { a: Int, m: Int }\nstruct C { a: Int, b: Int, m: Int }\n\
fn top() -> (Int, Int, Int, A, B, C) {\n    let mut a = A { m: 1, z: 9 }\n    let mut b = B { a: 9, m: 2 }\n    let mut c = C { a: 9, b: 9, m: 3 }\n    a.m += 10\n    b.m += 10\n    c.m += 10\n    let out = (a.m, b.m, c.m, a, b, c)\n    out\n}\n";
    assert_eq!(
        run(src),
        "(11, 12, 13, A { m: 11, z: 9 }, B { a: 9, m: 12 }, C { a: 9, b: 9, m: 13 })"
    );
}

#[test]
fn a_question_mark_leaves_the_function() {
    let src = "fn half(n: Int) -> Option[Int] { if n % 2 == 0 { Some(n / 2) } else { None } }\n\
fn quarter(n: Int) -> Option[Int] {\n    let h = half(n)?\n    Some(1 + half(h)?)\n}\n\
fn check(n: Int) -> Result[Int, String] { if n > 0 { Ok(n) } else { Err(\"low\") } }\n\
fn sum(xs: [Int]) -> Result[Int, String] {\n    let mut total = 0\n    for x in xs {\n        total = total * 10 + check(x)?\n    }\n    Ok(total)\n}\n\
fn top() -> ([Option[Int]], [Result[Int, String]]) {\n    let out = ([quarter(8), quarter(6), quarter(3)], [sum([1, 2, 3]), sum([1, 0, 3])])\n    out\n}\n";
    assert_eq!(run(src), "([Some(3), None, None], [Ok(123), Err(\"low\")])");
}

#[test]
fn parts_of_parts_are_assigned_in_one_value_only() {
    let src = format!(
        "{SHAPES}fn bump(mut ps: [P], k: Int) {{\n    ps[k].q.x += 1\n    ps[k].q.tags[0] += \"!\"\n}}\n\
fn top() -> ([P], [P], P, P, [[Int]], Map[String, P]) {{\n    let mut ps = [p(1), p(2)]\n    let old = ps\n    bump(mut ps, 1)\n    bump(mut ps, 1)\n    let mut one = ps[1]\n    let was = one\n    one.n = one.n * 7\n    one.q = Q {{ x: one.n, tags: [] }}\n    \
let mut grid = [[1, 2], [3, 4]]\n    let mut i = 0\n    grid[i][i + 1] += (if i == 0 {{\n        i = 1\n        grid[0][1] = 50\n        i\n    }} else {{\n        0\n    }})\n    grid[i][i] = i\n    \
let mut m: Map[String, P] = Map::new()\n    m[\"a\"] = one\n    m[\"a\" + \"\"].q.x -= 3\n    m[\"b\"] = m[\"a\"] with {{ n: 0 }}\n    let out = (ps, old, one, was, grid, m)\n    out\n}}\n"
    );
    let shown = run(&src);
    assert!(shown.contains("[[1, 3], [3, 1]]"), "{shown}");
    assert!(shown.contains("t!!"), "{shown}");
}

#[test]
fn a_bad_place_is_reported_and_changes_nothing() {
    for (place, message) in [
        ("ps[n].q.x = 1", "index out of bounds"),
        ("ps[n].q.x += 1", "index out of bounds"),
        ("ps[0].q.tags[n] = \"\"", "index out of bounds"),
        ("ps[0].q.x += 9223372036854775807", "integer overflow"),
        ("m[\"z\"].n = 1", "key not found"),
        ("m[\"z\"].n += 1", "key not found"),
        ("ps[0].n = ps[n].n", "index out of bounds"),
    ] {
        let src = format!(
            "{SHAPES}fn f(n: Int) -> Int {{\n    let mut ps = [p(1)]\n    let mut m: Map[String, P] = Map::new()\n    m[\"a\"] = ps[0]\n    {place}\n    len(ps) + len(m)\n}}\nfn top() -> Int {{ f(3) }}\n"
        );
        let error = run(&src);
        assert!(error.contains(message), "{place}: {error}");
        assert!(error.contains("at f (t.fl:"), "{place}: {error}");
    }
}

#[test]
fn with_takes_its_values_before_it_changes_anything() {
    let src = format!(
        "{SHAPES}fn top() -> (P, P, P) {{\n    let mut a = p(3)\n    let b = a with {{ n: a.q.x, q: a.q with {{ x: a.n }} }}\n    let c = a with {{ n: (if a.n == 3 {{\n        a = p(8)\n        a.n\n    }} else {{\n        0\n    }}) }}\n    let out = (a, b, c)\n    out\n}}\n"
    );
    run(&src);
}

#[test]
fn strings_grow_without_changing_their_copies() {
    let src = "fn top() -> (String, String, String, [String]) {\n    let mut s = \"a\"\n    let t = s\n    let mut parts = [s]\n    for c in [\"b\", \"c\"] {\n        s = s + c\n        s += s\n        parts = push(parts, s + t + c)\n    }\n    let u = t + s + t\n    let out = (s, t, u, parts)\n    out\n}\n";
    assert_eq!(
        run(src),
        "(\"ababcababc\", \"a\", \"aababcababca\", [\"a\", \"ababab\", \"ababcababcac\"])"
    );
}

struct Gen(u64);

impl Gen {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }

    fn pick(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn of<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.pick(items.len() as u64) as usize]
    }

    fn int(&mut self, depth: u32) -> String {
        if depth == 0 {
            return match self.pick(8) {
                0 => "9223372036854775807".into(),
                1 => "(0 - 2)".into(),
                2 | 3 => self.pick(9).to_string(),
                _ => self.of(&["a", "b", "x", "y", "i"]).into(),
            };
        }
        let d = depth - 1;
        match self.pick(18) {
            0..=3 => {
                let op = self.of(&["+", "-", "*", "/", "%", "&", "|", "^"]);
                format!("({} {op} {})", self.int(d), self.int(d))
            }
            4 => format!(
                "(if {} {{ {} }} else {{ {} }})",
                self.cond(d),
                self.int(d),
                self.int(d)
            ),
            // A write in the middle of an expression.
            5 => {
                let v = self.of(&["x", "y"]);
                format!(
                    "(if {} {{\n {v} = {}\n let z = {}\n z\n }} else {{ {} }})",
                    self.cond(d),
                    self.int(d),
                    self.int(d),
                    self.int(d)
                )
            }
            6 => format!("xs[{}]", self.index(d)),
            7 => format!("g({}, {})", self.int(d), self.int(d)),
            8 => format!("h({})", self.int(d)),
            9 => format!("(({} as Float) / 3.0) as Int", self.of(&["x", "a", "i"])),
            10 => format!("len(push(xs, {}))", self.int(d)),
            11 => self.of(&["p.n", "p.q.x", "p.q.t[1]"]).into(),
            12 => format!("ps[{}].{}", self.index(d), self.of(&["n", "q.x", "q.t[0]"])),
            13 => format!(
                "(match {} {{ A(v) if v > {} => v, A(_) => {}, C {{ m, r }} => m + r.x, B => {} }})",
                self.variant(d),
                self.int(0),
                self.int(d),
                self.int(d)
            ),
            14 => format!("(match k({}) {{ Some(v) => v, None => {} }})", self.int(d), self.int(d)),
            15 => format!("(p with {{ n: {} }}).n", self.int(d)),
            _ => self.int(0),
        }
    }

    fn variant(&mut self, d: u32) -> String {
        match self.pick(4) {
            0 => format!("A({})", self.int(d)),
            1 => format!("C {{ r: p.q, m: {} }}", self.int(d)),
            2 => "B".into(),
            _ => "e".into(),
        }
    }

    /// Mostly in range.
    fn index(&mut self, d: u32) -> String {
        match self.pick(6) {
            0 => self.int(d),
            1 | 2 => "(i % 3)".into(),
            _ => self.pick(3).to_string(),
        }
    }

    fn cond(&mut self, depth: u32) -> String {
        let op = self.of(&["<", "<=", ">", ">=", "==", "!="]);
        let test = format!("{} {op} {}", self.int(depth / 2), self.int(depth / 2));
        match self.pick(6) {
            0 => format!("!({test})"),
            1 => format!("({test} && {})", self.cond(depth / 2)),
            2 => format!("({test} || {})", self.cond(depth / 2)),
            3 => format!("(({test}) == flag)"),
            _ => test,
        }
    }

    fn stmts(&mut self, depth: u32, in_loop: bool) -> String {
        (0..1 + self.pick(3))
            .map(|_| self.stmt(depth, in_loop) + "\n")
            .collect()
    }

    fn stmt(&mut self, depth: u32, in_loop: bool) -> String {
        match self.pick(19) {
            0..=2 => format!("{} = {}", self.of(&["x", "y"]), self.int(2)),
            3 => format!("xs[{}] = {}", self.index(1), self.int(2)),
            4 => format!(
                "xs[{}] {} {}",
                self.index(1),
                self.of(&["+=", "-=", "*="]),
                self.int(1)
            ),
            // Bounded: loops over `xs` nest, and each could square its length.
            5 => format!("if len(xs) < 50 {{ xs = push(xs, {}) }}", self.int(1)),
            6 => "ys = xs".into(),
            7 => format!("flag = {}", self.cond(1)),
            8 if in_loop => format!(
                "if {} {{ {} }}",
                self.cond(1),
                self.of(&["break", "continue"])
            ),
            9 => format!(
                "if {} {{ return ({}, xs, ys, p, ps) }}",
                self.cond(1),
                self.int(1)
            ),
            10 | 11 if depth > 0 => {
                let v = format!("w{depth}");
                format!(
                    "for {v} in {} {{\n x = {v} - x\n {}}}",
                    self.of(&["xs", "range(0, 4)", "push(ys, x)"]),
                    self.stmts(depth - 1, true)
                )
            }
            12 => format!(
                "{} {} {}",
                self.of(&["p.n", "p.q.x", "p.q.t[0]"]),
                self.of(&["=", "+=", "-="]),
                self.int(1)
            ),
            13 | 14 => format!(
                "ps[{}].{} {} {}",
                self.index(1),
                self.of(&["n", "q.x", "q.t[1]"]),
                self.of(&["=", "+=", "*="]),
                self.int(1)
            ),
            15 => self
                .of(&[
                    "p = ps[1]",
                    "ps[0] = p",
                    "ps = [p, p, p]",
                    "p.q = ps[0].q",
                    "bump(mut ps, i)",
                ])
                .into(),
            16 => format!("e = {}", self.variant(1)),
            _ if depth > 0 => format!(
                "if {} {{\n {}}} else {{\n {}}}",
                self.cond(2),
                self.stmts(depth - 1, in_loop),
                self.stmts(depth - 1, in_loop)
            ),
            _ => format!("y = {}", self.int(1)),
        }
    }

    fn program(&mut self) -> String {
        let (a, b) = (self.pick(7), self.pick(30));
        format!(
            "struct Q {{ x: Int, t: [Int] }}\nstruct P {{ q: Q, n: Int }}\nenum E {{ A(Int), C {{ r: Q, m: Int }}, B }}\n\
fn half(n: Int) -> Option[Int] {{ if n % 2 == 0 {{ Some(n / 2) }} else {{ None }} }}\n\
fn k(n: Int) -> Option[Int] {{ Some(half(n)? + 1) }}\n\
fn bump(mut ps: [P], i: Int) {{\n ps[i % 3].n += i\n ps[0].q.t[1] = i\n}}\n\
fn g(a: Int, b: Int) -> Int {{ if a > b {{ a - b }} else {{ b }} }}\n\
fn h(n: Int) -> Int {{\n    match (if n % 2 == 0 {{ A(n) }} else {{ B }}) {{ A(v) => g(v, 1), C {{ r, m }} => r.x + m, B => 3 }}\n}}\n\
fn f(a: Int, b: Int) -> (Int, [Int], [Int], P, [P]) {{\n let mut x = a\n let mut y = b\n let mut flag = a > b\n let mut xs = [a, b, 3]\n let mut ys = xs\n let mut p = P {{ n: b, q: Q {{ x: a, t: [1, a] }} }}\n let mut ps = [p, p, p]\n let mut e = A(b)\n let mut i = 0\n\
 while i < 5 {{\n i += 1\n {}}}\n {}let out = (x + y, xs, ys, p, ps)\n out\n}}\n\
fn top() -> (Int, [Int], [Int], P, [P]) {{ f({a}, {b}) }}\n",
            self.stmts(2, true),
            self.stmts(2, false)
        )
    }
}

/// Components, closures, and handlers that write, emit, and call.
fn component_program(g: &mut Gen) -> String {
    fn int(g: &mut Gen, d: u32, own: bool) -> String {
        if d == 0 {
            return match (g.pick(9), own) {
                (0, true) => "n".into(),
                (1, true) => "m".into(),
                (2, true) => "x".into(),
                (3, _) => "a".into(),
                (4, _) => "total".into(),
                (5, _) => "len(cs)".into(),
                (6, _) => "k".into(),
                _ => g.pick(5).to_string(),
            };
        }
        let d = d - 1;
        match g.pick(9) {
            0 | 1 => {
                let op = g.of(&["+", "-", "*", "%"]);
                format!("({} {op} {})", int(g, d, own), int(g, d, own))
            }
            2 => format!(
                "(if {} > {} {{ {} }} else {{ {} }})",
                int(g, d, own),
                int(g, d, own),
                int(g, d, own),
                int(g, d, own)
            ),
            3 => format!(
                "reduce(map(cs, |c| c.m + {}), 0, |p, q| p + q)",
                int(g, d, own)
            ),
            4 => format!("made({})({})", int(g, d, own), int(g, d, own)),
            5 => "cs[0].get(k)".into(),
            6 => format!("cs[{}].n", g.pick(3)),
            _ => int(g, 0, own),
        }
    }
    fn stmt(g: &mut Gen, own: bool, emits: bool) -> String {
        match g.pick(12) {
            0 | 1 if own => format!("n = {}", int(g, 2, own)),
            2 if own => format!("n += {}", int(g, 1, own)),
            3 => format!("a = {}", int(g, 2, own)),
            4 => format!("xs[{}] = {}", g.pick(3), int(g, 1, own)),
            5 => format!("xs[k % 2] += {}", int(g, 1, own)),
            6 => format!("if len(cs) < 4 {{ cs = push(cs, C({})) }}", int(g, 1, own)),
            7 => format!("cs = [cs[0], C({})]", int(g, 0, own)),
            8 if emits => format!(
                "if true {{ let c = cs[{}]\n emit c.Set({}) }}",
                g.pick(2),
                int(g, 1, own)
            ),
            9 if emits => format!("emit Step({})", int(g, 1, own)),
            10 => format!("log = push(log, cs[0].bump({}))", int(g, 0, own)),
            _ => format!("log = push(log, {})", int(g, 1, own)),
        }
    }
    let mut out = String::from(
        "event Step(k: Int)\nevent Go(k: Int)\nlet mut a = 1\nlet mut xs = [1, 2]\nlet mut log: [Int] = []\n\
fn made(k: Int) -> fn(Int) -> Int { |x| x * 2 - k }\nfn swap(mut c: C) -> C {\n let old = c\n c = C(0)\n old\n}\n",
    );
    let (x, m) = (
        g.pick(4),
        g.of(&["n + a", "n * 2", "if n > a { n } else { x }", "n + len(xs)"]),
    );
    out += &format!(
        "let mut cs = [C({x}), C(2)]\nlet total = reduce(map(cs, |c| c.m), 0, |p, q| p + q)\n"
    );
    let (set, step) = (stmt(g, false, false), stmt(g, true, false));
    // A component's own names, without what would build components forever.
    let inside = |s: String| {
        if s.contains("C(") || s.contains("total") || s.contains("cs") {
            "n += k".into()
        } else {
            s
        }
    };
    let (set, step) = (inside(set), inside(step));
    out += &format!(
        "live fn C(x: Int) {{\n pub let mut n = x + 1\n pub derived m = {m}\n pub event Set(k: Int)\n on Set(k) {{\n  n = k\n  {set}\n }}\n on Step(k) {{\n  {step}\n  log = push(log, n)\n }}\n watch m(old) {{ log = push(log, old * 100 + m) }}\n pub track fn get(k: Int) -> Int {{ m - k }}\n pub act fn bump(k: Int) -> Int {{\n  n += k\n  emit Set(m)\n  m\n }}\n}}\n"
    );
    let body = |g: &mut Gen, emits| {
        let n = 1 + g.pick(4);
        (0..n)
            .map(|_| format!(" {}\n", stmt(g, false, emits)))
            .collect::<String>()
    };
    out += &format!(
        "on Go(k) {{\n{}}}\non Step(k) {{\n{}}}\n",
        body(g, true),
        body(g, false)
    );
    out += "watch total { log = push(log, total) }\n";
    let k = g.pick(4);
    out += &format!(
        "act fn go() -> Int {{\n let k = {k}\n{} emit Go(k)\n let mut one = cs[1]\n let was = swap(mut one)\n cs[1] = was\n total\n}}\n",
        body(g, true)
    );
    out + "track fn top() -> ([Int], [Int], Int, Int) {\n    let out = (log, xs, a, total)\n    out\n}\n"
}

#[test]
fn generated_components() {
    let seeds = seeds(COMPONENTS);
    let (mut fine, mut failed) = (0, 0);
    for seed in seeds.clone() {
        let src = component_program(&mut Gen(seed.wrapping_mul(0x9E37_79B9) + 5));
        let (program, results) = results(&src, &["go", "top", "go", "top"]);
        if seed < COMPONENTS {
            GENERATED.check_hash(&program, &results.join("\n"));
        }
        if results.last().is_some_and(|r| r.starts_with('(')) {
            fine += 1;
        } else {
            failed += 1;
        }
    }
    let n = seeds.end - seeds.start;
    assert!(
        fine * 5 > n && failed * 50 > n,
        "{fine} fine, {failed} failed"
    );
}

/// More instructions than a conditional jump can cross, and more elements
/// than there are registers.
#[test]
fn a_very_long_function_runs() {
    let many = "n, ".repeat(70_000);
    let src = format!(
        "{IMPORTS}fn f(n: Int) -> Int {{\n    let mut out = 0\n    for i in [1, 2, 3] {{\n        if i == n {{ continue }}\n        \
let xs = [i, {many}5]\n        if xs[0] == 3 {{ break }}\n        out += len(xs) + xs[0] + xs[70000] + xs[70001]\n    }}\n    out\n}}\n\
fn top() -> [Int] {{ [f(1), f(2), f(9)] }}\n"
    );
    assert_eq!(
        run_on(&src, &["top"], ExecutionMode::Vm),
        ["[70010, 70010, 140035]"]
    );
}

#[test]
fn what_does_not_fit_is_refused_before_it_runs() {
    let params = (0..300).map(|i| format!("p{i}: Int"));
    let params = params.collect::<Vec<_>>().join(", ");
    let args = vec!["1"; 300].join(", ");
    let src = format!("event E({params})\nact fn wide() {{ emit E({args}) }}\n");
    let failed = compile_with_mode(source_from("t.fl", &src), ExecutionMode::Vm);
    let errors = failed.err().map(|f| format!("{:?}", f.diagnostics.errors));
    let errors = errors.unwrap_or_default();
    assert!(errors.contains("`wide` is too large to run"), "{errors}");
}

/// A host may give more values than are named, but not fewer.
#[test]
fn a_host_gives_every_value_that_is_named() {
    let src = "event E(a: Int, b: Int)\nlet mut n = 0\non E { n += 1 }\non E(a, b) { n += b }\n\
fn add(a: Int, b: Int) -> Int { a + b }\n";
    let start = || match compile_with_mode(source_from("t.fl", src), ExecutionMode::Vm) {
        Ok(compiled) => compiled.executor,
        Err(failed) => panic!("{:?}", failed.diagnostics.errors),
    };
    let int = RuntimeValue::int_i64;
    let mut executor = start();
    assert_eq!(executor.call("add", &[int(1), int(2), int(9)]), Ok(int(3)));
    executor.emit_values("E", vec![int(4), int(5), int(6)]);
    assert_eq!(executor.get_value("n"), Some(int(6)));
    let error = executor.call("add", &[int(1)]).unwrap_err().to_string();
    assert!(error.contains("unbound name"), "{error}");

    let mut executor = start();
    executor.emit_values("E", vec![int(4)]);
    let error = executor.runtime_error().expect("fails").to_string();
    assert!(
        error.contains("unbound name") && error.contains("on E"),
        "{error}"
    );
}

/// Results are recorded for this many seeds; beyond them, a longer run only
/// compares the VM with the JIT.
const PROGRAMS: u64 = 300;
const COMPONENTS: u64 = 200;

/// `FLUX_DIFF_SEEDS` seeds; a long run can be split: `FLUX_DIFF_FIRST` is
/// its first one.
fn seeds(default: u64) -> std::ops::Range<u64> {
    let var = |name: &str| std::env::var(name).ok().and_then(|n| n.parse().ok());
    let first = var("FLUX_DIFF_FIRST").unwrap_or(0);
    first..first + var("FLUX_DIFF_SEEDS").unwrap_or(default)
}

#[test]
fn generated_programs() {
    let all = seeds(PROGRAMS);
    let seeds = all.end - all.start;
    let (mut values, mut errors) = (0, 0);
    for seed in all {
        let src = Gen(seed.wrapping_mul(0x9E37_79B9) + 1).program();
        let (program, results) = results(&src, &["top"]);
        if seed < PROGRAMS {
            GENERATED.check_hash(&program, &results[0]);
        }
        if results[0].starts_with("runtime error") {
            errors += 1;
        } else {
            values += 1;
        }
    }
    assert!(
        values * 5 > seeds && errors * 10 > seeds,
        "values {values}, errors {errors}"
    );
}
