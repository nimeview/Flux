//! The flat bytecode VM against the tree-walking one: the same value, or the
//! same runtime error with the same trace, for written and generated programs.

use flux_cli::pipeline::{compile_with_mode, source_from};
use flux_runtime::{set_flat_enabled, ExecutionMode};

/// Two lines before every program.
const IMPORTS: &str =
    "import collections { len, map, push, range, reduce, set }\nimport testing { assert }\n";

/// `top()`'s value or its error with the trace, and how many functions were flat.
fn run_on(src: &str, flat: bool, mode: ExecutionMode) -> (String, usize) {
    set_flat_enabled(flat);
    let compiled = compile_with_mode(source_from("t.fl", src), mode);
    set_flat_enabled(true);
    let mut compiled = match compiled {
        Ok(compiled) => compiled,
        Err(failed) => panic!("did not compile:\n{src}\n{:?}", failed.diagnostics.errors),
    };
    let result = match compiled.executor.call("top", &[]) {
        Ok(v) => v.display_string(),
        Err(e) => format!("{e:#}"),
    };
    (result, compiled.executor.flat_functions().0)
}

/// Both VMs agree; gives what they agreed on. At least `covered` functions
/// must have run flat, or the comparison says nothing.
fn agree(src: &str, covered: usize) -> String {
    let src = &format!("{IMPORTS}{src}");
    let (old, none) = run_on(src, false, ExecutionMode::Vm);
    let (new, flat) = run_on(src, true, ExecutionMode::Vm);
    assert_eq!(none, 0);
    assert!(flat >= covered, "{flat} functions are flat:\n{src}");
    assert_eq!(old, new, "\n{src}");
    new
}

#[test]
fn an_error_crossing_both_vms_has_the_whole_trace() {
    // `through` calls a closure, so the old VM runs it between two flat ones.
    let src = "fn deep(n: Int) -> Int {\n    let z = n - 3\n    10 / z\n}\n\
fn through(n: Int) -> Int {\n    let xs = map([n], |x| deep(x))\n    xs[0]\n}\n\
fn top() -> Int {\n    let mut i = 0\n    while i < 9 {\n        i += through(i) - through(i) + 1\n    }\n    i\n}\n";
    let error = agree(src, 2);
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
        let error = agree(&src, 2);
        assert!(error.contains(message), "{expr}: {error}");
        assert!(error.contains("at f (t.fl:"), "{expr}: {error}");
    }
}

#[test]
fn endless_recursion_is_an_error_not_a_crash() {
    let flat = agree(
        "fn f(n: Int) -> Int { f(n + 1) + 1 }\nfn top() -> Int { f(0) }\n",
        2,
    );
    assert!(flat.contains("call depth limit exceeded"), "{flat}");
    // The two VMs call each other all the way down.
    let mixed = agree(
        "fn f(n: Int) -> Int { g(n + 1) + 1 }\n\
fn g(n: Int) -> Int { reduce([n], 0, |a, x| a + f(x)) }\n\
fn top() -> Int { f(0) }\n",
        2,
    );
    assert!(mixed.contains("call depth limit exceeded"), "{mixed}");
    // The last allowed depth works.
    assert_eq!(
        agree(
            "fn f(n: Int) -> Int { if n == 0 { 0 } else { 1 + f(n - 1) } }\nfn top() -> Int { f(9998) }\n",
            2
        ),
        "9998"
    );
}

#[test]
fn arrays_are_values() {
    let src = "fn grow(xs: [Int]) -> [Int] {\n    let mut ys = xs\n    ys[0] = 9\n    ys = push(ys, 7)\n    ys\n}\n\
fn top() -> ([Int], [Int], [Int], [[Int]]) {\n    let a = [1, 2]\n    let mut b = a\n    b[1] = 5\n    let c = grow(b)\n    let mut grid = [a, a]\n    grid[0] = push(grid[1], 3)\n    let out = (a, b, c, grid)\n    out\n}\n";
    assert_eq!(
        agree(src, 2),
        "([1, 2], [1, 5], [9, 5, 7], [[1, 2, 3], [1, 2]])"
    );
}

#[test]
fn a_loop_goes_over_what_it_was_given() {
    let src = "fn top() -> ([Int], [String], Int, String) {\n    let mut xs = [1, 2, 3]\n    for x in xs {\n        xs = push(xs, x * 10)\n    }\n\
    let mut names = [\"a\", \"b\"]\n    for name in names {\n        names[0] = name + names[0]\n        names = push(names, name)\n    }\n\
    let mut n = 0\n    let mut keys = \"\"\n    let mut m: Map[String, Int] = Map::new()\n    m[\"x\"] = 1\n    m[\"y\"] = 2\n    for (k, v) in m {\n        n += v\n        keys = keys + k\n    }\n    (xs, names, n, keys)\n}\n";
    assert_eq!(
        agree(src, 0),
        "([1, 2, 3, 10, 20, 30], [\"baa\", \"b\", \"a\", \"b\"], 3, \"xy\")"
    );
}

#[test]
fn a_variable_read_before_a_change_in_one_expression_keeps_its_old_value() {
    let src = "fn top() -> (Int, Int, [Int]) {\n    let mut x = 5\n    let y = x + (if x > 0 {\n        x = 100\n        x\n    } else {\n        1\n    }) + x\n\
    let mut xs = [1, 2, 3]\n    let mut i = 0\n    xs[i] += (if i == 0 {\n        i = 2\n        xs[1] = 50\n        i\n    } else {\n        0\n    })\n    let out = (x, y, xs)\n    out\n}\n";
    assert_eq!(agree(src, 1), "(100, 205, [3, 50, 3])");
}

#[test]
fn leaving_nested_loops_and_expressions() {
    let src = "fn f(n: Int) -> String {\n    let mut out = \"\"\n    for a in [\"p\", \"q\", \"r\"] {\n        let mut i = 0\n        while true {\n            i += 1\n            if i == 2 { continue }\n            if i > 4 { break }\n            for b in [\"x\", \"y\"] {\n                if i == n && a == \"q\" {\n                    return out + \"!\" + b\n                }\n                out = out + a + b + (if i == 3 { continue } else { \".\" })\n            }\n        }\n    }\n    out\n}\n\
fn top() -> [String] { [f(1), f(3), f(4), f(9)] }\n";
    let shown = agree(src, 2);
    assert!(shown.contains('!'), "{shown}");
}

#[test]
fn maps_keep_their_rules() {
    let src = "fn top() -> (Map[String, Int], Int) {\n    let mut m: Map[String, Int] = Map::new()\n    m[\"a\"] = 1\n    m[\"a\" + \"\"] += 4\n    m[\"b\"] = 2\n    let copy = m\n    m = set(m, \"c\", 3)\n    m[\"b\"] -= 7\n    let out = (m, copy[\"b\"])\n    out\n}\n";
    agree(src, 1);
    let missing = agree(
        "fn top() -> Int {\n    let mut m: Map[String, Int] = Map::new()\n    m[\"a\"] = 1\n    m[\"z\"] += 1\n    m[\"a\"]\n}\n",
        1,
    );
    assert!(missing.contains("key not found"), "{missing}");
}

#[test]
fn not_a_number_fails_every_comparison_but_unequal() {
    let src = "fn t(a: Float, b: Float) -> [Bool] {\n    let mut out: [Bool] = []\n    if a < b { out = push(out, true) } else { out = push(out, false) }\n    if a >= b { out = push(out, true) } else { out = push(out, false) }\n    if !(a < b) { out = push(out, true) } else { out = push(out, false) }\n    if a == b { out = push(out, true) } else { out = push(out, false) }\n    if a != b { out = push(out, true) } else { out = push(out, false) }\n    push(out, a <= b)\n}\n\
fn top() -> [[Bool]] {\n    let nan = 0.0 / 0.0\n    [t(nan, 1.0), t(1.0, nan), t(nan, nan), t(1.0, 2.0), t(0.0, 0.0 - 0.0)]\n}\n";
    agree(src, 2);
}

#[test]
fn small_integers_and_float32_keep_their_width() {
    let src = "fn top() -> (UInt8, Int32, Float32, Bool) {\n    let a = 250 as UInt8\n    let b = a - (1 as UInt8)\n    let c = (7 as Int32) * (0 - 3) as Int32\n    let d = (0.1 as Float32) + (0.2 as Float32)\n    let out = (b, c, d, b > a || c < (0 as Int32))\n    out\n}\n";
    agree(src, 1);
    let over = agree(
        "fn top() -> UInt8 {\n    let a = 250 as UInt8\n    a + (10 as UInt8)\n}\n",
        1,
    );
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
    let run = |flat: bool| {
        set_flat_enabled(flat);
        let src = format!("{IMPORTS}{src}");
        let compiled = compile_with_mode(source_from("t.fl", &src), ExecutionMode::Vm);
        set_flat_enabled(true);
        let mut executor = match compiled {
            Ok(compiled) => compiled.executor,
            Err(failed) => panic!("{:?}", failed.diagnostics.errors),
        };
        for name in ["step", "swap", "step", "swap", "step"] {
            executor.call(name, &[]).unwrap();
        }
        let log = executor.call("top", &[]).unwrap().display_string();
        (log, executor.flat_functions().0)
    };
    assert_eq!(run(false), ("[7, 1, 1, 0]".to_string(), 0));
    assert_eq!(run(true), ("[7, 1, 1, 0]".to_string(), 2));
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
        match self.pick(12) {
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
            _ => self.int(0),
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
        match self.pick(13) {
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
            9 => format!("if {} {{ return ({}, xs, ys) }}", self.cond(1), self.int(1)),
            10 | 11 if depth > 0 => {
                let v = format!("w{depth}");
                format!(
                    "for {v} in {} {{\n x = {v} - x\n {}}}",
                    self.of(&["xs", "range(0, 4)", "push(ys, x)"]),
                    self.stmts(depth - 1, true)
                )
            }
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
            "enum E {{ A(Int), B }}\n\
fn g(a: Int, b: Int) -> Int {{ if a > b {{ a - b }} else {{ b }} }}\n\
fn h(n: Int) -> Int {{\n    match (if n % 2 == 0 {{ A(n) }} else {{ B }}) {{ A(v) => g(v, 1), B => 3 }}\n}}\n\
fn f(a: Int, b: Int) -> (Int, [Int], [Int]) {{\n let mut x = a\n let mut y = b\n let mut flag = a > b\n let mut xs = [a, b, 3]\n let mut ys = xs\n let mut i = 0\n\
 while i < 5 {{\n i += 1\n {}}}\n {}let out = (x + y, xs, ys)\n out\n}}\n\
fn top() -> (Int, [Int], [Int]) {{ f({a}, {b}) }}\n",
            self.stmts(2, true),
            self.stmts(2, false)
        )
    }
}

#[test]
fn generated_programs_give_the_same_on_both() {
    let seeds: u64 = std::env::var("FLUX_DIFF_SEEDS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(300);
    // A long run can be split: `FLUX_DIFF_FIRST` is its first seed.
    let first: u64 = std::env::var("FLUX_DIFF_FIRST")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(0);
    let (mut values, mut errors) = (0, 0);
    for seed in first..first + seeds {
        let src = Gen(seed.wrapping_mul(0x9E37_79B9) + 1).program();
        // `g`, `f`, and `top`.
        if agree(&src, 3).starts_with("runtime error") {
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
