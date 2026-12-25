# Tools

## flux run

```bash
flux run                 # the entry in flux.toml
flux run app.fl          # a specific file
flux run app.fl -- a b   # arguments, read with args()
flux run --jit app.fl    # the experimental JIT
flux run --quiet app.fl  # no banner
```

A program with `fn main()` runs it and owns its output. Its exit status is what `main` returns (0 to 255), or 0 for a `main` without a result. A runtime error exits with status 1.

A file without `main` initializes and then prints its reactive values, which is handy for experiments.

## flux check

```bash
flux check app.fl
flux check --target cli app.fl
flux check --target web app.fl
```

Checks imports and types without running the program. It accepts `extern fn` declarations; `flux run` provides no host functions and cannot start a program that declares one.

`--target cli|web` selects the target. The default is `cli`. Each target has its part of the library. `web` has no `fs`, `process`, or `env` module. Its `io` module has no `args`, `read_line`, `read_stdin`, `read_file`, `write_file`, `append_file`, `file_exists`, `read_bytes`, or `write_bytes`.

Importing a module the target lacks is E034: "`fs` is not available on target `web`". Naming an unavailable function in an import is also E034. With `import io`, using such a function is E034 where it is used.

An unknown target is an error: "unknown target `mars`; the targets are `cli` and `web`". `flux build` and [`flux serve`](#flux-serve) use `web`.

## flux build

```bash
flux build --target web                  # the entry in flux.toml, into dist beside it
flux build --target web app.fl           # a specific file, into ./dist
flux build --target web app.fl --out site
```

Makes a web page of the program: a folder with `index.html`, `flux.js`, `flux_web.wasm`, and `app.flxc`, the compiled program. Any server that gives out files can host it. The program is compiled and checked but not run: its modules and `main` start when the page is opened.

It behaves there as under `flux run`. What it prints goes to the browser's console, and timers run while the page is open. A runtime error stops the program and is shown above the page. A program shows elements with the library module [`web`](#the-web-module).

A `style.css` beside the program is copied and linked. An `index.html` there is used in place of the usual one; it must contain `<script type="module" src="flux.js"></script>`. Files of these names in the folder are replaced, others stay. The program's own folder is refused.

A program that declares an `extern fn` or uses a part of the library the target lacks is an error. Events and callbacks nested in each other by thousands fill a browser's stack sooner than under `flux run`; that is the runtime error "call depth limit exceeded".

Pages run on `flux_web.wasm`, a file apart from `flux`. Build it with `scripts/build-web.sh` in Flux's sources, which puts it beside the `flux` built there. `FLUX_WEB_RUNTIME` names one elsewhere. It must come from the same sources as `flux`.

## flux serve

```bash
flux serve               # the entry in flux.toml
flux serve app.fl --port 3000
```

Shows the same page at `http://127.0.0.1:8000/`, to this computer only, and writes no files. The program is compiled again each time the page is loaded, so after a change reload it. Its errors are printed in the terminal. Browsers do not run a page like this from a file opened by itself, so use `flux serve` to look at one.

### The web module

```flux
import web { Element, column, row, heading, button }

event Add(amount: Int)

let mut count = 0

on Add(amount) {
    count = count + amount
}

derived page: Element = column([
    heading(1, "Count: {count}"),
    row([button("-", Add(-1)), button("+", Add(1))]),
])
```

The page is the value `page` of the main file. When it changes, only what differs changes in the browser. A program that imports `web` needs a `page: Element` to be built; one that does not only writes to the console.

| Name | What it makes |
| --- | --- |
| `text(value)` | text |
| `heading(level, value)` | a heading, from 1 to 6 |
| `column(children)`, `row(children)` | elements one under another, or side by side |
| `button(label, action)` | a button |
| `input(value, action)` | a field that shows `value` and sends its new text |
| `checkbox(checked, action)` | a box, checked or not |
| `link(label, url)`, `image(url, description)` | a link, a picture |
| `element(tag, children)` | any other element of HTML |
| `.class(name)`, `.attribute(name, value)` | the element with one more class, or with an attribute |
| `.on_click(action)` | the element, sending an event when pressed |
| `.on_input(action)` | the element, sending its text when it changes; for `textarea` and `select` |
| `.key(name)` | the element as a named row of a list: it stays itself when rows come, go, or move |

`Add(1)` is an `Action` here: the event is sent when the button is pressed. Write `emit Add(1)` to send it now. A component's action goes to the instance that made it, and does nothing once that instance is gone. If one element with an action is inside another, the inner one takes the press.

`input` and `.on_input` take a `TextAction`: an event without its last value, a `String`, which the field gives. `Edit(3)` is one for `event Edit(row: Int, value: String)`. A field always shows its `value`, and a box its `checked`: what the program does not take is undone. [Pages in the browser](./web.md) explains all of this with examples.

Text is always shown as text. The elements `script`, `style`, `iframe`, `object`, `embed`, `base`, `meta`, and `link`, and the attributes `on…` and `srcdoc`, are a runtime error. An address must be relative or start with `http:`, `https:`, or `mailto:` (`data:image/` works for pictures); any other is left out, with a warning in the console.

Under `flux run` and `flux test` a page is a value like any other, so tests can compare pages without a browser. In a browser it goes into the element with `id="page"` if your own `index.html` has one, and otherwise at the end of the document.

## flux explain

```bash
flux explain E001
flux explain e1
flux explain 1
```

Prints the code's section of the [error-code chapter](./error-codes.md). Each spelling above selects E001. An unknown code exits 1. After a compile error, Flux prints a command for the first error code that has a section.

## flux test

Any function named `test_*` with no parameters, in any `.fl` file under the project, is a test. It passes if it returns `Unit` or `true`, and fails on `false`, on any runtime error, or if its file does not compile. Each runs against a freshly initialized program.

```flux
import testing { assert, assert_eq }

fn add(a: Int, b: Int) -> Int {
    a + b
}

fn test_add() {
    assert_eq(add(1, 2), 3)
}

fn test_positive() {
    assert(add(1, 1) > 0)
}

fn test_as_a_bool() -> Bool {
    add(0, 0) == 0
}
```

```bash
flux test            # all tests
flux test add        # those whose file::name contains "add"
flux test --jit      # on the JIT
```

```text
test math_test.fl::test_add ... ok
test math_test.fl::test_as_a_bool ... ok
test math_test.fl::test_positive ... ok

test result: ok. 3 passed; 0 failed
```

The exit status is 1 if anything failed. `flux test` does not run timers.

## flux fmt

```bash
flux fmt app.fl          # print the formatted file
flux fmt app.fl --write  # rewrite it
flux fmt app.fl --check  # exit 1 if it would change
```

There are no options, so all Flux code looks the same. Number spellings such as `1_000` and `0xff` are kept.

An expression stays on one line when the line fits in 100 columns. Otherwise the outermost part that can be broken is, and then each part that still does not fit:

- An array, a tuple, the arguments of a call or `emit`, and the fields of a struct literal or `with` go one per line, with a comma after the last. A last argument that needs several lines itself, such as an array or a closure, starts on the line of the call: `column([`, `xs.map(|x| match x {`.
- A chain of two or more method calls gets a line for each call. After a list that is broken, the calls stay behind its closing brackets if they fit: `]).class("page")`.
- A `match` gets a line for each arm, and a value `if` a block for each branch.

```flux
import io { println }

struct Reading {
    place: String,
    degrees: Float
}

const readings = [
    Reading { place: "roof", degrees: 21.5 },
    Reading { place: "cellar", degrees: 11.0 }, // the coldest
    Reading { place: "kitchen", degrees: 23.25 },
]

fn main() {
    let warm = readings
        .filter(|reading| reading.degrees > 20.0)
        .map(|reading| "{reading.place}: {reading.degrees}")
        .join(", ")
    println(warm)
}
```

```output
roof: 21.5, kitchen: 23.25
```

Code that was broken by hand and fits on one line is joined again. Lines are not broken at operators, inside strings, or in the parameters of a function, so such a line can stay longer than 100 columns.

A value `if` chain with statements in any branch uses block layout throughout. A plain chain that fits stays on one line with `else if`; `else { if … }` becomes `else if …`. A one-statement arm written on the arm's line (`=> emit E()`, `=> n += 1`) stays there; a block arm stays a block, even with one statement; an empty block arm prints `{}`.

The formatter keeps `//` comments between statements, between the members of an `impl` or `live fn`, between the items of a list, and between the method calls of a chain: on their own line, at the end of a line, or before the closing bracket. Comments on their own lines are re-indented. A list or chain with a comment inside is always broken over lines.

A comment elsewhere in an expression, such as between the operands of `+` or the arms of a `match`, is still refused: "fmt cannot preserve a comment inside an expression yet; move it between statements or list items; the file was left unchanged".

## flux migrate

```bash
flux migrate app.fl          # print what would change
flux migrate app.fl --write  # rewrite it
flux migrate src --write     # every file in a directory
```

Rewrites older forms to the current syntax. It applies the replacement that each warning E026 names (`rfn` becomes `track fn`, `on Tick { n -> }` becomes `on Tick(n) { }`, `m.name` becomes `m::name`), and turns a `fn` that writes a source (E027) into an `act fn`.

It also adds `pub` to every field of every `pub struct`, preserving the visibility that all fields had before 0.4. Other structs and enum variants are left as they are. Run `flux migrate --write` to keep programs compiling as before, then remove `pub` where a field should be private.

It keeps comments and changes nothing else. Like the quick fixes in the editor, it is experimental.

## flux repl

An interactive shell. `:help` lists its commands. End of input (Ctrl-D, or the end of a piped script) ends the session.

`:emit Event v1 v2 …` fires an event with its values in declaration order, separated by spaces. A `"quoted string"` is one value:

```text
event Move(dx: Int, dy: Int)
:emit Move 1 2
event Label(text: String)
:emit Label "two words"
```

The number of values must match the declaration. Otherwise the command does nothing and reports, for example, "`Move` carries 2 values, but 1 was given: `:emit Move v v`". An undeclared event reports "unknown event `Nope`: declare it first, as `event Nope`".

A runtime error in a handler is printed, for example, "error: runtime error: integer division by zero in `on Go`". The session continues with the sources' values as they were when the error happened.

Each new source line compiles the whole session again. Sources keep their current values, copied by name when the type is the same, so adding a declaration does not reset them. A watch may run once more if a copied value differs from its initial value.

## Editors

**VS Code** has an extension in [`editors/vscode`](https://github.com/nimeview/Flux/tree/main/editors/vscode), with highlighting, snippets, run and test buttons, and everything the language server offers. Its README explains how to install it.

For other editors, `flux lsp-server` speaks the Language Server Protocol over standard input and output. It provides diagnostics, hover, completion with automatic imports, parameter hints, inlay type hints, go-to-definition, references, highlights, rename, formatting, document symbols, and a quick fix for missing imports. Point your editor's LSP client at it for `.fl` files:

```text
command: flux
args: ["lsp-server"]
filetypes: ["flux"]
```

## Build profiles

For working on Flux itself:

| Profile | Command | Use |
|---|---|---|
| `dev` | `cargo build` | everyday work and tests |
| `release` | `cargo build --release` | quick optimized builds |
| `dist` | `cargo build --profile dist -p flux_cli` | what you give to others; takes several minutes, gives a faster and smaller binary |

Compare timings only between builds of the same profile.
