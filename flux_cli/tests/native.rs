//! Functions compiled from bytecode against the VM: values, errors with their
//! traces, and going back to the VM from any check.

use flux_cli::pipeline::{compile_with_mode, source_from};
use flux_runtime::{ExecutionMode, Executor};

fn executor(src: &str, mode: ExecutionMode) -> Executor {
    match compile_with_mode(source_from("t.fl", src), mode) {
        Ok(compiled) => compiled.executor,
        Err(failed) => panic!("did not compile:\n{src}\n{:?}", failed.diagnostics.errors),
    }
}

/// An executor in which every `n`th check fails and code is hot after `hot`
/// calls or turns of loops.
fn compiling(src: &str, n: u64, hot: u32) -> Executor {
    flux_jit::native::fail_every(n);
    flux_jit::native::hot_after(hot);
    let executor = executor(src, ExecutionMode::Jit);
    flux_jit::native::fail_every(0);
    flux_jit::native::hot_after(0);
    executor
}

fn top(executor: &mut Executor) -> String {
    match executor.call("top", &[]) {
        Ok(v) => v.display_string(),
        Err(e) => format!("{e:#}"),
    }
}

/// What `top` gives on the VM, after checking that compiled code gives the
/// same, also when every `n`th check in it fails.
fn same(src: &str, every: &[u64]) -> (String, Vec<String>) {
    let vm = top(&mut executor(src, ExecutionMode::Vm));
    let mut names = Vec::new();
    // Compiled at the first call, or later and then from inside a loop.
    let tries = every.iter().zip([1, 2, 1, 3, 5, 1, 2, 8].iter().cycle());
    for (n, hot) in tries {
        let mut jit = compiling(src, *n, *hot);
        // Twice: nothing may be left over from the first time.
        for _ in 0..2 {
            // An error ends an executor's work, so it has no second result.
            let result = top(&mut jit);
            assert_eq!(
                result, vm,
                "every {n}th check fails, hot after {hot}, in\n{src}"
            );
        }
        names.extend(jit.jit_stats().into_iter().flat_map(|s| s.compiled));
    }
    (vm, names)
}

const EVERY: [u64; 8] = [0, 1, 2, 3, 5, 8, 21, 144];

/// Runs `src`, in which every function `compiled` names must be.
fn run(src: &str, compiled: &[&str]) -> String {
    let (result, names) = same(src, &EVERY);
    for name in compiled {
        assert!(
            names.iter().any(|n| n == name),
            "`{name}` is not among the compiled {names:?}"
        );
    }
    result
}

#[test]
fn numbers_loops_and_calls() {
    let src = "import math { sqrt }\n\
fn mean(xs: [Float]) -> Float {\n    let mut s = 0.0\n    for x in xs { s += x }\n    s / xs.len() as Float\n}\n\
fn odd(n: Int) -> Bool { n % 2 != 0 }\n\
fn collatz(start: Int) -> Int {\n    let mut n = start\n    let mut steps = 0\n    while n != 1 {\n        if odd(n) { n = 3 * n + 1 } else { n = n / 2 }\n        steps += 1\n    }\n    steps\n}\n\
fn bits(n: Int) -> Int {\n    let mut h = 17\n    let mut i = 0\n    while i < n {\n        h = ((h << 5) ^ (h >> 3)) & 16777215 | i\n        h = !h & 65535\n        i += 1\n    }\n    h\n}\n\
fn roots(n: Int) -> [Float] {\n    let mut out: [Float] = []\n    let mut i = 0\n    while i < n {\n        out.push(sqrt(i as Float) % 1.5 - -(i as Float))\n        i += 1\n    }\n    out\n}\n\
fn top() -> (Float, Int, Int, [Float]) {\n    let out = (mean([1.5, 2.5, 5.0]), collatz(27), bits(40), roots(4))\n    out\n}\n";
    let result = run(src, &["mean", "odd", "collatz", "bits", "roots"]);
    assert!(result.starts_with("(3.0, 111, "), "{result}");
}

#[test]
fn every_failure_is_reported_as_the_vm_does() {
    let cases = [
        ("9223372036854775807 + n", "integer overflow"),
        ("0 - 9223372036854775807 - n - n", "integer overflow"),
        ("9223372036854775807 * (n + 1)", "integer overflow"),
        ("-(0 - 9223372036854775807 - n)", "integer overflow"),
        ("n / (n - 1)", "integer division by zero"),
        ("n % (n - 1)", "integer division by zero"),
        (
            "(0 - 9223372036854775807 - n) / (0 - n)",
            "integer overflow",
        ),
        ("(0 - 9223372036854775807 - n) % (0 - n)", "0"),
        ("n << (n + 63)", "integer overflow"),
        ("n >> (0 - n)", "integer overflow"),
        ("xs[n + 1]", "index out of bounds"),
        ("xs[0 - n]", "index out of bounds"),
        ("(1e300 * n as Float) as Int", "numeric cast out of range"),
        (
            "(0.0 / (n - 1) as Float) as Int",
            "numeric cast out of range",
        ),
        (
            "(0.0 - 9223372036854775808.0) as Int",
            "-9223372036854775808",
        ),
        ("(0.0 - 7.9) as Int", "-7"),
    ];
    for (expr, expected) in cases {
        // In a loop, and in a function that compiled code calls.
        let src = format!(
            "fn f(n: Int, xs: [Int]) -> Int {{\n    let mut v = 0\n    let mut i = 0\n    while i < 1 {{\n        v = {expr}\n        i += 1\n    }}\n    v\n}}\n\
fn through(n: Int, xs: [Int]) -> Int {{\n    let a = f(n, xs)\n    a\n}}\n\
fn top() -> Int {{ through(1, [4, 5]) }}\n"
        );
        let result = run(&src, &["f", "through"]);
        assert!(result.contains(expected), "{expr}: {result}");
        if !expected.ends_with(char::is_numeric) {
            let frames = [
                "at f (t.fl:5:9)",
                "at through (t.fl:11:5)",
                "at top (t.fl:14:19)",
            ];
            for frame in frames {
                assert!(result.contains(frame), "{expr}: no {frame} in\n{result}");
            }
        }
    }
}

#[test]
fn recursion_is_as_deep_as_on_the_vm() {
    let down = "fn down(n: Int) -> Int { if n == 0 { 0 } else { 1 + down(n - 1) } }\n";
    let calls = |n: u32| format!("{down}fn top() -> Int {{ down({n}) }}\n");
    // More than one stack of registers, and of the processor.
    assert_eq!(run(&calls(9998), &["down"]), "9998");
    let error = run(&calls(9999), &["down"]);
    assert!(error.contains("call depth limit exceeded"), "{error}");
    // Compiled code and the library in turn, on both sides of the limit.
    for n in [3000, 4000, 6000] {
        run(
            &format!(
                "import collections {{ reduce }}\n\
fn f(n: Int) -> Int {{ if n <= 0 {{ 0 }} else {{ g(n - 1) + 1 }} }}\n\
fn g(n: Int) -> Int {{ reduce([n], 0, |a, x| a + f(x)) }}\n\
fn top() -> Int {{ f({n}) }}\n"
            ),
            &[],
        );
    }
}

#[test]
fn arrays_passed_through_compiled_code_stay_values() {
    let src = "fn grow(zs: [Int], n: Int) -> [Int] {\n    let mut xs = zs\n    let mut i = 0\n    while i < n {\n        xs.push(i * xs.len())\n        i += 1\n    }\n    xs\n}\n\
fn rows(n: Int) -> [[Int]] {\n    let mut row: [Int] = []\n    let mut all = [row]\n    let mut i = 0\n    while i < n {\n        row = grow(row, i)\n        let copy = row\n        row.push(copy.len())\n        i += 1\n    }\n    all = [row, grow(row, 1), row]\n    all\n}\n\
fn sum(rows: [[Int]]) -> Int {\n    let mut s = 0\n    let mut i = 0\n    while i < rows.len() {\n        let row = rows[i]\n        for x in row2(row) { s += x }\n        i += 1\n    }\n    s\n}\n\
fn row2(row: [Int]) -> [Int] { row }\n\
fn top() -> ([[Int]], Int) {\n    let all = rows(4)\n    let out = (all, sum(all))\n    out\n}\n";
    run(src, &["grow", "row2", "sum"]);
}

#[test]
fn a_loop_in_a_loop_over_an_array_or_a_map() {
    let src = "fn pairs(xs: [Int], ys: [Float]) -> Float {\n    let mut s = 0.0\n    for x in xs {\n        for y in ys {\n            if x == 3 { continue }\n            s += x as Float * y\n        }\n        for y in ys { s -= y }\n    }\n    s\n}\n\
fn entries(m: Map[Int, Int], n: Int) -> Int {\n    let mut s = 0\n    let mut i = 0\n    while i < n {\n        for (k, v) in m { s += k * v }\n        i += 1\n    }\n    s\n}\n\
fn top() -> (Float, Int) {\n    let mut m: Map[Int, Int] = Map::new()\n    m[2] = 5\n    m[3] = 7\n    let out = (pairs([1, 2, 3, 4], [0.5, 1.5]), entries(m, 3))\n    out\n}\n";
    assert_eq!(run(src, &["pairs"]), "(6.0, 93)");
}

#[test]
fn a_change_in_place_is_not_seen_through_copies() {
    let src = "struct P { x: Int, y: Float }\nstruct Q { a: [Int], p: P, x: Float, z: Int }\n\
fn work(qs: [Q], n: Int) -> [[Q]] {\n    let mut now = qs\n    let mut all = [qs]\n    let mut i = 0\n    while i < n {\n\
        let before = now[i % 2]\n        now[i % 2].a[i % 3] = i * 10\n        now[i % 2].p.x += i\n        now[i % 2].p.y = before.x\n        now[i % 2].x -= 0.5\n\
        let mut one = before\n        one.p.x = 0 - i\n        one.a.push(i)\n        one.a[0] = one.a.len()\n\
        if i % 3 == 1 { all.push(now) }\n        if i % 3 == 2 { all[0][1] = one }\n        i += 1\n    }\n    all\n}\n\
fn top() -> [[Q]] {\n    let q = Q { a: [1, 2, 3], p: P { x: 1, y: 2.0 }, x: 8.0, z: 9 }\n    work([q, q], 7)\n}\n";
    let result = run(src, &["work"]);
    assert!(result.contains("P { x: -5, y: 7.5 }"), "{result}");
}

#[test]
fn rows_move_between_arrays() {
    let src = "fn turn(rows: [[Int]], n: Int) -> [[Int]] {\n    let mut out = rows\n    let mut i = 0\n    while i < n {\n\
        let a = i % rows.len()\n        let kept = out[a]\n        out[a] = out[(i + 1) % rows.len()]\n        out[(i + 1) % rows.len()] = kept\n\
        out[a][i % 2] = out[a][1] + kept[0]\n        i += 1\n    }\n    out\n}\n\
fn top() -> ([[Int]], [[Int]]) {\n    let rows = [[1, 2], [3, 4], [5, 6]]\n    let out = (turn(rows, 8), rows)\n    out\n}\n";
    let result = run(src, &["turn"]);
    assert!(result.ends_with("[[1, 2], [3, 4], [5, 6]])"), "{result}");
}

#[test]
fn a_field_name_means_another_place_in_another_struct() {
    let src = "struct A { m: Float, x: Int }\nstruct B { a: Int, b: Int, x: Float, y: Int }\nstruct C { x: String }\n\
fn work(n: Int) -> (Int, Float, C) {\n    let mut a = A { x: 1, m: 0.5 }\n    let mut b = B { a: 1, b: 2, x: 0.25, y: 3 }\n    let c = C { x: \"c\" }\n    let mut last = c\n    let mut i = 0\n    while i < n {\n\
        a.x += b.y\n        b.x += a.m\n        b.y = a.x % 7\n        last = c\n        let t = (a.x, b.x)\n        a.m = t.1 / 2.0 + t.0 as Float\n        i += 1\n    }\n    let out = (a.x, b.x, last)\n    out\n}\n\
fn top() -> (Int, Float, C) { work(9) }\n";
    run(src, &["work"]);
}

#[test]
fn a_map_assigned_where_an_array_was_guessed() {
    let src = "struct P { x: Int, y: Int, z: Int }\n\
fn fill(m: Map[Int, Int], n: Int) -> Map[Int, Int] {\n    let mut out = m\n    let mut i = 0\n    while i < n {\n        out[i] = i * i\n        i += 1\n    }\n    out\n}\n\
fn deep(m: Map[Int, P], n: Int) -> Map[Int, P] {\n    let mut out = m\n    let mut i = 0\n    while i < n {\n        out[i].y += out[i].x\n        i += 1\n    }\n    out\n}\n\
fn top() -> (Map[Int, Int], Map[Int, P]) {\n    let mut m: Map[Int, Int] = Map::new()\n    let mut p: Map[Int, P] = Map::new()\n    p[0] = P { x: 1, y: 2, z: 3 }\n    p[1] = P { x: 4, y: 5, z: 6 }\n    let out = (fill(m, 3), deep(p, 2))\n    out\n}\n";
    run(src, &["fill", "deep"]);
}

#[test]
fn a_failed_assignment_is_reported_as_the_vm_does() {
    for change in [
        "xs[n] = 1",
        "xs[0 - 1] = 1",
        "qs[n].x = 1",
        "qs[0].a[n] = 1",
        "qs[n].a[0] = 1",
        "qs[0].a[0] += xs[n]",
        "qs[0].a[0] += 9223372036854775807",
    ] {
        let src = format!(
            "struct Q {{ a: [Int], x: Int }}\n\
fn work(n: Int) -> Int {{\n    let mut xs = [1, 2]\n    let mut qs = [Q {{ a: xs, x: 1 }}]\n    let mut i = 0\n    while i < 3 {{\n        xs[0] = i\n        {change}\n        i += 1\n    }}\n    xs[0] + qs[0].x\n}}\n\
fn top() -> Int {{ work(2) }}\n"
        );
        let result = run(&src, &["work"]);
        assert!(result.contains("at work (t.fl:8:9)"), "{change}: {result}");
    }
}

#[test]
fn a_register_lets_go_of_what_it_held() {
    // `gone` counts instances that ended; when each does is visible.
    let src = "event Ping\nlet mut heard = 0\n\
live fn Probe(k: Int) {\n    let mut n = k\n    on Ping { heard += n }\n}\n\
fn same(p: Probe) -> Probe { p }\n\
fn count(p: Probe, n: Int) -> Int {\n    let mut kept = p\n    let mut i = 0\n    while i < n {\n        kept = same(kept)\n        let other = kept\n        kept = same(other)\n        i += 1\n    }\n    i\n}\n\
fn now() -> Int { snap(heard) }\n\
fn held(k: Int) -> Int {\n    let p = Probe(k)\n    let n = count(p, 5)\n    emit Ping\n    n\n}\n\
fn top() -> [Int] {\n    let a = held(1)\n    let b = now()\n    emit Ping\n    let c = now()\n    let d = count(Probe(10), 3)\n    emit Ping\n    let out = [a, b, c, d, now()]\n    out\n}\n";
    // `top` changes `heard`, so each run needs its own program.
    let vm = top(&mut executor(src, ExecutionMode::Vm));
    assert_eq!(vm, "[5, 1, 1, 3, 1]");
    for (n, hot) in EVERY.into_iter().zip([1, 1, 1, 1, 2, 2, 1, 2]) {
        let mut jit = compiling(src, n, hot);
        assert_eq!(top(&mut jit), vm, "every {n}th check fails");
        assert!(jit.jit_stats().unwrap().compiled.contains(&"count".into()));
    }
}

#[test]
fn a_function_guessed_wrong_ends_on_the_vm() {
    // From the code alone, `m[i]` looks like an array's element, and a field
    // of that is not left to the VM one instruction at a time.
    let src = "struct P { x: Int }\nfn pick(m: Map[Int, P], i: Int) -> Int {\n    let mut s = 0\n    let mut k = 0\n    while k < 2 {\n        s += m[i].x\n        k += 1\n    }\n    s\n}\n\
fn all(m: Map[Int, P], n: Int) -> Int {\n    let mut s = 0\n    let mut i = 0\n    while i < n {\n        s += pick(m, i % 3)\n        i += 1\n    }\n    s\n}\n\
fn top() -> Int {\n    let mut m: Map[Int, P] = Map::new()\n    m[0] = P { x: 1 }\n    m[1] = P { x: 20 }\n    m[2] = P { x: 300 }\n    all(m, 30000)\n}\n";
    assert_eq!(run(src, &["pick", "all"]), "6420000");
    let mut jit = executor(src, ExecutionMode::Jit);
    top(&mut jit);
    let returns = jit.jit_stats().unwrap().returns;
    // Each of the two gives up after 1000.
    assert!((1000..2100).contains(&returns), "{returns} returns");
}

/// Like [`run`], for a program whose `top` changes its state.
fn run_once(src: &str) -> String {
    let vm = top(&mut executor(src, ExecutionMode::Vm));
    for (n, hot) in EVERY.into_iter().zip([1, 1, 2, 1, 3, 1, 1, 5]) {
        let result = top(&mut compiling(src, n, hot));
        assert_eq!(result, vm, "every {n}th check fails, hot after {hot}");
    }
    vm
}

#[test]
fn enums_are_built_and_taken_apart() {
    let src = r#"
struct Q { x: Int, y: Int }
enum Tree { Leaf, Node { l: Tree, r: Tree } }
enum E { One(Q), Two { y: Int, x: Int }, Many { a: Int, x: [Int], z: Float }, Name(String), No }
fn make(n: Int) -> Tree { if n == 0 { Leaf } else { Node { l: make(n - 1), r: make(n - 1) } } }
fn count(t: Tree) -> Int { match t { Leaf => 1, Node { l, r } => count(l) + count(r) + 1 } }
fn left(t: Tree) -> Int {
    let mut at = t
    let mut n = 0
    let mut go = true
    while go {
        match at {
            Leaf => { go = false }
            Node { l, r } => { at = l
                n += 1 }
        }
    }
    n
}
fn pick(i: Int) -> E {
    if i % 5 == 0 { One(Q { x: i, y: 2 }) }
    else if i % 5 == 1 { Two { y: 1, x: i } }
    else if i % 5 == 2 { Many { a: 1, x: [i, 4], z: 0.5 } }
    else if i % 5 == 3 { Name("n{i}") }
    else { No }
}
fn value(e: E) -> Int {
    match e { One { x, y } => x + y, Two { x, y } => x * 10 + y, Many { a, x, z } => x[0] + a, Name(s) => s.len(), No => 0 }
}
fn half(n: Int) -> Option[Int] { if n % 2 == 0 { Some(n / 2) } else { None } }
fn quarter(n: Int) -> Option[Int] { Some(half(half(n)?)? + 1) }
fn check(n: Int) -> Result[Int, String] { if n < 9 { Ok(n) } else { Err("large {n}") } }
fn sum(n: Int) -> Result[Int, String] {
    let mut s = 0
    let mut i = 0
    while i < n {
        s += check(i)?
        match quarter(i) { Some(v) => { s += v * 100 }, None => { s += 1000 } }
        i += 1
    }
    Ok(s)
}
fn values(n: Int) -> [Int] {
    let mut out: [Int] = []
    let mut kept = No
    let mut i = 0
    while i < n {
        let e = pick(i)
        out.push(value(e) + value(kept))
        kept = e
        i += 1
    }
    out
}
fn top() -> (Int, Int, [Int], Result[Int, String], Result[Int, String]) {
    let t = make(6)
    let out = (count(t), left(t), values(11), sum(9), sum(12))
    out
}
"#;
    let result = run(
        src,
        &["make", "count", "left", "value", "values", "quarter", "sum"],
    );
    assert_eq!(
        result,
        "(127, 6, [2, 13, 14, 5, 2, 7, 68, 69, 10, 2, 12], Ok(6636), Err(\"large 9\"))"
    );
}

#[test]
fn strings_maps_closures_and_the_library() {
    let src = r#"
fn words(n: Int) -> [String] {
    let mut out: [String] = []
    let mut i = 0
    while i < n {
        let mut w = "w"
        w += "{i % 3}"
        out.push(w + "!")
        i += 1
    }
    out
}
fn tally(all: [String]) -> Map[String, Int] {
    let mut m: Map[String, Int] = Map::new()
    for w in all { m[w] = m.get_or(w, 0) + 1 }
    m
}
fn longest(all: [String]) -> String {
    let mut best = ""
    for w in all { if w.len() > best.len() || w > best { best = w } }
    best
}
fn apply(fs: [fn(Int) -> Int], n: Int) -> Int {
    let mut s = 0
    let mut i = 0
    while i < n {
        let by = i
        let add = |x| x + by
        s += fs[i % 2](i) + add(1) + [i, 2].map(|x| x * by).len()
        i += 1
    }
    s
}
fn total(m: Map[String, Int]) -> Int {
    let mut s = 0
    for (k, v) in m { s = s * 10 + v + k.len() }
    s + m.len()
}
fn top() -> ([String], Map[String, Int], String, Int, Int) {
    let all = words(7)
    let m = tally(all)
    let out = (all, m, longest(all), apply([|x| x * 2, |x| x - 1], 6), total(m))
    out
}
"#;
    let result = run(src, &["words", "tally", "longest", "apply", "total"]);
    assert!(result.contains("\"w2!\", "), "{result}");
}

#[test]
fn a_failure_of_what_the_vm_does_for_compiled_code() {
    for (change, error) in [
        ("s += m[\"no\"]", "key"),
        ("s += inner(i - 2)", "division by zero"),
        ("s += [i - 2].map(|x| 6 / x)[0]", "division by zero"),
        ("s += f(i - 2)", "division by zero"),
        ("s += (i * 200) as UInt8 as Int", "out of range"),
    ] {
        let src = format!(
            "fn inner(n: Int) -> Int {{ 6 / n }}\n\
fn work(m: Map[String, Int], f: fn(Int) -> Int) -> Int {{\n    let mut s = 0\n    let mut i = 0\n    while i < 5 {{\n        let t = \"{{i}}\"\n        {change}\n        i += 1\n    }}\n    s\n}}\n\
fn top() -> Int {{\n    let mut m: Map[String, Int] = Map::new()\n    m[\"a\"] = 1\n    work(m, |x| 6 / x)\n}}\n"
        );
        let result = run(&src, &["work"]);
        assert!(result.contains(error), "{change}: {result}");
        assert_eq!(result.matches("at work").count(), 1, "{result}");
    }
}

#[test]
fn reactive_code_with_loops() {
    let src = r#"import collections { push }
event Add(n: Int)
event Go(n: Int)
event Ping
let mut log: [Int] = []
let mut sum = 0
let mut heard = 0
derived double = sum * 2
derived triangle = up_to(sum)
fn up_to(n: Int) -> Int {
    let mut s = 0
    let mut i = 0
    while i <= n { s += i
        i += 1 }
    s
}
live fn Probe(id: Int) {
    pub let mut n = id
    pub derived m = n * 2 + sum
    pub act fn bump(by: Int) -> Int {
        let mut i = 0
        while i < by { n += m
            i += 1 }
        n
    }
    on Ping { for x in [1, 2] { heard += n * x } }
}
on Add(n) {
    let mut i = 0
    while i < n { sum += 1
        i += 1 }
}
on Go(n) {
    let p = Probe(1)
    let mut i = 0
    while i < n {
        emit Add(i)
        log = push(log, double + triangle)
        log[0] += p.bump(2)
        emit Ping
        i += 1
    }
}
watch double(old) {
    let mut i = 0
    while i < 3 { log = push(log, old + i)
        i += 1 }
}
act fn top() -> [Int] {
    log = [0]
    emit Go(5)
    let q = Probe(2)
    emit Ping
    log = push(log, heard)
    log
}
"#;
    let result = run_once(src);
    assert!(result.starts_with('['), "{result}");
}

#[test]
fn an_error_in_a_handler_a_compiled_loop_starts() {
    let src = r#"
event Add(n: Int)
let mut sum = 0
on Add(n) {
    let mut i = 0
    while i < 3 { sum += 6 / (n - i)
        i += 1 }
}
act fn send(n: Int) {
    let mut i = n
    while i > 0 { emit Add(i)
        i -= 1 }
}
act fn top() -> Int {
    send(4)
    sum
}
"#;
    let result = run_once(src);
    assert!(result.contains("division by zero"), "{result}");
    assert_eq!(result.matches("at on Add").count(), 1, "{result}");
}

#[test]
fn only_hot_code_is_compiled() {
    let src = "fn cold(n: Int) -> Int {\n    let mut s = 0\n    for x in [n, 2] { s += x }\n    s\n}\n\
fn often(n: Int) -> Int {\n    let mut s = n\n    while s > 3 { s -= 3 }\n    s\n}\n\
fn once(n: Int) -> Int {\n    let mut s = 0\n    let mut i = 0\n    while i < n {\n        s += i % 7\n        i += 1\n    }\n    s\n}\n\
fn twice(n: Int) -> Int {\n    let mut s = 0\n    let mut i = 0\n    while i < n {\n        s += often(i % 5)\n        i += 1\n    }\n    s\n}\n\
fn top() -> (Int, Int, Int) {\n    let out = (cold(1), once(5000), twice(5000))\n    out\n}\n";
    let mut jit = executor(src, ExecutionMode::Jit);
    assert_eq!(top(&mut jit), top(&mut executor(src, ExecutionMode::Vm)));
    let stats = jit.jit_stats().unwrap();
    assert_eq!(stats.compiled, ["often", "once", "twice"]);
    assert_eq!(stats.returns, 0);
}

#[test]
fn a_loop_left_for_the_vm_is_entered_again() {
    // Each overflow check that fails is one `return`; the loops go on.
    let src = "fn work(n: Int) -> Int {\n    let mut s = 0\n    let mut i = 0\n    while i < n {\n        let mut j = 0\n        while j < 10 {\n            s = (s * 31 + j) % 1000003\n            j += 1\n        }\n        i += 1\n    }\n    s\n}\n\
fn top() -> Int { work(400) }\n";
    let vm = top(&mut executor(src, ExecutionMode::Vm));
    let mut jit = compiling(src, 500, 20);
    assert_eq!(top(&mut jit), vm);
    let returns = jit.jit_stats().unwrap().returns;
    assert!(returns > 10, "only {returns} returns");
}

#[test]
fn an_error_after_entering_a_loop_is_traced_once() {
    let src = "fn work(xs: [Int], n: Int) -> Int {\n    let mut s = 0\n    let mut i = 0\n    while i < n {\n        s += xs[i]\n        i += 1\n    }\n    s\n}\n\
fn through(xs: [Int]) -> Int {\n    let a = work(xs, 9000)\n    a\n}\n\
fn top() -> Int {\n    let mut xs: [Int] = []\n    let mut i = 0\n    while i < 8000 {\n        xs.push(i)\n        i += 1\n    }\n    through(xs)\n}\n";
    let result = run(src, &["work", "top"]);
    assert_eq!(result.matches("at work").count(), 1, "{result}");
    assert_eq!(result.matches("  at ").count(), 3, "{result}");
}

#[test]
fn a_float_is_not_taken_for_an_int_of_another_width() {
    let src = "fn small(a: Int32, b: Int32) -> Int32 {\n    let mut s = a\n    while s < b { s = s + a }\n    s\n}\n\
fn half(a: Float32) -> Float32 { a / (2.0 as Float32) }\n\
fn top() -> (Int32, Float32, Int32) {\n    let out = (small(3 as Int32, 20 as Int32), half(5.0 as Float32), small(7 as Int32, 7 as Int32))\n    out\n}\n";
    run(src, &[]);
}

/// Programs of numbers, loops, arrays that are read and pushed to, and calls.
struct Gen {
    state: u64,
    loops: u32,
}

impl Gen {
    fn next(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn pick(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn of(&mut self, items: &[&str]) -> String {
        items[self.pick(items.len() as u64) as usize].to_string()
    }

    fn int(&mut self, d: u32) -> String {
        if d == 0 {
            return match self.pick(9) {
                0 => "9223372036854775807".into(),
                1 | 2 => format!("{}", self.pick(9)),
                _ => self.of(&["a", "b", "x", "y", "i"]),
            };
        }
        let d = d - 1;
        match self.pick(21) {
            0..=2 => format!("({} + {})", self.int(d), self.int(d)),
            3 => format!("({} - {})", self.int(d), self.int(d)),
            4 => format!("({} * {})", self.int(0), self.int(d)),
            5 => format!("({} / ({} % 5 + 6))", self.int(d), self.int(d)),
            6 => format!("({} % {})", self.int(d), self.int(0)),
            7 => format!("({} / {})", self.int(d), self.int(0)),
            8 => format!("(-{})", self.int(d)),
            9 => format!("(({}) as Int)", self.float(d)),
            10 => {
                let op = self.of(&["&", "|", "^"]);
                format!("({} {op} {})", self.int(d), self.int(d))
            }
            11 => {
                let op = self.of(&["<<", ">>"]);
                format!("({} {op} ({} & 65))", self.int(d), self.int(0))
            }
            12 => format!("xs[{} & 3]", self.int(d)),
            13 => format!("g({}, {}, u, xs)", self.int(d), self.int(0)),
            14 => {
                let (c, a, b) = (self.cond(d), self.int(d), self.int(d));
                format!("(if {c} {{ {a} }} else {{ {b} }})")
            }
            15 => "xs.len()".into(),
            16 => self.of(&["p.n", "qq.0", "p.c.len()", "p.pr.0"]),
            17 => format!(
                "ps[{} & 1].{}",
                self.int(d),
                self.of(&["n", "c[1]", "pr.0"])
            ),
            18 => format!("p.c[{} & 1]", self.int(d)),
            _ => self.int(0),
        }
    }

    fn float(&mut self, d: u32) -> String {
        if d == 0 {
            return self.of(&["u", "v", "0.5", "3.0", "1e18", "0.0"]);
        }
        let d = d - 1;
        match self.pick(9) {
            0..=2 => {
                let op = self.of(&["+", "-", "*", "/", "%"]);
                format!("({} {op} {})", self.float(d), self.float(d))
            }
            3 => format!("(({}) as Float)", self.int(d)),
            4 => format!("sqrt({})", self.float(d)),
            5 => format!("(-{})", self.float(d)),
            6 => format!("h({}, {})", self.float(d), self.int(0)),
            7 => match self.pick(4) {
                0 => format!("fs[{} & 1]", self.int(0)),
                1 => "p.w".into(),
                2 => "qq.1".into(),
                _ => format!("ps[{} & 1].w", self.int(0)),
            },
            _ => self.float(0),
        }
    }

    fn cond(&mut self, d: u32) -> String {
        let op = self.of(&["<", "<=", ">", ">=", "==", "!="]);
        if d == 0 {
            return match self.pick(3) {
                0 => "t".into(),
                1 => format!("{} {op} {}", self.int(0), self.int(0)),
                _ => format!("{} {op} {}", self.float(0), self.float(0)),
            };
        }
        let d = d - 1;
        match self.pick(6) {
            0 | 1 => format!("{} {op} {}", self.int(d), self.int(d)),
            2 => format!("{} {op} {}", self.float(d), self.float(d)),
            3 => format!("!({})", self.cond(d)),
            4 => format!("({}) && ({})", self.cond(d), self.cond(d)),
            _ => format!("({}) || ({})", self.cond(d), self.cond(d)),
        }
    }

    fn stmts(&mut self, d: u32, looped: bool) -> String {
        (0..=self.pick(3)).map(|_| self.stmt(d, looped)).collect()
    }

    fn stmt(&mut self, d: u32, looped: bool) -> String {
        let more = d > 0;
        match self.pick(22) {
            0..=2 => format!("x = {}\n", self.int(2)),
            3 => format!("y = {}\n", self.int(2)),
            4 => format!("u = {}\n", self.float(2)),
            5 => format!("v = {}\n", self.float(2)),
            6 => format!("t = {}\n", self.cond(1)),
            7 => format!("if ys.len() < 40 {{ ys.push({}) }}\n", self.int(1)),
            8 => "xs = ys\n".into(),
            9 if more => {
                let c = self.cond(1);
                let (a, b) = (self.stmts(d - 1, looped), self.stmts(d - 1, looped));
                format!("if {c} {{\n{a}}} else {{\n{b}}}\n")
            }
            10 | 11 if more => {
                self.loops += 1;
                let (n, k) = (self.loops, self.pick(5));
                let body = self.stmts(d - 1, true);
                format!("let mut w{n} = 0\nwhile w{n} < {k} {{\nw{n} += 1\n{body}}}\n")
            }
            12 if more => {
                let body = self.stmts(d - 1, true);
                let from = self.of(&["xs", "ys"]);
                format!("for q in {from} {{\nx = x & 1023\ny = q\n{body}}}\n")
            }
            13 if looped => {
                let (c, leave) = (self.cond(1), self.of(&["break", "continue"]));
                format!("if {c} {{ {leave} }}\n")
            }
            13 => {
                let (c, v) = (self.cond(1), self.int(1));
                format!("if {c} {{ return {v} }}\n")
            }
            14 | 15 => {
                let (to, at) = (self.of(&["xs", "ys", "p.c"]), self.int(1));
                // Now and then the index is anything.
                let at = if self.pick(3) == 0 {
                    at
                } else {
                    format!("{at} & 1")
                };
                format!("{to}[{at}] = {}\n", self.int(1))
            }
            16 | 17 => {
                let part = self.of(&["p", "ps[y & 1]", "ps[i & 1]", "ps[1]"]);
                match self.pick(7) {
                    0 => format!("{part}.n = {}\n", self.int(1)),
                    1 => format!("{part}.n += {}\n", self.int(0)),
                    2 => format!("{part}.w = {}\n", self.float(1)),
                    3 => format!("{part}.c[x & 1] = {}\n", self.int(1)),
                    4 => format!("{part}.pr = ({}, {})\n", self.int(1), self.float(0)),
                    5 => format!("{part}.c = xs\n"),
                    _ => format!("{part}.w -= {}\n", self.float(0)),
                }
            }
            18 => self.of(&[
                "p = ps[x & 1]\n",
                "ps[y & 1] = p\n",
                "qq = p.pr\n",
                "ps = [p, ps[0]]\n",
            ]),
            19 => format!("qq = ({}, {})\n", self.int(1), self.float(1)),
            20 => "ys = ps[i & 1].c\n".into(),
            _ => format!("i = {}\n", self.int(1)),
        }
    }

    fn program(&mut self) -> String {
        let mut function = |name: &str, result: &str| {
            let body = self.stmts(3, false);
            let last = self.int(1);
            let result = result.replace("LAST", &last);
            format!(
                "fn {name}(a: Int, b: Int, c: Float, zs: [Int]) -> Int {{\n\
let mut x = a\nlet mut y = 1\nlet mut i = 0\nlet mut u = c\nlet mut v = 1.5\nlet mut t = a > b\n\
let mut xs = zs\nlet mut ys = [a, b, 7, 9]\nlet fs = [c, 2.5]\nlet mut qq = (b, c)\nlet mut p = P {{ n: a, w: 0.5, c: ys, pr: qq }}\nlet mut ps = [p, P {{ n: 2, w: c, c: zs, pr: (3, 1.5) }}]\nif depth(b) {{ return a }}\n{body}{result}\n}}\n"
            )
        };
        let f = function(
            "f",
            "let r = x ^ LAST ^ p.n ^ ps[1].n ^ p.c[0] ^ ps[0].c[1] ^ xs[1] ^ qq.0\nr",
        );
        let g = function("g", "y - x % 1000");
        // `g` may call itself: `b` shrinks towards a stop.
        let g = g
            .replace("if depth(b)", "if b < 1 || b > 3")
            .replace("g(", "gg(")
            .replace("fn gg(", "fn g(");
        let f = f.replace("if depth(b) { return a }\n", "");
        let h = self.float(1).replace('v', "o").replace("h(", "k(");
        let (a, b, c) = (self.pick(7), self.pick(5), self.pick(5));
        format!(
            "import math {{ sqrt }}\nstruct P {{ n: Int, w: Float, c: [Int], pr: (Int, Float) }}\n\
fn k(p: Float, a: Int) -> Float {{ if a > 2 {{ p }} else {{ p * 0.5 }} }}\n\
fn h(o: Float, a: Int) -> Float {{\nlet xs = [1, a, 3, 4]\nlet ys = xs\nlet fs = [o, o]\nlet b = a\nlet x = a\nlet y = 2\nlet i = 1\nlet u = o\nlet t = true\nlet qq = (a, o)\nlet p = P {{ n: a, w: o, c: xs, pr: qq }}\nlet ps = [p, p]\nlet r = {h}\nr\n}}\n\
fn gg(a: Int, b: Int, c: Float, zs: [Int]) -> Int {{ if b > 0 && b < 4 {{ g(a, b - 1, c, zs) }} else {{ a }} }}\n\
{g}{f}\
fn top() -> Int {{ f({a}, {b}, {c}.25, [{a}, 2, 3, {b}, 5]) }}\n"
        )
    }
}

fn seeds(default: u64) -> std::ops::Range<u64> {
    let var = |name: &str| std::env::var(name).ok().and_then(|v| v.parse::<u64>().ok());
    let first = var("FLUX_DIFF_FIRST").unwrap_or(0);
    first..first + var("FLUX_DIFF_SEEDS").unwrap_or(default)
}

#[test]
fn generated_programs() {
    let (mut compiled, mut errors) = (0, 0);
    let seeds = seeds(30);
    let count = seeds.end - seeds.start;
    for seed in seeds {
        let mut g = Gen {
            state: seed,
            loops: 0,
        };
        let src = g.program();
        // Any number of checks may pass before one fails.
        let every = [0, 1, 1 + g.pick(6), 1 + g.pick(60), 1 + g.pick(600)];
        let (result, names) = same(&src, &every);
        compiled += u64::from(names.iter().any(|n| n == "f"));
        errors += u64::from(result.contains("error"));
    }
    println!("{compiled} of {count} compiled, {errors} errors");
    if count >= 30 {
        assert!(compiled > count / 2, "only {compiled} of {count} compiled");
        let few = count / 10;
        assert!(errors > few && errors < count - few, "{errors} of {count}");
    }
}
