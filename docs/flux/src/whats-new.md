# What changed in 0.7

Flux 0.7 brings programs to the browser. The language is that of 0.6, and programs that do not use the new parts run as before. The full list is in `CHANGELOG.md` at the root of the repository.

## Pages

A web page is a reactive value named `page`. Events change the data, and the browser shows what is different:

```flux
import web { Element, column, text, button }

event Add

let mut count = 0

on Add {
    count += 1
}

derived page: Element = column([text("Count: {count}"), button("Add one", Add())])
```

`flux serve counter.fl` shows it on your computer. `flux build --target web counter.fl` writes a folder for any server of files. There are texts, buttons, links, pictures, input fields, checkboxes, and any other element of HTML that cannot run code. [Pages in the browser](./web.md) explains them.

The names come from the new library module `web`. A program that does not import it is compiled as before. Pages are experimental: they may change in later versions.

## Programs without a page

`flux build` and `flux serve` also take a program that only prints: its output goes to the browser's console. It runs on the same virtual machine as `flux run`, so results, errors, and traces are the same. There are no files, processes, or `extern fn` in a browser.

## The formatter

`flux fmt` breaks an expression that does not fit in 100 columns: the items of a list go one per line, and so do the calls of a chain. Before, a page became one long line. Comments between the items are kept. See [`flux fmt`](./tools.md#flux-fmt).

## The editor

- Hovering over a function imported from another module shows its type.
- After a dot in an unfinished line, members are offered also in programs that import modules.

## Changed behavior

- `import web` means the library module. A file `web.fl` of your own is no longer found under that name; the compiler warns (E035). Rename the file.
- `flux fmt --check` can report files that 0.6 formatted, where a line is too long. Run `flux fmt --write` on them.
- Traces name a method with its type, as in `Point.length`.
- `flux wasm`, which always failed, is gone.
- If you use Flux's Rust crates on `wasm32`, the host must now provide the clocks and the output; the changelog has the details.

[What changed in 0.6](./whats-new-0.6.md) is still available.
