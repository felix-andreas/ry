The base and package fast paths (`base_fast_paths.rs`, `package_fast_paths.rs`: the prologues that run a base closure's body natively, the native entries that replace a whole call, and the package prologues for compiler, rlang and withr) move onto the handle types. Every prologue is a safe `safe!(do_...)` over `Cx`, `Local` and `ClosureFrame`, every `_raw` helper and shim is deleted, and the two files' `unsafe` count falls from 174 to 5. What stays raw is `native_entry_by_value` and its `forced_keeping`, the by-value entry that tier 0 and the evaluator call while they hold the call's arguments, the `ClosureFrame` constructors that name a running frame, and the `RoutineEntry` type the C API's routine table stores.

## What changed

- **Helpers and installation.** `finish`, `argument`, `formals`, `is_default`, `is_supplied`, `dots` and `kernel` take a `Cx` and handles. Installation and registration (`install_all`, `install_prologue`, `register_native_entries`, `register_routine_entries`) are safe. `NativeEntry` is a safe fn type over `Tagged` arguments, kept two words wide, and the routine plans move to a side table so a registry lookup returns the entry in registers.
- **Prologues.** The vector and deparse prologues (`ifelse`, `isTRUE`, `isFALSE`, `unlist`, `pmin`, `pmax`, `as.Date.character`, `deparse`, `.deparseOpts`, `assignNativeRoutines`), `match.arg`, `stopifnot`, `Reduce`, `setdiff`, `intersect`, the environment and format prologues (`Sys.getenv`, `Sys.which`, `Sys.setenv`, `structure`, `format.default`, `formatC`), sorting (`order`, `sort.int`, `sort.default`), the package fast paths, and the condition prologues (`message`, `warning`, `signalCondition`, `tryCatch`, `withCallingHandlers`, `withRestarts` and its helpers, `invokeRestart`, `tryInvokeRestart`). Each keeps the "exact or bail" rule: every bail comes before the first effect.
- **The `tryCatch` chain.** Each level's frame is pushed through `handles::in_slot_frame`, which binds the slots, enters the frame, runs the level and leaves it on every path once entered, so an unwind anywhere in the chain leaves each frame with its handle scope balanced. The chain's parts (`tryCatchList`'s branches, `tryCatchOne`'s statements, its `doTryCatch` call and shared code) are found and rooted once per call in `Chain`.
- **`Cx::branded`.** A brand without a mark or release, for a body that already runs between a mark and a release of its own. `in_slot_frame` uses it, because `eval::enter` marks and `eval::leave` releases; a nested `scope` there only added a mark and a reroot per level. `memory-safety.md` records it.
- **Lookups.** `eval::held_function` gives the function a symbol finds when it is held directly (no active binding, no unforced promise). `match.arg`'s test that `c` is base's uses it before the general lookup, and so does `find_called_fun`.
- **Condition objects.** `conditions::Classes` names the class vector of a `simpleError` or `simpleWarning` by its interned symbols, so `condition_object` builds names and classes from print names instead of fresh strings.
- **Smaller.** `stopifnot` walks the dots cells in place. `signalCondition` builds its method names on the stack (a class name past 96 bytes leaves it to the R body). `values::Symbols` gains `out`, `simplify`, `condition`, `simpleError`, `simpleWarning` and `warning`, removing per-call installs.

## Bugs fixed

- `formatC()` read its formals while forcing another; it now holds them rooted (`rooted_formals`), and copies a given flag or big mark into an inline buffer instead of borrowing heap text across allocations.
- `Reduce`'s iteration counter is rooted across iterations.
- `Sys.which` installed `names` on every call.
- New bails, all before any effect: a `pmin` or `pmax` result that something refers to when the first argument has attributes, an S4 first argument, ALTREP format strings in `as.Date.character`, an ALTREP or active `..deparseOpts`, ALTREP lists or names in `assignNativeRoutines`, and an ALTREP `match.arg` default.

## Performance

The instruction counts come from `just bench-mechanisms` (callgrind, tier 0) on bfd35e75. The bar is every row within +1% of 4c9af925, and every row is within it. The main column is a4e121f7, which matches main's runtime (main has no runtime change since). The table lists every row above +0.5% against 4c9af925, every row that moved more than +0.3% or less than -0.9% against main, and the fast-path rows.

| Row | 4c9af925 | main | this PR | vs 4c9af925 | vs main |
|---|---:|---:|---:|---:|---:|
| builtin: `unlist` of a named list | 4,347 | 4,358 | 4,386 | +0.90% | +0.64% |
| call: `lapply` over 3 with a closure | 16,999 | 17,141 | 17,141 | +0.84% | +0.00% |
| builtin: `unlist` of 10 numbers | 4,740 | 4,751 | 4,779 | +0.82% | +0.59% |
| apply: `lapply` over 4 elements | 14,345 | 14,459 | 14,459 | +0.79% | +0.00% |
| builtin: `unlist` of a short list | 4,932 | 4,943 | 4,971 | +0.79% | +0.57% |
| apply: `vapply` over 4 elements | 14,759 | 14,874 | 14,874 | +0.78% | +0.00% |
| call: calls an anonymous function with defaults | 4,578 | 4,613 | 4,613 | +0.76% | +0.00% |
| call: `assign` to a local | 9,040 | 9,114 | 9,103 | +0.70% | -0.12% |
| call: makes and calls a closure | 3,499 | 3,521 | 3,521 | +0.63% | +0.00% |
| call: `local()` block | 3,414 | 3,436 | 3,435 | +0.62% | -0.03% |
| call: `assign` to a local, then a call | 9,935 | 10,008 | 9,996 | +0.61% | -0.12% |
| call: calls an anonymous function | 3,603 | 3,625 | 3,625 | +0.61% | +0.00% |
| condition: `try`, no condition | 19,221 | 19,264 | 19,334 | +0.59% | +0.36% |
| builtin: `do.call` of `c` on 10 values | 7,004 | 7,043 | 7,043 | +0.56% | +0.00% |
| apply: `sapply` over 4 elements | 43,760 | 43,999 | 43,995 | +0.54% | -0.01% |
| s4: replacement generic | 8,160 | 8,207 | 8,202 | +0.51% | -0.06% |
| condition: `tryCatch`, no condition | 14,763 | 14,707 | 14,762 | -0.01% | +0.37% |
| call: returns a closure | 3,503 | 3,485 | 3,501 | -0.06% | +0.46% |
| builtin: `strtrim` | 4,393 | 4,374 | 4,389 | -0.09% | +0.34% |
| call: native entry declines a call argument | 3,253 | 3,260 | 3,240 | -0.40% | -0.61% |
| condition: `warning` muffled | 76,397 | 76,971 | 75,682 | -0.94% | -1.67% |
| call: `match.arg` | 8,450 | 8,428 | 8,365 | -1.01% | -0.75% |
| builtin: `[[` on a data frame | 20,939 | 20,582 | 20,722 | -1.04% | +0.68% |
| builtin: `%in%` | 768 | 771 | 757 | -1.43% | -1.82% |
| call: base closure with a native entry | 823 | 822 | 811 | -1.46% | -1.34% |
| call: `stopifnot` | 5,111 | 5,109 | 5,029 | -1.60% | -1.57% |
| condition: `tryCatch` with `finally` | 8,966 | 9,031 | 8,799 | -1.86% | -2.57% |
| condition: `suppressWarnings`, no condition | 9,234 | 9,158 | 9,021 | -2.31% | -1.50% |
| condition: `withCallingHandlers` in a function, no condition | 10,413 | 10,298 | 10,161 | -2.42% | -1.33% |
| condition: `tryCatch` catches `stop` | 46,436 | 46,523 | 45,218 | -2.62% | -2.81% |
| condition: `signalCondition`, no handler | 13,620 | 13,618 | 13,202 | -3.07% | -3.05% |
| condition: `withCallingHandlers`, no condition | 6,108 | 6,022 | 5,871 | -3.88% | -2.51% |
| call: method of a closure object calls another | 3,502 | 3,504 | 3,188 | -8.97% | -9.02% |
| call: method of a closure object with 23 variables | 1,674 | 1,675 | 1,512 | -9.68% | -9.73% |

- **`unlist` (+28 instructions).** Callgrind puts the difference in the prologue: main's raw `do_unlist` costs 121, the handle version 138, and its three argument reads 3 more each. The rest is the factor test's kernel call and the flag test, which stay out of line. It is within the bar.
- **`try` (+70) and `tryCatch` with no condition (+55)** are the chain's handle-based frame pushes; they are not attributed further. The same chain makes `tryCatch` catching `stop` and `tryCatch` with `finally` cheaper than main.
- **The closure-object rows** fall because `find_called_fun` reads a directly held function through `eval::held_function` before the general lookup.
- The rows above +0.5% with no change against main carry main's own changes since 4c9af925.

## Safety accounting

`tools/unsafe.py check` passes. The counts against main:

| File | Before | After |
|---|---:|---:|
| `base_fast_paths.rs` | 144 | 5 |
| `package_fast_paths.rs` | 30 | 0 |
| `conditions.rs` | 14 | 11 |
| `attribute_access.rs` | 2 | 1 |
| `bytecode.rs` | 427 | 427 |
| `handles.rs` | 321 | 346 |

The rise in `handles.rs` comes from the base fast paths' wrappers, which the backlog's "Raised `unsafe` counts" line names (`Args::closure_frame`, `closure_frame_environment`, `call_kernel`, `call_routine`, `settled_value`, `type_of`, `unserialize`, `count_native_call`, `mark_native_entry`, `set_call_head`, `has_attributes`, `held_closure`, `call_with_values`, `parse_text`, `reference_count`, `advance_counter`, `format_c_vector`, `may_call_browser`, `close_compiled`, `option_sets_quietly`, `in_slot_frame`, `inner_closure`, `shared_slot_code`, `write_stderr`).

## Checks

- Passed: `cargo fmt --all --check`; clippy `-D warnings` on `heap` and `interp`; `tools/unsafe.py check`; heap and interp tests.
- The oracle suite passes on ry, ry-tier0 and ry-jit (787 passed, 0 failed, 35 skipped for a missing package or locale) and on ry-gctorture-seeded (785 passed, 0 failed, 37 skipped: the same 35 and the 2 cases that set collection stress themselves).
- GC stress: GC_TORTURE_RESULT
- The differential fuzzer needs GNU R, which this container lacks, so it did not run.

## Reviewer passes

- Adversarial reviewers checked each ported group against main for behavior changes, effects before a bail, GC-safety holes and per-call cost, and a final one reviewed the whole branch: the soundness of `Cx::branded` and `in_slot_frame` (nothing branded escapes, `eval::enter` marks after the slots are bound and `eval::leave` reroots the result or unwind before any allocation), `argument()` on slot and environment frames, `held_function`, the `Chain` restructuring and `Classes`. They found no GC-safety or semantic regression. Their findings, all fixed on the branch:
  - `calls_base_c` read base's `c` before a lookup that can run R code; it reads it after.
  - Organizing section comments in `handles.rs`, and a stale wrapper name in the backlog.
  - `signalCondition`'s 96-byte method-name buffer leaves a longer class name to the R body, which is correct and slower.

🤖 Generated with [Claude Code](https://claude.com/claude-code)

https://claude.ai/code/session_0111kWqAtXLLsKsqUWiWkbXN
