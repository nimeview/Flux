# What changed in 0.6

Flux 0.6 is about speed. The language and the library are those of 0.5: programs give the same results, errors, and traces, only sooner. The full list is in `CHANGELOG.md` at the root of the repository.

## Faster programs

Programs run on a new virtual machine. Values are half as large, maps find a key by its hash, and memory a program is done with is used again at once. Times in milliseconds for the programs of the comparison study, on one computer:

| Program | 0.5 | 0.6 | 0.6 with `--jit` |
|---|---|---|---|
| fib | 955 | 108 | 39 |
| spectral-norm | 2346 | 289 | 69 |
| nbody | 7064 | 756 | 132 |
| fannkuch | 7271 | 531 | 141 |
| binary-trees | 31503 | 4071 | 2035 |
| maps | 351 | 91 | 91 |
| strings | 244 | 91 | 91 |

Reactive programs gain too. The study's four scenarios, which send many events through derived values, handlers, and watches, take 1.6 to 3.8 times less time. Checking a program takes as long as before.

## The JIT

`flux run --jit` is still experimental and has to be asked for, but it is a different compiler. It starts when code has run for long, also in the middle of a loop, so short programs do not wait for it. Besides numbers it compiles arrays, structs, enums, `Option`, and `Result`, in functions, handlers, watches, and derived values. Most string and map work gains nothing from it and stays on the virtual machine.

In 0.5, `--jit` could make a program slower, reactive ones above all. None of the programs above does noticeably worse with it now. `flux run --jit --verbose` shows what was compiled.

## Changed behavior

- A function with a `mut` parameter whose last line calls a component's method (`c.bump(2)`) no longer stops with an internal error.
- Two kinds of extreme code are refused before the program starts: more than 255 values passed at once to an event, a component, or a function held in a value, and a function that assigns more than 256 different parts of values, such as fields. See the limits in `SPEC.md`.
- The Rust API for embedding Flux changed in several places; the changelog lists them.

[What changed in 0.5](./whats-new-0.5.md) is still available.
