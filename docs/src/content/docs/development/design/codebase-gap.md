---
title: Why the code bases run at 1.7x
description: "A profile of the three 300,000-line benchmark code bases against GNU R, closure by closure: where the time goes, what each mechanism costs, which rows are slower than GNU R, an Amdahl table of the causes, and the ranked work that follows"
---

The three benchmark code bases (finbench, dsbench, biobench; `just bench codebases`) run 1.72x faster
than GNU R each, summed over their tests. The profile is flat: no closure holds more than 3.3% of
ry's time and no function of the runtime more than 3.3%, so no single fix moves the total.

Half of the time is spent in package closures that are bound by the interpreter. They run at 1.66x to
1.76x, and calling closures is the largest cost in them: 29% to 31% of all time goes to calls and
returns, about 640 ns for each closure call. Another quarter to 30% is in closures bound by builtins,
at 1.70x to 1.80x. With everything but native code at 3x, the code bases would reach 2.8x.

## How it was measured

Each code base was run twice on a 4-core machine with GNU R 4.6.2 and a profiling build of ry, with
nothing else running:

- The unprofiled run gives each engine's block time, the sum of its test blocks' times
  (`tools/bench/compare_profiles.py run --no-profile`).
- The profiled run runs the benchmark driver (`crates/oracle/src/bench.R`) on the same package copy,
  once on GNU R under `Rprof()` and once on ry with `RY_PROFILE_STACKS`, which writes every sampled
  stack with its activity (`compare_profiles.py run`).

`compare_profiles.py report --times` keeps the samples inside test blocks, scales each engine's shares
to its unprofiled block time, and compares the time per closure, builtin, package and kind of work.

The comparison has four limits:

- Both engines sample wall time, but Rprof samples every 10 ms against ry's 1 ms. A row with 100
  GNU R samples (1 s) carries about 10% sampling error, and the report prints each row's count.
- Rprof gives a frame only to true builtins, so `[`, `+` and `==`, which GNU R's bytecode inlines,
  and the `.Internal` builtins count toward their caller there. ry's self time for a closure
  therefore includes the builtins it calls, so the two sides match.
- Rprof names a package only for a `pkg::f()` call, so other names take the package ry attributes
  them to most often, and closures with the same name in different packages merge on both sides
  (`FUN`, `(anonymous)`). A method called as `obj$f()` is `f` on both.
- The benchmark's prepared package loads lazily on both engines, but GNU R's lazy loader is the R
  closure `.ry_force`, a row of its own, while ry's is the builtin `ryLoaderForce`, whose time counts
  toward the closure that forced the binding. ry also defers S4 definitions from load to first use
  (`.ry_force_s4`), so work that GNU R does while loading falls inside ry's test blocks. That costs
  ry 1% to 2% of its block time and is not a gap in speed.

## Where the time goes

Block times are 179.6 s on GNU R against 104.4 s on ry for finbench, 91.0 s against 52.9 s for
dsbench, and 93.6 s against 54.5 s for biobench.

Each closure is classified by where ry spends its self time in it: half or more in builtins makes
it builtin-bound, half or more in native code native-bound, half or more in the interpreter (tier-0
instructions, call setup, dispatch, the AST evaluator) interpreter-bound. The classes partition the
time on both engines, so each has a measured ratio:

| Kind of closure | finbench share, ratio | dsbench share, ratio | biobench share, ratio |
| --- | ---: | ---: | ---: |
| interpreter-bound | 51.7%, 1.76x | 50.5%, 1.67x | 49.3%, 1.66x |
| builtin-bound | 25.3%, 1.80x | 30.4%, 1.70x | 29.1%, 1.73x |
| native-bound | 8.7%, 1.25x | 7.8%, 1.17x | 5.6%, 1.15x |
| mixed | 14.3%, 1.12x | 11.3%, 1.52x | 16.1%, 1.38x |
| run only on GNU R | 9.1 s of GNU R's | 5.1 s | 6.1 s |
| suite | 1.72x | 1.72x | 1.72x |

The last data row is GNU R closures that never run as closures on ry, such as `.deparseOpts`, which ry
replaces with a builtin fast path, and GNU R's lazy loader `.ry_force`.

The same time by activity, from ry's profiler:

| ry's activity | finbench | dsbench | biobench |
| --- | ---: | ---: | ---: |
| tier-0 instructions | 36.0% | 35.2% | 34.0% |
| builtins | 33.6% | 34.5% | 36.2% |
| native code | 11.1% | 10.1% | 8.4% |
| closure call setup | 8.9% | 10.1% | 9.2% |
| AST evaluator | 2.9% | 3.9% | 4.8% |
| S3 method lookup | 2.7% | 1.8% | 1.8% |
| garbage collection | 1.8% | 1.7% | 2.1% |
| variable and function lookup misses | 1.0% | 0.9% | 1.2% |
| JIT-compiled code | 0.1% | 0.2% | 0.2% |

The events behind it:

| Event | finbench | dsbench | biobench |
| --- | ---: | ---: | ---: |
| closure calls | 48.7M | 25.5M | 29.3M |
| of them run natively, without a frame | 3.6M | 1.5M | 2.1M |
| builtin calls outside the inline paths | 88.4M | 40.4M | 47.6M |
| promises created | 5.0M | 2.7M | 3.5M |
| promises forced | 55.7M | 30.2M | 34.5M |
| S3 dispatches | 4.4M | 0.87M | 1.57M |

### In the runtime's own functions

The profiler's activities say what R code was doing. `perf` on the same runs says which part of the
runtime was running, and it divides the time differently: most of the call path is inside tier-0
instructions.

| Part of the runtime | finbench | dsbench | biobench |
| --- | ---: | ---: | ---: |
| closure calls: helpers outside the instruction handlers | 19.5% | 19.7% | 20.8% |
| closure calls: call, return and promise handlers | 9.4% | 10.1% | 9.7% |
| builtin bodies | 19.6% | 19.6% | 18.6% |
| variables, constants, jumps, assignment | 14.5% | 14.4% | 13.3% |
| allocation and collection | 7.5% | 8.1% | 7.9% |
| builtin calls: entry, arguments, result | 6.8% | 6.6% | 6.6% |
| strings and symbols | 6.1% | 7.0% | 7.1% |
| rest of the evaluator | 3.7% | 3.8% | 4.0% |
| package native code | 3.7% | 2.5% | 3.1% |
| S3 dispatch | 3.0% | 2.0% | 2.3% |
| compiling | 0.8% | 1.2% | 1.5% |

By cause rather than by place, the handle and root stack takes 12% to 13%, pushing and popping frames
7% to 8%, instruction dispatch and decoding 5%, and reference counts 4%.

In finbench, 83.4% of the calls to package closures skip the generic call protocol. The rest reach it
because an argument is a promise over a variable (6.0%) or a call (3.0%), because the frame has an
environment (2.4%), or because a promise, an environment or a closure outlives the frame (2.2%).

## What each mechanism costs against GNU R

`tools/bench/tooling/mechanisms.py` counts the instructions of one operation under callgrind, with the
JIT off. Nearly every operation takes 0.2 to 0.65 of GNU R's instructions:

| Operation | ry | GNU R | ry over GNU R |
| --- | ---: | ---: | ---: |
| `k0()`, no arguments | 794 | 1,898 | 0.42 |
| `k1(i)`, one argument, body is one builtin call | 933 | 2,783 | 0.34 |
| a default argument used | 1,111 | 3,796 | 0.29 |
| three arguments | 1,257 | 4,462 | 0.28 |
| forwards `...` | 2,207 | 6,035 | 0.37 |
| makes and calls a closure | 3,224 | 4,955 | 0.65 |
| returns a closure | 3,555 | 2,060 | 1.73 |
| `do.call(k1, list(i))` | 10,885 | 16,313 | 0.67 |
| `eval(quoted)` | 8,613 | 14,169 | 0.61 |
| `lapply` over 4 elements | 13,415 | 33,373 | 0.40 |
| `UseMethod`, class method | 5,048 | 11,781 | 0.43 |
| `UseMethod` then `NextMethod` | 13,616 | 22,354 | 0.61 |
| `tryCatch`, no condition | 13,658 | 43,485 | 0.31 |
| `withCallingHandlers`, no condition | 5,176 | 15,349 | 0.34 |
| `c(i, 1L)` | 739 | 1,501 | 0.49 |
| `list(i, 1L)` | 759 | 965 | 0.79 |
| `names(named)` | 234 | 1,533 | 0.15 |
| `[[` on a data frame | 20,570 | 33,735 | 0.61 |
| a nested field of a list argument assigned | 12,157 | 9,351 | 1.30 |

Two operations cost more than in GNU R: returning a closure, which makes the frame's environment, and
assigning a nested field of a list argument.

A call runs about 2.5 times fewer instructions than GNU R's, and the code bases run only 1.7 times
faster. The difference is not explained by a mechanism in this table. Cache misses or fewer
instructions per cycle in the larger working set are the likely cause, but the measuring machine has
no hardware counters, so that is unproven.

## Rows where ry is slower than GNU R

Shares are of ry's block time, and the ratios are GNU R's time over ry's:

| Row | share of ry's time | GNU R over ry | Cause |
| --- | ---: | ---: | --- |
| `%in%`, self | 2.5% to 3.3% | 1.01x to 1.15x | The largest row of dsbench and finbench. Not analysed. |
| `block` (the test body) and rlang's `eval_bare`, self | 2.6% to 4.5% | 0.18x to 0.59x | ry's lazy loader runs inside them, which GNU R reports as `.ry_force`; the rest is the AST evaluator, because a test body runs once and GNU R compiles a closure outside the global environment only on its second call. |
| `withCallingHandlers`, `withRestarts`, self | 1.4% to 3.1% | 0.02x to 0.72x | They spend their time in the AST evaluator, evaluating the expression promise of a caller that was never compiled (the test block). |
| `unlink` | 0.7% to 2.1% | 0.96x to 1.11x | Not analysed. |
| `lm.fit`, `glm.fit` | 0.7% to 1.4% each | 0.54x to 0.65x | Not analysed. |
| `.subset_xts`, `merge.xts` | finbench 2.8% | 0.97x, 0.66x | Not analysed. |
| `glue_data`, `match.call`, `as.character.POSIXt` | 0.5% to 0.8% each | 0.56x to 0.93x | Closures that are mostly argument handling around a builtin. |

## The Amdahl table

Each row is one kind of closure and the suite's ratio if that kind alone ran 3 times faster than
GNU R:

| Kind of closure at 3x | finbench | dsbench | biobench |
| --- | ---: | ---: | ---: |
| interpreter-bound | 2.19x | 2.22x | 2.20x |
| builtin-bound | 1.91x | 1.98x | 1.96x |
| mixed | 1.89x | 1.82x | 1.88x |
| native-bound | 1.81x | 1.81x | 1.78x |
| all but native-bound | 2.76x | 2.77x | 2.83x |

Both engines run the same native code, so ry gains nothing there beyond cheaper calls into it. Reaching
3x on the code bases therefore requires R-level package code to run at more than 3x.

## What to do, in order

1. **One closure-call path.** Calls and returns take 29% to 31% of the time, two thirds of it in
   helpers outside the instruction handlers. Every plan, slot promise and frame exit belongs in the
   handler, and package closures have no generic path. Judge it by the 640 ns per call in the suites,
   not by the instruction counts, which are already a third of GNU R's.
2. **Entering a builtin.** Finding a builtin's arguments, calling it and storing its result takes 6.6%
   to 6.8%, and the handle and root stack behind it and behind the call path takes 12% to 13%.
3. **Variables, constants and jumps.** They take 13% to 14.5%, spread over many instructions, so they
   gain only from a different instruction set or compiled code.
4. **`%in%`.** One row holds about 3% of each code base at GNU R's speed.
5. **S3 dispatch.** Lookup takes 2% to 3%, and a dispatch costs about four plain calls.
6. **Code that runs once.** Test bodies and the promises they pass down run in the AST evaluator on
   both engines, 2.9% to 4.8% of the time.

A tier-1 JIT that compiles more package bodies is not first on this list. Tier-1 code runs 0.1% to
0.2% of the time, and the bodies it would compile are full of the calls in item 1, which it would hand
back to the same call path.
