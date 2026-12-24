# Flux architecture

## Compiler pipeline

```
.fl  →  flux_syntax  →  flux_resolve  →  flux_hir  →  flux_types  →  flux_ir  →  flux_runtime
              │                │               │             │              │              │
           pest AST        import graph     scopes/HIR    mono+check     bytecode     graph + VM
              │                │               │             │              │              │
              └──────────────── flux_diagnostics (Span, miette E000–E036) ─────────────────┘
                                                                                       │
                                                                               flux_jit (--jit)
```

**`flux_driver`** is the single compile orchestrator used by CLI, LSP, REPL and tests:
parse → HIR → monomorphize → typecheck → resolve method calls → IR → executor, with optional IR cache validation (`<project>/.flux/cache/`).
`compile_file_with_host` supplies the runtime's `Host` for a program's `extern fn` declarations.

**Methods.** `x.m(args)` stays a field call in the HIR, because which `m` it is depends on the receiver's type. The type checker records, per call span, the function it resolved: a method of an `impl` (`trait_impls`) or a library function (`flux_std::methods::library_method`, given a hidden symbol in `HirProgram.builtin_ids`). `flux_types::resolve_method_calls` then rewrites each call to a direct call with the receiver first. A statement `place.m(…)` whose name could be a changing method is lowered as `place = place.m(…)` and recorded in `mut_call_sites`; it stores the result back only if the call resolved to a `mut self` method or a changing library method (`changing_calls`), and is otherwise just the call. Places (`p.x`, `xs[i].done`) are one `IrStmt::AssignPlace`, whose indices are evaluated once; the runtime updates them copy-on-write (`exec/place.rs`).

**IR cache contract.** The key is a SHA-256 over every resolved module's path and contents, so editing a dependency changes it. The file name is also scoped by `COMPILER_FINGERPRINT`, a hash `flux_driver/build.rs` computes over the sources of every crate that shapes the IR, so a rebuilt compiler never reads another build's entries. A blob holds magic, layout version, the fingerprint, a SHA-256 of the payload, and the payload. A wrong magic, version, fingerprint, or checksum, a truncated blob, a decode failure, or decoded IR that fails `flux_runtime::validate_program` all count as a miss: the entry is recompiled from source and overwritten. Write failures are ignored, because the freshly compiled IR is used either way. `--no-cache` neither reads nor writes entries. `flux_cli/tests/cache_recovery.rs` covers each case.

**`flux_cli`** wraps `flux_driver` for user-facing commands.

---

## Crate map

| Crate | Role | Key files |
|-------|------|-----------|
| `flux-syntax` | Pest parser + AST | `flux.pest`, `parser.rs`, `ast.rs` |
| `flux_hir` | HIR lowering, scopes, symbols | `lower.rs`, `nodes.rs`, `symbol.rs` |
| `flux_types` | Type inference, monomorphization, checking | `check.rs`, `mono.rs`, `types.rs`, `builtins.rs` |
| `flux_ir` | Stack-machine bytecode | `lower.rs`, `lib.rs` |
| `flux-runtime` | Reactive dependency graph + VM executor | `graph.rs`, `exec.rs`, `exec/live.rs`, `exec/timers.rs` |
| `flux_jit` | Cranelift JIT backend (numeric hot paths) | `compiler/`, `host.rs` |
| `flux_std` | Standard library builtins + I/O | `lib.rs`, `io.rs` |
| `flux_resolve` | Multi-file import resolution | `lib.rs` |
| `flux_fmt` | Source formatter (AST → source) | `lib.rs` |
| `flux_lsp` | LSP server (diagnostics, hover, completion, format, symbols, rename) | `server.rs`, `analysis.rs` |
| `flux_wasm` | WASM backend (stub) | `lib.rs` |
| `flux_diagnostics` | Spans, miette error types E000–E036 | `error.rs`, `lib.rs` |
| `flux_driver` | Unified compile pipeline + IR cache | `pipeline.rs`, `cache.rs`, `options.rs` |
| `flux_cli` | CLI binary, REPL, project init | `main.rs`, `repl.rs`, `manifest.rs` |

---

## Reactive model

Module-level bindings form a **dataflow graph**:

- **Source nodes** — writable bindings (`let mut count = 0`, `on Click { count = count + 1 }`)
- **Derived nodes** — read-only, recomputed when dependencies change (`let doubled = count * 2`)
- **Watch blocks** — side-effect code that reruns on dependency changes
- **Event handlers** — `on Event { ... }` triggered by `emit Event`
- **Function kinds** — a `track fn` (formerly `rfn`) is tracked like a derived value; an `act fn` may write sources and opens a batch when called

Writes settle in **batches**: the outermost `emit` or `act fn` call opens one, nested ones join it, and when it ends each derived value is brought up to date and each watch runs at most once. Reads are current: a write marks dependents dirty, and every global load brings its node up to date first, so a handler that writes a source and then reads a derived value sees the new value. A watch keeps the last values it saw (its memory, separate from derived caches) and runs only when one differs by `==` from what it remembers; `watch x(prev)` binds the remembered value.

The runtime (`flux-runtime`) keeps the graph in `graph.rs` and runs programs in `exec.rs`. Event dispatch and settling use node ids and reused buffers in `ReactiveState`, kept behind a `Box` so that it does not spread the fields calls use over more cache lines. A derived value with a conditional reads its dependencies as it runs (`tracking_scope`), so it depends only on the branch it took.

**The VM.** `flux_ir::flat` compiles a function into one array of 8-byte instructions over numbered registers, and `exec/flat.rs` runs it. A derived value, a handler, a watch, and each initialization statement is compiled the same way, after the functions in `FlatProgram::fns` (`Bodies` says where). Registers, names, and other operands are 8- or 16-bit numbers; `compile` returns `Refused` for code they cannot describe, which stops the program before it runs (`ExecutorError::TooLarge`). Long functions and array literals do fit: a conditional jump that goes too far goes through a plain one (`link`), and a long literal is built in pieces (`Op::Extend`). `exec/eval.rs` has what the loop leaves to the executor: calls that the JIT may take, the library, and its callbacks. Reactive instructions name a value by its index in `CompiledProgram::nodes`: for a module's value that is its graph node, for a component's member (`own`) its place in the receiver's instance. `flux_cli/tests/recorded` holds results that this VM and the tree-walking one it replaced agreed on; `flat_vm.rs` and `differential.rs` check them, and compare with the JIT. `exec/flat.rs` reads registers and code unchecked, so `flat::verify` must accept every function first; a new instruction needs a case there. `flat/moves.rs` turns the last read of a local into a move, so that a `mut` parameter is changed in place rather than copied; a new instruction must list its registers there too. Numbers are written to and copied between registers field by field (`put_int`, `put_copy`): building a value elsewhere and moving it whole stalls the processor and doubled the running time. With components, `moves.rs` is skipped and a parameter that is written is first kept in a local of its own, because a program can see when an instance's last holder goes. The nested IR stays: the JIT compiles from it, and `flat::compile` reads it.

**Components.** A `live fn` is compiled as a template of nodes, handlers, and watches. The runtime instantiates it on each call (`flux-runtime/src/exec/live.rs`). Each instance has its own member nodes, handlers, and watches. Instances live while a value holds them. Component code runs on the VM, with the same results under `--jit`.

**Timers and hosts.** `flux-runtime/src/exec/timers.rs` implements timers, the event loop, and the host API. `Host::function` provides an `extern fn`; `EventSender::send` queues an event from another thread. `run_event_loop` delivers queued events in order and runs due timers, each as one batch. `stopped`, `next_timer_in`, and `run_due_timers` let a host drive time itself.

Statements carry their source location in `StmtBlock.locs`, beside the statements rather than between them, because only a runtime error reads it. `SourceMap` turns a location into a path, line, and column.

---

## Test suite

`cargo test --workspace` exercises parser, HIR, type checker, IR, VM, JIT, CLI, LSP, and module resolution. `flux_cli/tests/programs.rs` checks 65 accepted and 20 rejected `.fl` fixtures; `flux_cli/tests/core_contract.rs` checks cross-stage type and symbol behavior. The integration suite also drives reactive sample applications and compares VM/JIT behavior.

---

## JIT backend (`flux_jit`)

VM remains the default executor. `flux run --jit` (or `FLUX_JIT=1` / `[run] jit = true` in `flux.toml`) enables Cranelift. Two compilers share the work while the first replaces the second.

**From bytecode (`flux_jit::native`).** It compiles `FlatFn`s to code that works on the VM's registers, with no conversion of values. `types.rs` finds which registers hold an `Int`, a `Float`, or a `Bool`, and which may own a value that must be released; those kinds are guesses from the instructions, so `emit.rs` checks each value it takes from memory. Numbers live in processor registers. A failed check, an overflow, an index out of range, or a call too deep writes them back and returns the number of the instruction not yet done; the VM goes on from there (`exec/native.rs`, `run_loop`) and reports the error if there is one. Nothing runs twice. At start only the analysis runs; a function is compiled, with those it calls, once it is hot. With `--jit` the VM loop runs in a mode (`run_loop::<COUNTING>`) that counts calls and turns of loops. A long loop goes on in a copy of its function that starts at that instruction (`Executor::hot_loop`); after a return to the VM it can be entered again. `native::hot_after(n)` changes the limit in tests. `types.rs` also follows structs from where they are built, so that `emit.rs` knows a field's place; it checks the struct's list of names. A change in place (`SetIndex`, `SetPlace`) first makes each array and struct on the way the only holder's, copying shared ones, and writes only after the last check. An instruction without machine code is done by the VM one at a time, but a function with one in a loop is not compiled; nor is an `act fn`. The VM runs a compiled function without a loop or call itself, since getting there and back costs more; compiled code calls it directly. A function that went back 1000 times stays on the VM. A new instruction works without a case here: the VM does it. One that writes a register other than `d` needs a case in `types::writes`. Where values lie in memory is measured at start (`flux_value::layout`); if that finds anything unexpected, nothing is compiled. `native::fail_every(n)` makes every `n`th check fail; `flux_cli/tests/native.rs` and `flat_vm.rs` use it to go back to the VM from everywhere.

**From the nested IR (`flux_jit::compiler`).** The older compiler, for what the first leaves:

| IR | JIT strategy |
|----|----------------|
| Numeric derived nodes | Native code; tag-aware int/float slots |
| Pure numeric `fn` | Compiled; params in host slot pairs |
| Numeric `watch`/`on` | Eligible bodies with `while`/`for` loops; bodies without a loop or that emit run on the VM |
| Conditional reading a reactive node | VM, which records the branch's dependencies (`dynamic_dependencies`) |
| String const, `+`, `==`, ordering, `to_string` | Tag 5 + intern pool; host calls |
| `match` on integers and user enums | Native, with bindings as Cranelift variables |
| Structs, closures, `Option`, `Result`, maps | VM: no tagged form (`vm_fallback` set) |

This older code has no observable effects until it succeeds, so when it fails the result is discarded and the VM runs that entry again, and everything after it (`vm_only`). This makes the error text and trace the VM's, and keeps a failed handler's earlier writes.

`flux run --jit --verbose` prints `JitStats` (compiled count, fallback reasons, node names). JIT engines are cached per-thread keyed by `(IR hash, JIT_CACHE_VERSION)`.

**Tagged-value heap lifetime.** The VM works with owned `Value`s and never touches the process-wide pools in `flux_value::heap`; only the JIT boundary does. Each exchange with compiled code (derived evaluation, function call, or `watch`/`on` run, including reading back the handler's slots) runs inside a `flux_value::heap_scope()`. When the outermost scope on a thread ends, the arrays and enums allocated in it are freed and its string references are released. Strings interned outside any scope, such as compile-time constants embedded in machine code, are pinned for the process lifetime. Scoped strings are reference-counted across threads, and ids are never reused, so a stale handle reads as missing rather than as another value. `flux_cli/tests/heap_lifetime.rs` checks that repeated events keep the pools flat, that results match the VM, and that concurrent executors stay correct.

---
