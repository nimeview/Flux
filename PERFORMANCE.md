# Flux performance

Optimizations must improve measured workloads without changing semantics
(the VM is the reference; the JIT must match it or fall back).

## Reproducing

```bash
cargo bench -p flux_cli --bench workloads
```

The workloads live in `flux_cli/benches/workloads/`. Pure ones define
`fn run() -> Int`, which is timed on an already-initialized executor, so
compilation is excluded. Criterion keeps per-run results in
`target/criterion/` for before/after comparisons.

| Workload | Exercises |
|----------|-----------|
| `compute_loop` | `while`, integer arithmetic, locals (200k iterations) |
| `recursion` | function calls (`fib(20)`) |
| `strings` | concatenation, `str_split`, `to_string` (2,000 lines) |
| `collections` | `range`, `map`/`filter`/`reduce` with closures (20k elements) |
| `structs_match` | `push` of enum/struct values, `match`, `get` (3,000 elements) |
| `enum_match` | `match` on integers and on a user enum with payloads, in a loop (100k iterations) |
| `reactive_events_1000` | 1,000 events through a source and 5 derived values |
| `components_1000` | Make 1,000 component instances, then 10 global events that change every instance and a derived sum over them |
| `derived_graph_300` | 300 derived values, each reading two earlier ones, with 100 events |
| `timers_1000` | 1,000 timer firings through the event loop |
| `compile_inventory_totals` | parse → HIR → types → IR of `examples/general/inventory_totals.fl` |

## Baseline (2026-11-01)

Intel Core i9-9880H, macOS, release build; median of 10 samples.

| Workload | VM | JIT |
|----------|----|-----|
| compute_loop | 307 ms | 315 ms |
| recursion | 89 ms | 92 ms |
| strings | 34 ms | 37 ms |
| collections | 114 ms | 23 ms |
| structs_match | **26.6 s** | **29.4 s** |
| reactive_events_1000 | 7.5 ms | 9.0 ms |
| compile_inventory_totals | 1.0 ms | 1.2 ms |

Outside `collections`, the JIT is no faster than the VM: these workloads mostly fall back to it.

## After copy-on-write arrays (2026-11-01)

Same machine with Turbo Boost **off**, so the absolute numbers are not comparable with the baseline table. The "before" column is the baseline commit re-measured under the same conditions.

| Workload | VM before | VM after | JIT before | JIT after |
|----------|-----------|----------|------------|-----------|
| compute_loop | 485 ms | 491 ms | 489 ms | 485 ms |
| recursion | 137 ms | 133 ms | 141 ms | 138 ms |
| strings | 54 ms | 52 ms | 51 ms | 54 ms |
| collections | 157 ms | 149 ms | 31 ms | 22 ms |
| structs_match | ≈26.6 s¹ | **124 ms** | ≈29.4 s¹ | **130 ms** |
| reactive_events_1000 | 15.1 ms | 14.9 ms | 17.0 ms | 17.0 ms |
| compile_inventory_totals | 1.96 ms | 2.00 ms | 2.00 ms | 1.92 ms |

¹ Baseline table (turbo on); not re-run because one sample takes minutes. The workloads that didn't change stay within noise (±4%).

Building with `push` and then scanning with `get`/`len` now scales linearly: 100,000 elements take 2.0 s and 200,000 take 3.9 s, end to end with `flux run`.

## VM hot path and JIT coverage (2026-11-01)

Turbo Boost off, as in the previous table.

| Workload | VM before | VM after | JIT before | JIT after |
|----------|-----------|----------|------------|-----------|
| compute_loop | 491 ms | 235 ms | 485 ms | **2.2 ms** |
| recursion | 133 ms | 36 ms | 138 ms | **0.20 ms** |
| strings | 52 ms | 47 ms | 54 ms | 46 ms |
| collections | 149 ms | 54 ms | 22 ms | 22 ms |
| structs_match | 124 ms | 86 ms | 130 ms | 91 ms |
| reactive_events_1000 | 14.9 ms | 13.6 ms | 17.0 ms | 17.3 ms |
| compile_inventory_totals | 2.0 ms | 2.1 ms | 1.9 ms | 2.0 ms |

What changed in the VM (found by sampling `compute_loop` with `sample`):
- Every user call cloned the whole `CompiledFunction`, IR body included. Functions are now held in an `Arc`.
- Malloc and free took about 30% of the time. Operand stacks are now reused from a pool. An assignment overwrites the existing local in place instead of cloning its `String` key. Call arguments are taken with `split_off`, with no `format!` per argument.
- Hashing took about 16% of the time. Locals use `FxHashMap`, since their keys are compiler-generated. `Load` looks up a local once, and it skips dependency tracking for locals, which are never reactive dependencies.
- `Int64 op Int64` and `Int64` comparison have a direct path; other widths still widen to `i128`. Results and errors are the same: overflow, `MIN / -1`, and division by zero.

What changed in the JIT. Before, loops and calls inside functions fell back to the VM or were compiled incorrectly:
- Locals were plain SSA values. A loop header never saw the body's reassignment, so `while i < n { i = i + 1 }` **hung**. Locals are now Cranelift `Variable`s.
- `return` fell through to the next statement: `if x > 0 { return 1 }; 2` gave `2`. It now returns.
- An `on` handler with a payload that made a call wrote past the slot buffer, which **segfaulted**, and passed arguments to the wrong slot. Parameters are now copied into locals on entry, and calls reuse the slots.
- Function bodies may call earlier JIT functions and themselves, so `fib` compiles.

The tests in `flux_cli/tests/jit.rs` (`jit_parity_locals_reassigned_in_loops_and_branches`, `jit_parity_calls_recursion_and_early_return`, `jit_parity_call_does_not_clobber_handler_param`) cover these cases. Errors inside compiled loops (overflow, division by zero) match the VM.

Remaining: the VM still resolves locals by name, about 1.2 µs per `compute_loop` iteration. Slot-indexed locals would be the next VM step. `Value` is 72 bytes because of `UserStruct`/`UserEnum`. JIT event handling is about 25% slower than the VM in `reactive_events_1000`.

## `match` in the JIT (2026-11-01)

Turbo Boost off. A/B against the previous commit (7e9b2f9) in a temporary worktree, same session.

| Workload | JIT before | JIT after |
|----------|-----------|-----------|
| enum_match (new) | 1.748 s (fell back to the VM) | **0.315 s** |
| collections | 22.2 ms | 23.0 ms |
| reactive_events_1000 | 17.1 ms | 17.5 ms |

All other workloads, VM and JIT, stayed within noise (±4%). VM `enum_match`: 1.57 s before and after.

- `BindLocal`, `EnumTagEq`/`VariantTagEq`, and `VariantPayloadGet` for tuple variants are now JIT-eligible. Their old exclusion predates locals becoming Cranelift variables, which scope a binding to its branch. Struct-variant fields stay on the VM.
- Correctness fix in the same change: structs, `Option`, and `Result` have no tagged form, and compiled code received them as `()` (`pass(Some(3))` returned `()`). The runtime now runs an entry on the VM when an argument, event payload, or reactive node it reads has no tagged form. `collections` and `reactive_events` pay about 3% for that check, which is folded into building the slot buffer.
- The differential test now has `match` at normal frequency and a user enum. All 141 programs that produce a value are compiled natively (before: 105 of 152).

## Event propagation (2026-11-02)

Turbo Boost off. A/B against 2535202 in a temporary worktree, same session.

| Workload | VM before | VM after | JIT before | JIT after |
|----------|-----------|----------|------------|-----------|
| reactive_events_1000 | 12.19 ms | **9.91 ms** | 14.83 ms | **10.69 ms** |
| collections | 51.6 ms | 51.6 ms | 21.2 ms | **16.2 ms** |
| structs_match | 77.3 ms | 77.0 ms | 78.4 ms | 74.9 ms |

All other workloads stayed within noise.

- VM: recomputing a derived value cloned the node's whole IR (`Vec<Inst>` with its strings) on every recomputation. Node code is now shared (`Executor::node_code: Vec<Arc<[Inst]>>`).
- JIT: every entry (a derived value, a call, a handler) converted every reactive node into the slot buffer, then grew the buffer: about O(nodes²) per event. It now fills only the nodes the entry reads or assigns (`JitEngine::reads`), reuses one buffer for calls and derived values, and builds the emit table only when the handler emitted something.
- Correctness fixes found while profiling (tests in `flux_cli/tests/jit.rs`):
  - `emit` from a JIT-compiled function was lost (only handlers drained the queue). Such functions now run on the VM (`emits_events`).
  - An assignment to a source inside `if`/`while`/`for` in a JIT handler or watch was lost (only top-level assignments were read back). Those bodies now run on the VM (`conditional_source_assignment`).
  - Handlers and watches that are not eligible now report a reason.

The JIT remains slightly slower than the VM on `reactive_events`. There, each derived value is a single operation, and entering compiled code costs more than that operation.

## 32-byte `Value` (2026-11-02)

Turbo Boost off. A/B against 497e8e4 in a temporary worktree, same session.

| Workload | VM before | VM after | JIT before | JIT after |
|----------|-----------|----------|------------|-----------|
| compute_loop | 241 ms | **110 ms** | 2.21 ms | 2.25 ms |
| recursion | 36.9 ms | **27.9 ms** | 245 µs | 242 µs |
| strings | 32.1 ms | **25.3 ms** | 28.3 ms | **25.7 ms** |
| collections | 54.6 ms | **38.3 ms** | 17.8 ms | 15.8 ms |
| structs_match | 83.8 ms | 83.8 ms | 83.1 ms | 85.6 ms |
| enum_match | 1.58 s | **1.36 s** | 296 ms | 297 ms |
| reactive_events_1000 | 11.0 ms | 9.6 ms | 12.2 ms | 11.5 ms |
| compile_inventory_totals | 2.10 ms | 2.14 ms | 2.15 ms | 2.30 ms¹ |

¹ The confidence intervals overlap (2.03–2.25 vs 2.15–2.52 ms). Compilation does not move `Value`s.

The `sample` profiler showed the VM loop's hottest instruction was `rep movsq`. Each operand push and pop moved a 72-byte `Value`, and at that size the move compiles to a block copy, which is slow to start on this Intel CPU. The size came from the inline variants: a struct's `HashMap` and an enum's two `String`s. Both are now boxed (`Value::UserStruct(Box<StructValue>)`, `Value::UserEnum(Box<EnumValue>)`; an enum payload sits inside the same box). `Value` is now 32 bytes, its largest variant being `String`, and a test keeps it that way. Two other changes:
- Integer (`Int64`) arithmetic and comparisons on the operand stack are computed in place. They use the same `flux_value::binary_i64` as before, so results and errors are unchanged.
- Tried and rejected: replacing the hashed locals map with a linear-scan vector made no measurable difference (21.5 s vs 21.4 s on a 20M-iteration loop), so locals stay hashed.

## Lazy stack-pop context (2026-11-02)

Turbo Boost off. A/B against the 32-byte `Value` tree in a temporary worktree, same session.

| Workload | VM before | VM after | JIT before | JIT after |
|----------|-----------|----------|------------|-----------|
| enum_match | 1.31 s | **958 ms** | 255 ms | 263 ms |
| structs_match | 83.4 ms | **66.9 ms** | 86.4 ms | **67.8 ms** |
| recursion | 27.3 ms | **24.9 ms** | 243 µs | 236 µs |
| strings | 25.2 ms | 23.6 ms | 25.2 ms | 23.1 ms |
| collections | 38.3 ms | 36.4 ms | 15.4 ms | 14.8 ms |
| reactive_events_1000 | 9.3 ms | 8.7 ms | 11.3 ms | 10.3 ms |
| compute_loop | 109 ms | 110 ms | 2.21 ms | 2.23 ms |
| compile_inventory_totals | 2.12 ms | 2.15 ms | 2.26 ms | 2.26 ms² |

² Re-run alternating base and new twice. The sequential run showed +20%, which was thermal drift late in the run.

Several instructions passed an error-message context to `stack_pop` as `&format!(...)`: `BindLocal`, `VariantTagEq`, `EnumTagEq`, `FieldGet`, struct construction, `MakeArray`, and `Cast`. The message was allocated on every execution even though it is used only on stack underflow (an internal invariant). These sites now pass a closure (`stack_pop_with` / `stack_pop_opt_with`), so the message is built only when underflow actually happens. The JIT columns move because the JIT falls back to the VM for those parts.

## Shared structs and enums (2026-11-02)

Turbo Boost off. A/B against the lazy-context tree (structs and enums boxed) in a temporary worktree, same session.

| Workload | VM before | VM after | JIT before | JIT after |
|----------|-----------|----------|------------|-----------|
| structs_match | 67.8 ms | **23.1 ms** | 68.2 ms | **24.1 ms** |
| enum_match | 944 ms | **640 ms** | 301 ms | 298 ms |

All other workloads stayed within noise (±5%).

`sample` on enum_match showed most of the time in `malloc`/`free`. Every read of a local that held an enum (`step(op, acc)`) cloned its box and both name strings. Structs and enums never change after they are built, so they are now shared like arrays: `Value::UserStruct(Arc<StructValue>)` and `Value::UserEnum(Arc<EnumValue>)`. A copy now only bumps a reference count.

## Reused locals maps (2026-11-02)

Turbo Boost off. A/B against the shared-structs tree in a temporary worktree, same session.

| Workload | VM before | VM after | JIT before | JIT after |
|----------|-----------|----------|------------|-----------|
| recursion | 25.9 ms | **19.4 ms** | 242 µs | 235 µs |
| collections | 37.9 ms | **28.2 ms** | 15.4 ms | 14.5 ms |
| enum_match | 630 ms | **530 ms** | 299 ms | 298 ms |
| structs_match | 22.9 ms | **19.4 ms** | 23.7 ms | **20.3 ms** |
| strings | 24.9 ms | 23.1 ms | 25.5 ms | 22.7 ms |
| compute_loop | 103 ms | 101 ms | 2.21 ms | 2.22 ms |
| reactive_events_1000 | 10.0 ms | 9.6 ms | 11.7 ms | 11.6 ms³ |
| compile_inventory_totals | 2.20 ms | 2.22 ms | 2.21 ms | 2.32 ms³ |

³ Re-run alternating base and new twice; the medians are shown. Compilation does not use the changed code. The JIT row's +4% is unexplained and probably reflects code layout.

Before this change, each interpreted call allocated a locals hash table and freed it on return, and every `let`, `for` variable, and pattern binding allocated a fresh key string, even when the name was already bound (a `let` in a loop body). Calls now reuse cleared maps from a pool (`Executor::locals_pool`, which keeps at most 64 maps). `Locals::bind` allocates a key only for a new name.

Second step, A/B against the first step:

| Workload | VM before | VM after | JIT before | JIT after |
|----------|-----------|----------|------------|-----------|
| recursion | 20.8 ms | **14.4 ms** | 241 µs | 237 µs |
| collections | 25.4 ms | **18.2 ms** | 13.6 ms | 13.8 ms |
| structs_match | 18.1 ms | **15.2 ms** | 18.2 ms | **16.1 ms** |
| enum_match | 493 ms | **377 ms** | 256 ms | 259 ms |

All other workloads stayed within noise.

After the first step, half of enum_match's time was still in `malloc`. Clearing a map freed its keys (the parameter names and the `Add(n)` pattern bindings), and the next call allocated them again. A reused map now keeps its keys and only unbinds the values (`Locals` maps a name to `Option<Value>`, and a key without a value behaves like a missing one). A map with more than 32 keys is cleared instead, so unbinding stays cheap. Rejected alternative: one pool per function, keyed by the function's address. It cost two hash lookups per call and made collections JIT 5% slower, confirmed on alternating re-runs. Test: `reused_call_locals_do_not_leak_between_calls`.

## JIT enum lookups; structs stay on the VM (2026-11-02)

Turbo Boost off. A/B in a temporary worktree, same session.

| Workload | JIT before | JIT after |
|----------|------------|-----------|
| enum_match | 256 ms | **134 ms** |

All other workloads stayed within noise. The ones that looked slower late in the sequential run (collections, reactive_events, compile JIT) matched on two alternating re-runs.

Compiled `match` on an enum called the host per arm (`flux_jit_enum_variant_eq`) and per payload (`flux_jit_enum_payload_get`). Each call locked the heap mutex twice and copied the enum's two name strings plus the variant name being compared. `flux_value::enum_variant_is` and `enum_payload` now take one lock and copy nothing.

**Tried and rejected: compiling structs in the JIT.** Struct support was implemented and passed the parity tests: a `TAG_STRUCT` heap record, struct construction and field reads through the host, and struct-variant patterns. It was nevertheless slower on `structs_match`: JIT 16.1 → 22.4 ms, and still 18.5 ms after the lookup fix above, against 15.9 ms on the VM path. On every call into compiled code the struct (and the enum around it) had to be copied into heap-pool records under the mutex, field names included, and every field read was another locked host call. The interpreter now reads an `Arc`-shared struct directly, which costs less than that round trip. So code that uses structs keeps running on the VM under `--jit`. Making the JIT faster for structs needs a different value representation in compiled code: handles that point at the shared `Value` instead of copies in the mutex-guarded pools. `jit_parity_structs_and_struct_variant_fields` checks VM and JIT results on that fallback path.

## Slot locals (2026-11-02)

Turbo Boost off. A/B against 25dd765 in a temporary worktree, same session.

| Workload | VM before | VM after | JIT before | JIT after |
|----------|-----------|----------|------------|-----------|
| compute_loop | 101 ms | **64 ms** | 2.20 ms | 2.21 ms |
| enum_match | 387 ms | **298 ms** | 135 ms | 138 ms |
| structs_match | 15.3 ms | **12.9 ms** | 16.5 ms | **13.8 ms** |
| recursion | 15.2 ms | **13.2 ms** | 239 µs | 242 µs |
| collections | 18.1 ms | **16.1 ms** | 14.0 ms | 15.1 ms⁴ |
| strings | 23.1 ms | 22.0 ms | 22.8 ms | 22.5 ms |
| reactive_events_1000 | 8.9 ms | 8.6 ms | 10.5 ms | 10.1 ms |
| compile_inventory_totals | 1.96 ms | 1.94 ms | 2.02 ms | 1.98 ms |

⁴ Confirmed on two alternating re-runs (+8%), with the same functions compiled. On the same program at 2,000,000 elements (`flux run --jit`, two runs each), the new build is faster: 1.42 s vs 1.50 s. So the gap is a fixed cost or code layout, not a per-element one.

Locals used to be keyed by name: every `Load`, `let`, and assignment hashed the name and compared strings. The new pass `flux_ir::resolve_locals` gives each body (function, `on`, `watch`, derived expression, module init) a frame. Parameters take slots `0..n`, and every other name the body binds gets the next slot. Local reads become `Inst::LoadLocal { slot, name }` (and `TakeLocal`), and `let`, `for`, `BindLocal`, and assignments carry their slot. The VM frame is a `Vec<Option<Value>>`.

Behavior is unchanged by construction: a slot is unbound until its binding runs, and an unbound slot reads `name` as a global, exactly as a missed name lookup did. An assignment to a reactive source has no slot and still goes by name, because the VM checked sources first. The pass runs at the end of lowering and again in `Executor::with_mode`, and it is idempotent, so hand-built IR works too. Cached IR is invalidated automatically, because the compiler fingerprint hashes `flux_ir`. The JIT treats the slot forms like their name forms. Tests: `flux_ir/tests/resolve.rs`, plus the existing VM/JIT parity and differential suites.

## Compile time on large programs (2026-11-02)

Turbo Boost off. `flux check` on a generated file of N one-line functions; `flux run` measured with `--no-cache`.

| Program | Before | After |
|---------|--------|-------|
| 2,000 functions, `check` | 5.6 s | **0.12 s** |
| 5,000 functions, `check` | over 25 s | **0.19 s** |
| 5,000 functions, `run --vm` | 11.5 s | under 1 s |
| 20,000 functions, `check` | not measured | **0.82 s** |

Three things grew with the square of the program's size:
- The checker cloned the whole symbol table for every function, block, and arm. `Scope` now shares the program's symbols and copies only the locals.
- The VM's `validate_program` cloned every allowed name for every expression. `Allowed` shares them in the same way.
- `flux run` rendered every warning, and each rendering read the file again: 20,000 unused bindings took 23 s. At most 50 diagnostics of a kind are shown now, followed by `... and N more warnings`.

Two more, fixed the same way: JIT compilation copied a set of function names per function (5,000 functions took 10 s), and `flux lsp` searched the file for the line of every diagnostic (20,000 warnings took 14 s); `LineIndex` finds it by binary search.

Memory over long runs, peak RSS for 20,000 and 200,000 events, with strings, arrays, enums, structs, and maps:

| Engine | 20,000 | 200,000 |
|--------|--------|---------|
| VM | 3.5 MB | 3.5 MB |
| JIT | 5.3 MB | 5.3 MB |

Memory does not grow with run length, and time grows linearly.

## Reactive events and interpolation (2026-11-02)

Intel Core i9-9880H, macOS, Turbo Boost off, so compare only within this table. Alternating runs of `cargo bench -p flux_cli --bench workloads` on the previous commit and this code; the range covers those runs. The last three rows are whole programs timed with `flux run`; the last one is 5,000,000 loop iterations with an interpolating call every 1,000.

| Workload | Before | After |
|----------|--------|-------|
| reactive_events_1000, VM | 8.6–9.6 ms | 1.8 ms |
| reactive_events_1000, JIT | 9.7–11.0 ms | 3.2 ms |
| 1,000,000 events, 2 derived `if`, VM | 8.0 s | 2.6 s |
| 1,000,000 events, 2 derived `if`, JIT | 10.0 s | 3.6 s |
| numeric loop with interpolation, JIT | 2.05 s | 0.15 s |

- An event copied the handler's IR, cloned names into string sets, and hashed them. Event dispatch and settling now use node ids, shared bodies, and reused buffers.
- `to_string` runs natively, so a function that interpolates no longer falls back as a whole. Functions that print still run on the VM.
- A derived value whose `if` or `match` branch reads a reactive node runs on the VM (`dynamic_dependencies`). The JIT treated every branch as a dependency, so a write to an untaken branch reran the value too early.

The new tables first slowed `recursion` by 4–5% and `collections` by 6–7%, with no change to those paths: `Executor` had grown. Moving them behind one `Box` restored both. `compute_loop` on the VM stays about 2% slower (62.4 → 63.7–66.5 ms). Peak RSS is flat from 200,000 to 1,000,000 events (VM 3.1 → 3.2 MB, JIT 4.7 → 4.8 MB).

A compiled handler is still slower than the VM on these events, because each call fills its slot buffer through name lookups. The JIT pays off in compute-heavy code, not in small handlers.

## Release and dist builds (2026-11-03)

`cargo build --profile dist -p flux_cli` builds `target/dist/flux` with `lto = "fat"` and `codegen-units = 1`, for distribution and final measurements. Everyday work uses `--release`, which has 16 codegen units and no LTO, so unrelated edits can move its interpreter timings by several percent through code layout.

Same code, same session, one run each of the workloads repeated until they take about 2 s, Turbo Boost off:

| | release | dist |
|--|---------|------|
| Clean build | not timed | 9 min 50 s |
| Binary | 13.1 MB | 10.6 MB |
| compute_loop | 1.98 s | 1.88 s |
| enum_match | 2.08 s | 1.98 s |
| recursion | 2.12 s | 2.12 s |

Compare timings only between builds of the same profile.

## 0.2 against 0.1 (2026-11-24)

Intel Core i9-9880H, macOS, release build. `cargo bench -p flux_cli --bench workloads` on v0.1.0 (`d26fd24`, built in a separate worktree) and on 0.2, run alternately in one session; the table gives the second, quieter round. The workloads are the same, except that `reactive_events` writes its handler `on Tick(n) { }` in 0.2 (the 0.1 form still runs, with a warning).

| Workload | 0.1 VM | 0.2 VM | 0.1 JIT | 0.2 JIT |
|----------|--------|--------|---------|---------|
| compute_loop | 68.9 ms | 63.0 ms | 2.39 ms | 2.29 ms |
| recursion | 14.2 ms | 14.0 ms | 261 µs | 246 µs |
| strings | 21.3 ms | 20.7 ms | 21.1 ms | 20.2 ms |
| collections | 16.6 ms | 16.9 ms | 14.5 ms | 15.7 ms |
| structs_match | 13.2 ms | 13.4 ms | 14.4 ms | 14.4 ms |
| enum_match | 307 ms | 298 ms | 136 ms | 137 ms |
| reactive_events_1000 | 1.89 ms | 1.86 ms | 3.33 ms | 3.19 ms |
| compile_inventory_totals | 1.20–1.24 ms | 1.35–1.49 ms | | |

Running programs is as fast as in 0.1 or faster, although reads are now always current and changes settle in batches. `collections` on the JIT (+8%) is the largest slowdown, within the spread of the first round (17.4 ms against 18.8 ms, in 0.2's favor).

Compiling is 12–20% slower. Timing each stage of `examples/general/inventory_totals.fl` (3,000 runs, alternating builds) located it:

| Stage | 0.1 | 0.2 |
|-------|-----|-----|
| parse | 697 µs | 791 µs |
| HIR | 174 µs | 201 µs |
| type checking | 211 µs | 229 µs |
| IR | 65 µs | 66 µs |

- HIR lowering first took 88% longer (143 against 268 µs in an earlier pair of runs): it gave every library method's function a hidden symbol, about a hundred, on every compile, and dropped them again. Symbols are now created only for method names the program uses (`SymbolTable::note_member`), which brings HIR to +15%.
- Parsing is 14% slower, spread over the grammar's new forms (paths, tuples, trailing commas) with no single hot spot; it is left as is.
- In absolute terms a compile of this 46-line program takes about 1.3 ms.

## 0.3 against 0.2 (2026-11-26)

Intel Core i9-9880H, macOS, release build. `cargo bench -p flux_cli --bench workloads` on v0.2.1 (`c85004f`, built in a separate worktree) and on 0.3, run alternately in one session; the table gives the second round, with the first in parentheses where they differ by more than 3%. The workloads are the same.

| Workload | 0.2 VM | 0.3 VM | 0.2 JIT | 0.3 JIT |
|----------|--------|--------|---------|---------|
| compute_loop | 36.1 ms | 35.6 ms | 1.28 ms | 1.32 ms (1.26) |
| recursion | 7.94 ms | 8.22 ms | 138 µs | 145 µs (138) |
| strings | 12.1 ms (11.6) | 11.5 ms | 12.1 ms (11.4) | 12.1 ms |
| collections | 9.87 ms (9.47) | 10.6 ms (10.2) | 9.33 ms (8.74) | 9.86 ms (9.98) |
| structs_match | 8.03 ms (8.41) | 8.08 ms | 8.70 ms (8.25) | 8.52 ms |
| enum_match | 186 ms | 185 ms (190) | 79.5 ms | 79.9 ms |
| reactive_events_1000 | 1.11 ms | 1.15 ms | 1.90 ms (2.05) | 1.93 ms |
| compile_inventory_totals | 0.98 ms (0.95) | 1.01 ms (1.00) | 1.01 ms (0.97) | 1.08 ms (1.06) |

Running programs is as fast as in 0.2, within the spread between rounds, with one exception: `collections` is 7% slower on the VM in both rounds (6–14% on the JIT). The most likely cause, not yet confirmed by a profile: since 0.3, `map`, `filter`, and `reduce` stop at the first failing callback instead of calling it on the remaining elements (see the 0.3.0 changelog), which adds a check after each call, and the workload calls a closure for each of its 20,000 elements three times. That behavior is a fix and is kept.

Compiling is 3–8% slower: type names are resolved per module, and generic types, bounds, and generic impls add work to type checking and specialization even for a program that uses none of them. A compile of the 46-line `inventory_totals.fl` takes about 1 ms.

## 0.4 against 0.3 (2026-11-27)

Intel Core i9-9880H, macOS, release build. The machine was under heavy outside load. Wall-clock times, including Criterion's, varied by ±10% between runs. Comparisons use retired instructions from `/usr/bin/time -l` on macOS, which other load hardly changes. Cycles were a cross-check. The v0.3.1 and 0.4 binaries ran alternately, taking the best of 2–7 runs. Each workload's `fn run()` was called in a loop from `main`.

Compile stages were counted in-process with the new tool `cargo run --release -p flux_driver --example compile_stages -- FILE [TIMES]`. It reports instructions per stage on macOS. `compile_repeat` counted whole compiles.

Instruction changes from 0.3.1 to 0.4; negative means fewer:

| Workload | VM | JIT |
|----------|----|-----|
| compute_loop | -0.1% | +0.2% |
| recursion | -15.8% | +0.4% |
| strings | -5.1% | -4.3% |
| collections | -21.0% | -20.1% |
| structs_match | -1.6% | -1.3% |
| enum_match | -4.3% | +0.3% |
| reactive events (400,000 events through a source and 5 derived values) | -8.1% | -37.3% |

Compiling `inventory_totals.fl` went from 6.08M to 6.20M instructions (+2.1%). Compiling `programs/demo/showcase.fl` went from 12.82M to 12.97M (+1.2%).

Before the fixes, the 0.4 work had made events 28–40% slower, collections and recursion 10–18% slower, JIT `enum_match` 16% slower, and `compute_loop` 5% slower. Compiling was 5–14% slower. What was found and fixed:

- Each source write built a debug message string, even in release builds. Each handler run built the event's display name.
- Library calls (`len`, `push`, …) scanned about 85 names. They now use a `match`; a user function is still found after them. This also made user calls and closures faster than in 0.3, as seen in `recursion` and `collections`.
- Checks needed only by components now run only in programs with a `live fn`. They check for a value reading itself while computed, a binding read before it is set, an instance holding itself, and nested value depth for stack growth.
- The executor's new timer and host fields made fields used by calls span more cache lines. The timer and host fields are now boxed. `Value::clone` copies numbers, characters, and Booleans inline.
- The dropped-instance mailbox is checked through an atomic flag instead of a lock per batch.
- The IR cycle check copied every node with its code. Lookups added for components, `mut` parameters, and targets ran for every identifier and call even when unused. These added compile costs were removed.
- The grammar's four new levels for `|`, `^`, `&`, and shifts cost every expression four rules. They now share the `+`/`-` rule, with precedence applied by the parser. Precedence is unchanged: `+ -`, then shifts, `&`, `^`, `|`, from highest to lowest. A call argument no longer adds a rule level.

With `--jit`, an event handler or `watch` whose body has no loop now runs on the VM. Copying values into compiled slots and back cost more than the code itself. An event took about 20,000 instructions compiled and 12,000 interpreted. Eligible bodies with a `while` or `for` loop still run compiled. Results are the same either way; the VM is the reference.

The new benchmarks run with `cargo bench -p flux_cli --bench workloads`. `components_1000` makes 1,000 instances, then sends 10 global events that change every instance and a derived sum over them. `derived_graph_300` has 300 derived values, each reading two earlier ones, and sends 100 events. `timers_1000` runs 1,000 timer firings through the event loop.

Against the start of this phase (`aa88632`), instruction changes were:

| Workload | VM | JIT |
|----------|----|-----|
| Make 1,000 instances | -42% | -40% |
| 300 events over 1,000 instances | -65% | -65% |
| 2,000 events over the 300-value graph | -6% | -4% |
| 100,000 timer firings | -36% | -55% |

What these workloads showed:

- A batch writing many sources through 1,000 handlers checked each write against all earlier writes. A derived value reading 1,000 instances checked each read against all earlier reads. Both were quadratic. Both now take constant work per write or read.
- `xs.push(v)` and `xs[i] = v` on a module `let mut` array copied the whole array each time. This was quadratic; local arrays already changed in place. The source now lets go of the array while it is changed, so it changes in place. In one handler, 20,000 pushes took 7.1 s and now take 0.2 s. Another workload with 20,000 pushes and 20,000 element writes took 4.4 s and now takes 0.04 s. A stress test guards this.
- Instance members are found by their internal names without first trying the global table.
- A projection node for `let mut current`, discussed for components, was not needed. No benchmark showed the cost.

## 0.5 VM values and calls (2026-11-27)

Retired instructions on the VM, before and after the value and call changes:

| Workload | Before | After | Change |
|----------|--------|-------|--------|
| binary-trees (depth 12) | 16.8 billion | 9.7 billion | -42% |
| Comparison study todo-list scenario | 5.3 billion | 4.4 billion | -16% |
| fib(30) | 7.4 billion | 7.0 billion | -5% |

Struct and enum values now share their type, variant, and field names (`Arc<str>`). Up to two fields sit inline, sorted by name; more fields use a heap allocation. The old layout used a `HashMap` with an owned name for each field. Calls look up user functions first with a fast hash. On the 0.4 benchmark workloads, instruction counts changed by 0 to -1.5%, with no regression. The IR cache version changed; old entries are rebuilt. Language behavior is unchanged.

## 0.6 against 0.5 (2026-12-25)

Intel Core i9-9880H, Linux, release builds of `v0.5.0` and 0.6, run alternately. Wall-clock time of the whole `flux run --no-cache` in milliseconds and retired instructions (`perf stat`, user mode) in billions; best of 3 runs, of 5 for the reactive scenarios, one run of binary-trees. The programs are in `comparison/compute` and `comparison/reactive/flux`.

| Program | 0.5 VM | 0.6 VM | 0.5 `--jit` | 0.6 `--jit` |
|---------|--------|--------|-------------|-------------|
| fib | 955 ms, 4.91 | 108 ms, 0.57 | 46 ms, 0.20 | 39 ms, 0.18 |
| spectral_norm | 2346 ms, 13.88 | 289 ms, 1.94 | 1899 ms, 11.47 | 69 ms, 0.34 |
| nbody | 7064 ms, 37.38 | 756 ms, 4.70 | 7055 ms, 37.37 | 132 ms, 0.75 |
| fannkuch | 7271 ms, 41.92 | 531 ms, 3.60 | 7285 ms, 41.92 | 141 ms, 0.76 |
| strings | 244 ms, 1.32 | 91 ms, 0.40 | 246 ms, 1.32 | 91 ms, 0.40 |
| maps | 351 ms, 1.88 | 91 ms, 0.44 | 352 ms, 1.88 | 91 ms, 0.44 |
| binary_trees | 31503 ms, 139.93 | 4071 ms, 20.21 | 36452 ms, 171.20 | 2035 ms, 9.22 |
| chain | 288 ms, 1.51 | 176 ms, 1.04 | 718 ms, 2.99 | 177 ms, 1.04 |
| fan | 353 ms, 1.95 | 186 ms, 1.12 | 1003 ms, 4.62 | 189 ms, 1.13 |
| counters | 126 ms, 0.56 | 75 ms, 0.31 | 132 ms, 0.57 | 75 ms, 0.31 |
| todos | 752 ms, 3.64 | 196 ms, 1.09 | 766 ms, 3.84 | 198 ms, 1.10 |

`flux check` takes 9% fewer instructions for `inventory_totals.fl` (5.05M) and 8% fewer for `showcase.fl` (14.93M).

Against CPython on the same machine, measured apart from the table above without `perf`, best of 3 to 5 runs, in milliseconds:

| Program | Python | 0.6 VM | 0.6 `--jit` |
|---------|--------|--------|-------------|
| fib | 203 | 92 | 25 |
| spectral_norm | 811 | 277 | 56 |
| nbody | 1182 | 740 | 118 |
| fannkuch | 976 | 516 | 127 |
| strings | 110 | 77 | 77 |
| maps | 138 | 78 | 78 |
| binary_trees | 3626 | 3848 | 1886 |

What made the difference, in the order it was done: flat register bytecode instead of a walk over nested IR; 16-byte values; machine code from that bytecode; maps by hash instead of a B-tree, whose lookups cost more branch misses with each key; holder counts without atomic instructions, which were 10–20% of the time in strings and binary-trees; and reuse of small blocks by `flux` itself (`flux_cli/src/blocks.rs`), which takes 25% off strings, 14% off binary-trees on the VM, and 22% with `--jit`. jemalloc, tcmalloc, and mimalloc were tried in its place and each slowed maps.

## Pages in 0.7 (2026-12-25)

Same machine, Chromium, release build. Median time of an event sent by a script, first in Flux and `flux.js` together, then with the layout the browser does after it. "Counter rows" is a page of 1000 components with a button each, "To-do list" is `flux_web/programs/pages/todo.fl` with 1000 items.

| Event | Flux | With layout |
|-------|------|-------------|
| Counter rows: one changes | 1.0 ms | 4.3 ms |
| Counter rows: all are reversed | 5.5 ms | 31.7 ms |
| To-do list: a letter in a title | 2.5 ms | 6.6 ms |
| To-do list: a checkbox | 2.9 ms | 5.6 ms |
| To-do list: a letter in the new item | 0.9 ms | 3.1 ms |

The first press after loading took 15.7 ms with layout, and one of 50 letters 65 ms. The to-do page downloads 313 KB in gzip, 305 KB of it `flux_web.wasm`. Programs without `import web` retire as many instructions as in 0.6: at most 0.1% more in fib, strings, maps, nbody, and the four reactive scenarios. In 9 runs beside other work, fib took 3% more processor time and maps 2%, which equal instruction counts leave to the placement of code or to noise.

## Findings

1. **Arrays were copied quadratically (fixed).** `Value::Array(Vec<Value>)` has full value semantics, so every read of a local array (`len(xs)`, `get(xs, i)`, passing it to a function) deep-clones it, nested structs included. `xs = push(xs, v)` copies it as well, because the old value is still held by `xs` during the call. Doubling the size roughly quadruples the time, for building (`push`: 500 → 0.3 s, 1,000 → 0.9 s, 2,000 → 3.6 s) and for indexed scanning (1,000 → 1.1 s, 2,000 → 4.2 s). Fix:
   - `Value::Array` is an `Arc<Vec<Value>>`, so reads and argument passing share it, and mutation copies on write.
   - `x = push(x, v)` on a local lowers to `Inst::Take x`, which moves the array out of the local, so `push` appends in place. This happens only when `v` does not read `x`. The JIT treats `Take` as ineligible and falls back to the VM.
   - Statement and loop runners release the previous statement's value before running the next one, so it no longer keeps the array shared.
2. The interpreter loop cost about 1.5 µs per iteration (`compute_loop`, turbo on). Half of that went to allocation and hashing; see the sections above. Moving 72-byte values was the next largest cost (fixed by the 32-byte `Value`). Locals are now frame slots (see "Slot locals").
