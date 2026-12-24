//! VM/JIT parity beyond numbers. The VM is the reference: each case must give
//! the same value (including its width) or the same error on both engines. Each
//! must really be compiled, so that running it on the VM twice cannot make
//! the comparison pass by itself.

use flux_cli::pipeline::{compile_with_mode, source_from};
use flux_runtime::{ExecutionMode, RuntimeValue};

const PRELUDE: &str = "import collections { len, range, get }\n\
import math { abs, min, max, clamp, sqrt, floor, ceil, pow }\n\
import str { str_len, str_contains, str_starts_with, str_ends_with, str_to_lower, str_to_upper, to_string }\n\
import option { Some, None }\n\
enum Color {\n    Red,\n    Named(String),\n    Level(Int),\n    Wrap(Color)\n}\n\
fn inc(n: Int) -> Int {\n    n + 1\n}\n\
fn fact(n: Int) -> Int {\n    if n <= 1 {\n        1\n    } else {\n        n * fact(n - 1)\n    }\n}\n\
fn forever(n: Int) -> Int {\n    forever(n + 1) + 1\n}\n\
fn level(c: Color) -> Int {\n    match c {\n        Level(n) => n,\n        Wrap(inner) => level(inner) + 100,\n        _ => 0\n    }\n}\n";

/// Outcome of `t()` on one engine, and whether `t` ran natively.
fn outcome(src: &str, args: &[RuntimeValue], mode: ExecutionMode) -> (String, bool) {
    flux_jit::native::hot_after(1);
    let mut compiled = match compile_with_mode(source_from("<parity>", src), mode) {
        Ok(compiled) => compiled,
        Err(failed) => return (format!("compile: {:?}", failed.diagnostics.errors), false),
    };
    let result = compiled.executor.call("t", args);
    let native = compiled
        .executor
        .jit_stats()
        .is_some_and(|stats| stats.compiled.iter().any(|n| n == "t"));
    (
        match result {
            Ok(value) => format!("{value:?}"),
            Err(err) => format!("error: {err}"),
        },
        native,
    )
}

fn check(cases: &[&str]) {
    let mut failures = Vec::new();
    for body in cases {
        let src = format!("{PRELUDE}fn t() {{\n    {body}\n}}\n");
        let (vm, _) = outcome(&src, &[], ExecutionMode::Vm);
        let (jit, native) = outcome(&src, &[], ExecutionMode::Jit);
        if vm.starts_with("compile:") {
            failures.push(format!("{body}\n  does not compile: {vm}"));
        } else if vm != jit {
            failures.push(format!("{body}\n  vm:  {vm}\n  jit: {jit}"));
        } else if !native {
            failures.push(format!("{body}\n  was not compiled ({vm})"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn integers_of_every_width() {
    check(&[
        "200u8 + 55u8",
        "200u8 + 100u8",
        "0u8 - 1u8",
        "100i8 + 27i8",
        "100i8 + 28i8",
        "-128i8 / -1i8",
        "-128i8 % -1i8",
        "2147483647i32 + 1i32",
        "1i32 + 2i64",
        "1u8 + 1i32",
        "18446744073709551615u64",
        "18446744073709551615u64 + 1u64",
        "9223372036854775807 + 1",
        "-9223372036854775808 / -1",
        "-9223372036854775808 % -1",
        "9223372036854775807 * 2",
        "5 % -3",
        "-5 / 2",
        "-5 % 2",
        "1 / 0",
        "1 % 0",
        "-(1u8 as Int)",
        "-(-9223372036854775807 - 1)",
        "1u8 < 2i32",
        "255u8 == 255i32",
        "300 as UInt8",
        "-1 as UInt64",
        "255u8 as Int8",
        "255u8 as Int",
        "127 as Int8",
    ]);
}

#[test]
fn floats() {
    check(&[
        "1.5 + 2.25",
        "1.0 / 0.0",
        "-1.0 / 0.0",
        "0.0 / 0.0",
        "5.5 % 2.0",
        "-5.5 % 2.0",
        "1.0 % 0.0",
        "100000000000000000000.0 * 100000000000000000000.0",
        "0.1 + 0.2",
        "0.1f32 + 0.2f32",
        "1.5f32 + 1.5",
        "1 + 2.5",
        "(0.0 / 0.0) == (0.0 / 0.0)",
        "(0.0 / 0.0) != (0.0 / 0.0)",
        "(0.0 / 0.0) < 1.0",
        "(0.0 / 0.0) > 1.0",
        "-0.0 == 0.0",
        "-(0.0)",
        "1 == 1.0",
        "1 < 1.5",
        "9007199254740993 == 9007199254740992.0",
        "2.9 as Int",
        "-2.9 as Int",
        "100000000000000000000.0 as Int",
        "(0.0 / 0.0) as Int",
        "3 as Float",
        "0.1 as Float32",
        "100000000000000000000000000000000000000000000.0 as Float32",
    ]);
}

#[test]
fn math_builtins() {
    check(&[
        "abs(-3)",
        "abs(-9223372036854775807 - 1)",
        "abs(-1.5)",
        "min(1, 2)",
        "max(1, 2)",
        "min(1.5, 2.5)",
        "max(0.0 / 0.0, 1.0)",
        "clamp(5, 0, 3)",
        "clamp(-1, 0, 3)",
        "clamp(1.5, 0.0, 1.0)",
        "sqrt(4.0)",
        "sqrt(-1.0)",
        "floor(1.5)",
        "ceil(1.5)",
        "floor(-1.5)",
        "pow(2, 10)",
        "pow(2, 100)",
        "pow(2, -1)",
        "pow(2.0, 0.5)",
    ]);
}

#[test]
fn booleans_and_short_circuit() {
    check(&[
        "!true",
        "true && false",
        "false && (1 / 0 == 1)",
        "true || (1 / 0 == 1)",
        "true && (1 / 0 == 1)",
        "false || (1 / 0 == 1)",
        "true == false",
        "if 1 < 2 { 10 } else { 1 / 0 }",
        "if 1 > 2 { 1 / 0 } else { 20 }",
        "if 1 / 0 == 1 { 1 } else { 2 }",
    ]);
}

#[test]
fn strings() {
    check(&[
        "\"a\" + \"b\"",
        "\"\" + \"\"",
        "\"h\u{e9}llo \" + \"\u{540d}\u{524d} \u{1F389}\"",
        "\"a\" == \"a\"",
        "\"a\" != \"a\"",
        "\"a\" == \"b\"",
        "\"a\" + \"b\" == \"ab\"",
        "str_len(\"h\u{e9}llo\")",
        "str_len(\"\")",
        "len(\"abc\")",
        "str_contains(\"abc\", \"b\")",
        "str_starts_with(\"abc\", \"ab\")",
        "str_ends_with(\"abc\", \"bc\")",
        "str_to_lower(\"AbC\")",
        "str_to_upper(\"h\u{e9}llo\")",
        "let a = \"x\"\n    let b = a + a\n    b + b",
    ]);
}

/// Interpolation lowers to `to_string`, so each value form must print alike.
#[test]
fn to_string_and_interpolation() {
    check(&[
        "\"v={1 + 1}\"",
        "\"{1}{2} and {\"s\"}\"",
        "to_string(9223372036854775807)",
        "to_string(-1)",
        "to_string(255u8)",
        "to_string(1.0)",
        "to_string(0.1 + 0.2)",
        "to_string(1.0 / 0.0)",
        "to_string(-1.0 / 0.0)",
        "to_string(0.0 / 0.0)",
        "to_string(true)",
        "to_string(\"h\u{e9}llo\")",
        "to_string([1, 2, 3])",
        "to_string([\"a\", \"b\"])",
        "to_string([[1.5], []])",
        "to_string(Red)",
        "to_string(Level(3))",
        "to_string(Named(\"x\"))",
        "to_string(Wrap(Wrap(Level(1))))",
        "\"{1 / 0}\"",
        "let mut s = \"\"\n    for i in range(0, 3) {\n        s = s + \"{i},\"\n    }\n    s",
    ]);
}

#[test]
fn arrays() {
    check(&[
        "[1, 2][0]",
        "[1, 2][1]",
        "[1, 2][2]",
        "[1, 2][0 - 1]",
        "[[1], [2, 3]][1][1]",
        "[[1], [2, 3]][1]",
        "[1.5, 2.5][1]",
        "[\"a\", \"b\"][1]",
        "[true, false][1]",
        "[1u8, 2u8][1]",
        "[1u8, 2u8][1] + 255u8",
        "len([1, 2, 3])",
        "len([[1], [2]])",
        "len(range(5))",
        "range(3)",
        "range(1, 4)",
        "range(5, 0, -2)",
        "range(0, 3, 0)",
        "range(100000000000)",
        "[1, 2] == [1, 2]",
        "[1, 2] == [1, 3]",
        "[[1], [2]] == [[1], [2]]",
        "[\"a\"] == [\"a\"]",
        "[0.0 / 0.0] == [0.0 / 0.0]",
        "[1, 2]",
        "let mut s = 0\n    for x in [1, 2, 3] {\n        s = s + x\n    }\n    s",
        "let mut s = \"\"\n    for x in [\"a\", \"b\"] {\n        s = s + x\n    }\n    s",
        "let mut s = 0\n    for x in range(0) {\n        s = s + 1\n    }\n    s",
        "let xs = [1, 2]\n    let ys = xs\n    ys[0] + xs[1]",
    ]);
}

#[test]
fn enums() {
    check(&[
        "Red",
        "Named(\"x\")",
        "Level(3)",
        "Wrap(Wrap(Level(3)))",
        "Red == Red",
        "Level(1) == Level(1)",
        "Level(1) == Level(2)",
        "Named(\"a\") == Named(\"a\")",
        "Red == Level(1)",
        "level(Wrap(Wrap(Level(3))))",
        "match Named(\"z\") {\n        Named(s) => s + \"!\",\n        _ => \"\"\n    }",
        "match Level(2) {\n        Level(0) => 1,\n        Level(n) => n * 2,\n        _ => 0\n    }",
        "[Red, Level(1)][1]",
        "match [Red, Level(4)][1] {\n        Level(n) => n,\n        _ => 0\n    }",
        "match Wrap(Level(5)) {\n        Wrap(Level(n)) => n,\n        _ => 0\n    }",
        "match 3 {\n        1 => 10,\n        3 => 30,\n        _ => 0\n    }",
        "match \"b\" {\n        \"a\" => 1,\n        \"b\" => 2,\n        _ => 0\n    }",
        "match true {\n        true => 1,\n        _ => 0\n    }",
    ]);
}

#[test]
fn control_flow_and_calls() {
    check(&[
        "inc(inc(1))",
        "fact(10)",
        "fact(25)",
        "forever(0)",
        "let mut i = 0\n    while i < 5 {\n        i = i + 1\n    }\n    i",
        "let mut i = 0\n    while true {\n        i = i + 1\n        if i == 3 {\n            return i * 2\n        }\n    }\n    0",
        "for x in [1, 2, 3] {\n        if x == 2 {\n            return x * 10\n        }\n    }\n    0",
        "let x = 1\n    if true {\n        let x = 2\n        x + 1\n    } else {\n        x\n    }",
        "let mut x = 1\n    if true {\n        x = 2\n    }\n    x",
        "let mut x = 1\n    if false {\n        x = 2\n    } else {\n        x = 3\n    }\n    x",
        "let mut x = 0\n    for i in range(3) {\n        let y = i * 2\n        x = x + y\n    }\n    x",
        "let mut x = 0\n    let mut i = 0\n    while i < 3 {\n        let y = i\n        if y == 1 {\n            x = x + 10\n        }\n        i = i + 1\n    }\n    x",
        "let mut s = 0\n    for a in [1, 2] {\n        for b in [10, 20] {\n            s = s + a * b\n        }\n    }\n    s",
        "let x = if true { 1 } else { 2 }\n    x",
        "let mut x = 1\n    x = x / 0\n    x",
        "if true {\n        1\n    }\n    2",
        "let mut i = 0\n    while true {\n        i = i + 1\n        if i == 3 {\n            break\n        }\n    }\n    i",
        "match get([1], 0) {\n        Some(n) => n,\n        None => 0\n    }",
    ]);
}

fn int(n: i64) -> RuntimeValue {
    RuntimeValue::int_i64(n)
}

fn text(s: &str) -> RuntimeValue {
    RuntimeValue::string(s.to_string())
}

fn color(variant: &str, payload: Option<RuntimeValue>) -> RuntimeValue {
    RuntimeValue::user_enum("Color", variant, payload)
}

/// Values from the host cross into compiled code and back unchanged.
#[test]
fn arguments_cross_the_engine_boundary_unchanged() {
    let u8_value = RuntimeValue::Int {
        width: flux_value::IntWidth::U8,
        bits: 200,
    };
    let f32_value = RuntimeValue::Float {
        width: flux_value::FloatWidth::F32,
        bits: 1.5f32.to_bits() as u64,
    };
    let cases: Vec<(&str, RuntimeValue)> = vec![
        ("x: Int", int(-7)),
        ("x: Int", int(i64::MIN)),
        ("x: UInt8", u8_value),
        ("x: Float32", f32_value),
        ("x: Float", RuntimeValue::float_f64(f64::NAN)),
        ("x: Float", RuntimeValue::float_f64(-0.0)),
        ("x: Bool", RuntimeValue::Bool(true)),
        ("x: String", text("h\u{e9}llo \u{1F389}")),
        ("x: String", text("")),
        ("x: [Int]", RuntimeValue::array(vec![])),
        ("x: [Int]", RuntimeValue::array(vec![int(1), int(2)])),
        (
            "x: [[String]]",
            RuntimeValue::array(vec![RuntimeValue::array(vec![text("a")])]),
        ),
        ("x: Color", color("Red", None)),
        ("x: Color", color("Named", Some(text("n")))),
        (
            "x: Color",
            color("Wrap", Some(color("Level", Some(int(3))))),
        ),
        (
            "x: [Color]",
            RuntimeValue::array(vec![color("Level", Some(int(1))), color("Red", None)]),
        ),
        (
            "x: Option[Int]",
            RuntimeValue::Option(Some(Box::new(int(1)))),
        ),
    ];
    let mut failures = Vec::new();
    for (param, value) in &cases {
        let src = format!("{PRELUDE}fn t({param}) {{\n    x\n}}\n");
        let args = std::slice::from_ref(value);
        let (vm, _) = outcome(&src, args, ExecutionMode::Vm);
        let (jit, _) = outcome(&src, args, ExecutionMode::Jit);
        if vm.starts_with("compile:") || vm != jit || vm != format!("{value:?}") {
            failures.push(format!("{param} {value:?}\n  vm:  {vm}\n  jit: {jit}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Stdout and status of a whole program on an engine.
fn run_program(path: &std::path::Path, cwd: &std::path::Path, engine: &str) -> String {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_flux"))
        .args(["run", engine, "--no-cache", "--quiet"])
        // The JIT compiles all code before it first runs.
        .env("FLUX_JIT_HOT", "1")
        .arg(path)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .output()
        .expect("spawn flux");
    format!(
        "{:?}\n--- stdout\n{}\n--- stderr\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn programs_in(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            if path
                .file_name()
                .is_some_and(|n| n != ".flux" && n != "fail")
            {
                programs_in(&path, out);
            }
        } else if path.extension().is_some_and(|e| e == "fl") {
            out.push(path);
        }
    }
}

/// Every program in the repository behaves the same on both engines,
/// including the bindings a program without `main` prints.
#[test]
fn every_repository_program_matches_on_both_engines() {
    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = Vec::new();
    for dir in ["programs", "examples"] {
        programs_in(&root.join(dir), &mut files);
    }
    files.sort();
    assert!(files.len() > 80, "only {} programs", files.len());
    let mut failures = Vec::new();
    for file in &files {
        let cwd = file.parent().unwrap();
        let vm = run_program(file, cwd, "--vm");
        let jit = run_program(file, cwd, "--jit");
        if vm != jit {
            failures.push(format!("{}\nVM: {vm}\nJIT: {jit}", file.display()));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}
