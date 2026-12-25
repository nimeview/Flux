//! The library module `web`: pages and actions as values, in `flux run`.

use std::fs;
use std::process::Command;

/// Output and errors of `flux ARGS main.fl`, on the VM and with the JIT.
fn flux(command: &str, source: &str) -> (i32, String, String) {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("main.fl"), source).unwrap();
    let run = |mode: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_flux"))
            .arg(command)
            .args(mode)
            .arg("main.fl")
            .current_dir(dir.path())
            .output()
            .unwrap();
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        (
            output.status.code().unwrap(),
            text(&output.stdout),
            text(&output.stderr),
        )
    };
    if command != "run" {
        return run(&[]);
    }
    let vm = run(&["--vm", "--no-cache"]);
    assert_eq!(vm, run(&["--jit", "--no-cache"]), "the JIT differs");
    vm
}

fn prints(source: &str, expected: &str) {
    let (status, out, err) = flux("run", source);
    assert_eq!((status, out.as_str(), err.as_str()), (0, expected, ""));
}

fn fails(command: &str, source: &str, expected: &[&str]) {
    let (status, _, err) = flux(command, source);
    assert_eq!(status, 1, "{err}");
    for part in expected {
        assert!(err.contains(part), "no `{part}` in: {err}");
    }
}

#[test]
fn a_page_is_a_value() {
    prints(
        "import io { println }\n\
         import web { Element, text, button, link }\n\
         event Add(n: Int)\n\
         fn part(n: Int) -> Element { button(\"b\", Add(n)).class(\"x\").class(\"y\") }\n\
         fn main() {\n\
         \x20   println(\"{part(1)}\")\n\
         \x20   println(\"{part(1) == part(1)} {part(1) == part(2)} {text(\"a\") == text(\"b\")}\")\n\
         }\n",
        "Element { attributes: {\"class\": \"x y\", \"type\": \"button\"}, children: [], \
         click: Some(Add(1)), key: \"\", tag: \"button\", text: \"b\", typed: None }\ntrue false false\n",
    );
}

#[test]
fn an_action_is_an_event_with_its_values() {
    prints(
        "import io { println }\n\
         import web { Action, Element, text }\n\
         event Add(n: Int)\nevent Reset\nevent Show(e: Element, name: String)\n\
         fn twice(a: Action) -> [Action] { [a, a] }\n\
         fn make(n: Int) -> Action { Add(n) }\n\
         fn same[T](x: T) -> T { x }\n\
         fn main() {\n\
         \x20   println(\"{twice(Add(1))} {same(make(2))} {Some(Reset())}\")\n\
         \x20   println(\"{[1, 2].map(|i| Add(i * 10))}\")\n\
         \x20   println(\"{make(1) == Add(1)} {make(1) == Add(2)} {make(1) == Reset()}\")\n\
         \x20   println(\"{Show(text(\"a\"), \"b\") == Show(text(\"a\"), \"b\")}\")\n\
         }\n",
        "[Add(1), Add(1)] Add(2) Some(Reset())\n[Add(10), Add(20)]\ntrue false false\ntrue\n",
    );
}

/// Making an action sends nothing, so a derived value may; two instances'
/// actions differ.
#[test]
fn a_components_action_names_its_instance() {
    prints(
        "import io { println }\n\
         import web { Element, button }\n\
         live fn Item(id: Int) {\n\
         \x20   event Toggle\n\
         \x20   on Toggle { println(\"never\") }\n\
         \x20   pub derived view: Element = button(\"x\", Toggle())\n\
         }\n\
         let a = Item(1)\nlet b = Item(2)\n\
         derived same = a.view == b.view\n\
         act fn main() {\n\
         \x20   println(\"{same} {a.view == a.view} {\"{a.view}\".contains(\"Item.Toggle()\")}\")\n\
         }\n",
        "false true true\n",
    );
}

/// An event without its last value, a text, waits for it.
#[test]
fn a_field_takes_an_event_without_its_text() {
    prints(
        "import io { println }\n\
         import web { Action, TextAction, Element, input, checkbox }\n\
         event Say(value: String)\nevent Edit(id: Int, value: String)\n\
         fn edit(id: Int) -> TextAction { Edit(id) }\n\
         fn sent() -> Action { Edit(1, \"a\") }\n\
         fn main() {\n\
         \x20   println(\"{Say()} {edit(1)} {sent()} {[1, 2].map(|i| Edit(i))}\")\n\
         \x20   println(\"{edit(1) == Edit(1)} {edit(1) == edit(2)}\")\n\
         \x20   println(\"{input(\"a\", edit(1)) == input(\"a\", Edit(1))}\")\n\
         \x20   println(\"{checkbox(true, sent()) == checkbox(false, sent())}\")\n\
         }\n",
        "Say(_) Edit(1, _) Edit(1, \"a\") [Edit(1, _), Edit(2, _)]\ntrue false\ntrue\nfalse\n",
    );
    let with = |code: &str| {
        format!(
            "import web {{ button, input }}\nevent Two(a: String, b: String)\n\
             event Add(n: Int)\non Two(a, b) {{ }}\non Add(n) {{ }}\nfn main() {{\n    {code}\n}}\n"
        )
    };
    for (code, expected) in [
        (
            "let _b = input(\"x\", Add(1))",
            "expected `TextAction`, found `Action`",
        ),
        (
            "let _b = button(\"x\", Two(\"a\"))",
            "expected `Action`, found `TextAction`",
        ),
        (
            "let _b = input(\"x\", Add())",
            "expected `1 value`, found `0 values`",
        ),
        (
            "let _b = input(\"x\", Two())",
            "expected `2 values`, found `0 values`",
        ),
        (
            "let _b = input(\"x\", Two(1))",
            "expected `String`, found `Int`",
        ),
        ("Two(\"a\")", "write `emit Two(…)`"),
    ] {
        fails("check", &with(code), &[expected]);
    }
}

#[test]
fn wrong_actions_are_errors() {
    let with = |code: &str| {
        format!("import web {{ button }}\nevent Add(n: Int)\non Add(n) {{ }}\nfn main() {{\n    {code}\n}}\n")
    };
    for (code, expected) in [
        (
            "let _b = button(\"x\", Add(\"y\"))",
            "expected `Int`, found `String`",
        ),
        (
            "let _b = button(\"x\", Add())",
            "expected `1 value`, found `0 values`",
        ),
        (
            "let _b = button(\"x\", 5)",
            "expected `Action`, found `Int`",
        ),
        ("let _b: Int = Add(1)", "expected `Int`, found `Action`"),
        ("Add(1)", "write `emit Add(…)`"),
        ("if true { Add(1) }", "write `emit Add(…)`"),
    ] {
        fails("check", &with(code), &[expected]);
    }
    // Without the module nothing about events changes.
    fails(
        "check",
        "event Add(n: Int)\non Add(n) { }\nlet x = Add(1)\n",
        &["`Add` is not a function"],
    );
}

#[test]
fn what_could_run_code_is_refused() {
    let page = |code: &str| {
        format!("import web {{ text, element }}\nfn main() {{\n    let _e = {code}\n}}\n")
    };
    fails(
        "run",
        &page("element(\"script\", [])"),
        &["not allowed on a page: element `script`", "main.fl:3:"],
    );
    fails(
        "run",
        &page("text(\"a\").attribute(\"onclick\", \"x\")"),
        &[
            "not allowed on a page: attribute `onclick`",
            "Element.attribute",
        ],
    );
    // Nor can a program build an element around the check.
    fails(
        "check",
        &page("text(\"a\") with { tag: \"script\" }"),
        &["E033"],
    );
    fails("check", &page("allowed_element(\"script\")"), &["E001"]);
}

/// The names are there only after the import, and `page` is used only then.
#[test]
fn a_program_without_the_module_is_as_before() {
    let own = "struct Element { n: Int }\nstruct Action { n: Int }\n\
               fn text(n: Int) -> Element { Element { n: n } }\n\
               derived page = text(Action { n: 1 }.n)\n";
    let (status, _, err) = flux("check", own);
    assert_eq!(status, 0, "{err}");
    assert!(err.contains("unused binding `page`"), "{err}");
    let (_, _, err) = flux("check", "import web { text }\nderived page = text(\"a\")\n");
    assert_eq!(err, "");
}
