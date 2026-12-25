//! Expressions that do not fit in 100 columns break over several lines.

use flux_fmt::format_source;

/// Checks the layout, that a second pass keeps it, and that `input` and the
/// output parse to the same program.
#[track_caller]
fn assert_format(input: &str, expected: &str) {
    let out = format_source(input).expect("formats");
    assert_eq!(out, expected, "\n--- got ---\n{out}");
    assert_eq!(format_source(&out).expect("output parses"), out);
    assert_eq!(tree(input), tree(&out), "the program changed");
}

/// The syntax tree of `source` without its positions.
fn tree(source: &str) -> String {
    let mut diagnostics = flux_diagnostics::DiagnosticBag::new();
    let program =
        flux_syntax::parse_program(flux_diagnostics::SourceId(0), source, &mut diagnostics)
            .expect("parses");
    let text = format!("{program:?}");
    let mut parts = text.split("Span {");
    let mut out = parts.next().unwrap().to_string();
    for part in parts {
        out.push_str(part.split_once('}').expect("span ends").1);
    }
    out
}

fn long(n: usize) -> String {
    format!("\"{}\"", "x".repeat(n - 2))
}

#[test]
fn a_page_breaks_outermost_first() {
    assert_format(
        "derived page: Element = column([heading(1, \"Count: {count}\"), row([button(\"-\", Add(-1)), button(\"+\", Add(1)), button(\"Reset\", Reset())]), text(mood).class(if count < 0 { \"low\" } else { \"ok\" })])\n",
        r#"derived page: Element = column([
    heading(1, "Count: {count}"),
    row([button("-", Add(-1)), button("+", Add(1)), button("Reset", Reset())]),
    text(mood).class(if count < 0 { "low" } else { "ok" }),
])
"#,
    );
}

#[test]
fn short_lists_written_over_lines_are_joined() {
    assert_format(
        "let a = [\n    1,\n    2,\n]\nlet b = f(\n    1,\n)\nlet c = P {\n    x: 1,\n}\nlet d = xs\n    .len()\n",
        "let a = [1, 2]\n\nlet b = f(1)\n\nlet c = P { x: 1 }\n\nlet d = xs.len()\n",
    );
}

#[test]
fn a_line_of_100_columns_stays_and_101_breaks() {
    let fits = format!("let a = [1, {}]\n", long(100 - 13));
    assert_eq!(fits.trim_end().len(), 100);
    assert_format(&fits, &fits);
    let s = long(101 - 13);
    assert_format(
        &format!("let a = [1, {s}]\n"),
        &format!("let a = [\n    1,\n    {s},\n]\n"),
    );
}

#[test]
fn what_follows_an_expression_counts() {
    // `while f(…) {`: 100 columns with the brace, then 101.
    let fits = format!(
        "fn g() {{\n    while f(1, {}) {{\n    }}\n}}\n",
        long(100 - 18)
    );
    assert_eq!(fits.lines().nth(1).unwrap().len(), 100);
    assert_format(&fits, &fits);
    let s = long(101 - 18);
    assert_format(
        &format!("fn g() {{\n    while f(1, {s}) {{\n    }}\n}}\n"),
        &format!("fn g() {{\n    while f(\n        1,\n        {s},\n    ) {{\n    }}\n}}\n"),
    );
}

#[test]
fn nested_arrays_break_only_where_needed() {
    let (a, b) = (long(50), long(60));
    assert_format(
        &format!("let grid = [[1, 2], [{a}, {b}], []]\n"),
        &format!(
            "let grid = [\n    [1, 2],\n    [\n        {a},\n        {b},\n    ],\n    [],\n]\n"
        ),
    );
}

#[test]
fn call_arguments_break_one_per_line() {
    let (a, b) = (long(50), long(60));
    assert_format(
        &format!("fn g() {{\n    f({a}, {b})\n    emit E({a}, {b})\n    return f({a}, {b})\n}}\n"),
        &format!("fn g() {{\n    f(\n        {a},\n        {b},\n    )\n    emit E(\n        {a},\n        {b},\n    )\n    return f(\n        {a},\n        {b},\n    )\n}}\n"),
    );
}

#[test]
fn struct_literals_tuples_and_with_break() {
    let (a, b) = (long(50), long(60));
    assert_format(
        &format!("let p = P {{ x: {a}, y: {b} }}\nlet t = ({a}, {b})\nlet q = p with {{ x: {a}, y: {b} }}\n"),
        &format!("let p = P {{\n    x: {a},\n    y: {b},\n}}\n\nlet t = (\n    {a},\n    {b},\n)\n\nlet q = p with {{\n    x: {a},\n    y: {b},\n}}\n"),
    );
}

#[test]
fn a_last_array_or_closure_stays_on_the_calls_line() {
    let (a, b) = (long(50), long(60));
    assert_format(
        &format!("let e = el(\"div\", [{a}, {b}])\nlet m = xs.map(|x| f({a}, {b}))\n"),
        &format!("let e = el(\"div\", [\n    {a},\n    {b},\n])\n\nlet m = xs.map(|x| f(\n    {a},\n    {b},\n))\n"),
    );
}

#[test]
fn a_method_chain_breaks_before_each_call() {
    assert_format(
        "let names = people.filter(|p| p.age > 17 && p.active).map(|p| p.name.trim()).sort_by(|a, b| a < b).join(\", \")?\n",
        "let names = people\n    .filter(|p| p.age > 17 && p.active)\n    .map(|p| p.name.trim())\n    .sort_by(|a, b| a < b)\n    .join(\", \")?\n",
    );
}

#[test]
fn methods_follow_a_broken_list() {
    let (a, b) = (long(50), long(60));
    assert_format(
        &format!("let c = column([{a}, {b}]).gap(2).class(\"page\")\n"),
        &format!("let c = column([\n    {a},\n    {b},\n]).gap(2).class(\"page\")\n"),
    );
}

#[test]
fn a_long_text_alone_is_not_moved_to_its_own_line_in_vain() {
    let input = format!("fn g() {{\n    println({})\n}}\n", long(120));
    assert_format(&input, &input);
}

#[test]
fn a_long_value_if_uses_blocks() {
    let (a, b) = (long(50), long(60));
    assert_format(
        &format!("let v = [1, if c {{ {a} }} else {{ {b} }}]\n"),
        &format!("let v = [\n    1,\n    if c {{\n        {a}\n    }} else {{\n        {b}\n    }},\n]\n"),
    );
}

#[test]
fn expressions_in_a_string_stay_on_its_line() {
    let input = format!(
        "let s = \"{{f({}, 1)}} {}\"\n",
        "a".repeat(50),
        "b".repeat(60)
    );
    assert_format(&input, &input);
}

#[test]
fn operands_break_inside_a_binary_expression() {
    let (a, b) = (long(50), long(60));
    assert_format(
        &format!("let v = x + f({a}, {b}) + (1 - y) * 2\n"),
        &format!("let v = x + f(\n    {a},\n    {b},\n) + (1 - y) * 2\n"),
    );
}

#[test]
fn comments_inside_lists_keep_their_place() {
    assert_format(
        "let xs = [ // all\n  // first\n  1, // one\n  2 // two\n  , 3,\n // end\n]\nlet p = P {\n// x\nx: 1, // the x\ny: f(\n  2, // two\n), }\n",
        "let xs = [ // all\n    // first\n    1, // one\n    2, // two\n    3,\n    // end\n]\n\nlet p = P {\n    // x\n    x: 1, // the x\n    y: f(\n        2, // two\n    ),\n}\n",
    );
}

#[test]
fn a_comment_deep_inside_breaks_every_list_around_it() {
    assert_format(
        "derived page = column([row([\n// the button\nbutton(\"+\")]), text(\"a\")])\n",
        "derived page = column([\n    row([\n        // the button\n        button(\"+\"),\n    ]),\n    text(\"a\"),\n])\n",
    );
}

#[test]
fn comments_inside_a_chain_keep_their_place() {
    assert_format(
        "let ys = xs // all\n  // positive\n  .filter(|x| x > 0) // kept\n  .map(|x| x * 2)\n",
        "let ys = xs // all\n    // positive\n    .filter(|x| x > 0) // kept\n    .map(|x| x * 2)\n",
    );
}

#[test]
fn comments_with_no_place_are_still_refused() {
    for input in [
        "let a = 1 + // one\n 2\n",
        "let a = [1 + // one\n 2, 3]\n",
        "let a = [1 + // one\n f(2), 3]\n",
        "let a = f // f\n (1, 2)\n",
        "let a = P { x: // x\n 1 }\n",
        "let a = P { x: // x\n [1] }\n",
        "let a = xs. // dot\n map(f)\n",
        "let a = |x| // body\n [x]\n",
        "let a = if c { // note\n for x in xs { f(x) } 1 } else { 2 }\n",
        "let a = match n { // arms\n 0 => [1], _ => [2] }\n",
    ] {
        let err = format_source(input).expect_err(input);
        assert!(format!("{:?}", err.errors).contains("comment"), "{input}");
    }
}

/// Breaking must not take exponential time when nothing fits any more.
#[test]
fn deep_nesting_formats_quickly() {
    for (open, close) in [
        ("[1, ", "]"),
        ("f(", ")"),
        ("some_name(", ")"),
        ("f(1, [", "])"),
        ("xs.map(|x| ", ")"),
        ("xs.map(|x| x).filter(|x| ", ")"),
        ("P { x: ", " }"),
        ("(1 + ", ")"),
        ("if c { 1 } else { ", " }"),
        ("match n { 0 => 1, _ => ", " }"),
        ("[match n { 0 => 1, _ => f(", ") }]"),
    ] {
        for depth in [10, 40] {
            let input = format!("let a = {}1{}\n", open.repeat(depth), close.repeat(depth));
            let Ok(once) = format_source(&input) else {
                continue; // nested deeper than the parser allows
            };
            assert_eq!(tree(&input), tree(&once), "{open}");
            assert_eq!(format_source(&once).expect("output parses"), once, "{open}");
        }
    }
}

#[test]
fn a_short_operand_in_the_middle_is_not_broken() {
    let input = format!(
        "fn g() {{\n    println({} + to_string(line.price) + \" = \" + {})\n}}\n",
        long(60),
        long(30)
    );
    assert_format(&input, &input);
}

#[test]
fn comments_between_members_keep_their_place() {
    let input = "impl P {\n    // first\n    fn a(self) -> Int {\n        1\n    } // after a\n\n    // second\n    fn b(self) -> Int {\n        // inside\n        2\n    }\n    // end\n}\n\nlive fn C() {\n    // the count\n    let mut n = 0 // now\n    // the event\n    event Add\n\n    // on add\n    on Add {\n        n += 1\n    }\n    // end\n}\n";
    assert_format(input, input);
}

/// A `\` or `"` in a raw string is text, and does not hide what follows it.
#[test]
fn comments_after_raw_strings_are_kept() {
    let input = "let a = r\"\\\" // one\n\nlet b = [\n    r\"\\\", // two\n    r#\"\" // text\"#, // three\n]\n\nlet for_r = 1 // four\n";
    assert_format(input, input);
}
