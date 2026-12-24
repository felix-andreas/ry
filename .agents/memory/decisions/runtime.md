# Runtime: heap, start images, interpreter

## Settled by the user

- **One thread first, ready for more.** Performance work targets one thread, and the parallel runtime is deferred. Keep parallelism possible: state in an explicit context rather than globals, allocation through a per-context bump buffer, safepoints at allocation and back edges, room in the reference count for a "shared across threads" mark (atomic counts only for marked objects), inline caches and feedback that only move forward, symbol and string tables readable concurrently, and warnings, conditions and the random stream collected per task and merged in a fixed order. A parallel task runs only code ry owns, because packages assume R's C API is single-threaded. A parallel apply needs a proof that a function is free of effects. Nothing in the runtime computes one: the only other use for it, evaluating arguments early, does not pay ("Calls, promises and frames").
- **Resident memory per worker must not grow.** Test suites run several processes, so each pays warm-up, package loading and memory again. Judge anonymous memory, image memory and the size of `.text` separately (`tools/bench/bench.py`): resident library text moves with link order and page-cache state by as much as a real change.

## Object model and collector

- **Objects do not move.** Native code holds raw pointers, so a moving nursery was rejected.
- **Dirtying every vector that escaped to native code was rejected**: data.table takes read-only pointers to every column it reads.
- **Conservative stack scanning was rejected**: finalizer timing would depend on code generation, and it covers one rooting rule only. Indirect handles as in V8 were rejected too (a slot and a load per value, useful only to a moving collector), and so was collecting only at an empty stack (evaluation re-enters from C).
- **An unrooted value borrows the context.** Branding a rooted value proves that it stays in its scope and says nothing about an unrooted one. A string's bytes cannot be lent for a whole scope either, because native code writes into strings in place.
- **Finalizers run at safe points**, when a native call returns or on `gc()`, never inside a collection. Queued finalizers root their weak reference's key, value and function, because the collector does not trace weak reference fields.
- **An explicit `gc()` tenures by reachability, not by age**, so a repeated one is an intermediate collection (`design/r-runtime.md`, "Memory management"). Traps: the interpreter's inline caches overwrite tenured references all the time, and only their not being traced lets `note_loss` skip them; what a vector that native code may write holds must stay untenured, or every `gc()` inside a call into a package is a whole one; a second collection that checks the outcome of a short one hides what the short one missed, because it repairs the state.
  - Rejected: counting each tenured object's tenured parents, or a witness parent per object (a fourth mechanism, and a cycle needs tracing all the same); trial deletion from reference counts (counts only ever overcount); deciding about finalizable objects alone (the matrix `gc()` returns would be wrong).
- **A handler stack that is set aside must be traced.** A handler closure may be referenced by its entry alone, and a Rust local or thread-local is never traced.
- **ry allocates for native code only where GNU R does**, so code that is correct under GNU R never needs an older result kept alive. A view of something GNU R stores inside the argument is pinned to the call instead.
- **`UNPROTECT` below a call's own base is an error**, and an imbalance on return warns and cuts the region back.
- **The pool of kept large mappings may grow to the whole vector limit.** A quarter of the heap limit made an 8 MB temporary fault fresh pages on every call (0.6x of GNU R against 1.2x), and a sixteenth cost a subset loop 4.2 s of system time against 2.2 s. `MADV_HUGEPAGE` for them cost 9.9 s of system time.
- **The nursery is half of the old small objects, and at least 8 MB** (`small_budget`), which lets it reach 57 MB on dsbench and 109 MB on finbench. The 8 MB floor was chosen because a 32 MB floor was slower on small programs from first touches. Growing with what survives was rejected: 0.6% fewer instructions, and peak memory rose from 111 to 141 MB. A cap is under "Measured and not taken".
- **Splitting the small size class by type was rejected**: a call allocates promises, cells and pairs interleaved, and one cursor keeps them adjacent.
- **Emptying every cache per collection was rejected**: each site would pay a full lookup afterwards.
- **Prefetching while marking and a bitmap layout without `locate` were rejected**: `locate` is about 1.2% of an allocation-heavy program. Reopen with a wall-clock target.
- **The symbol table is a hash map.** Packed slots averaged 6.6 reads per lookup, about 80 instructions against 58.
- **RELR relocations need glibc 2.36**, and release binaries promise less.

## Start image and code images

- **The start image is build output of a base R tree, and every start re-reads the environment.** An image written at run time and keyed by its inputs missed inputs (a shared `.Random.seed`, relative library paths) and needed a wrapper around every environment read. Rust state that holds heap objects across start-up is a fixed object, a heap root, or saved by `image::save_state`.
- **Images are keyed by the ry build**, because one name per tree let builds displace each other. Unkeyed names belong to older builds and are never pruned.
- **The order of objects in the image is regenerated, never committed**, because any change to what start-up allocates renumbers them. The image's bytes are a function of the session, so the writer zeroes what live contents do not determine.
- **Giving compiled closures their own pages was rejected**: with `MADV_RANDOM` a cold empty start took 1.20x, and without advice nothing was saved.
- **A damaged or foreign code image costs only its speed-up.** It warns once and is ignored. Raising an error made the package unloadable.
- **An untrained code image saves nothing.** Decoding costs what compiling does, and a namespace loads many closures it never calls. Full untrained images of base R were 3M instructions slower and 25 MB larger.
- **Mapping heap objects per package was rejected**: it needs relocation, and symbols and external references differ per process.
- **An image of a session's imports, and a fork server, were rejected.** Interpreter state lives outside the heap (connections, routine tables, pointers into libraries), and a forked child inherits the server's environment and loses thread pools such as OpenMP's.
- **One image per set of default packages was rejected** as size for a rare case. Unloading a dropped namespace instead would run its `.onUnload`.

## Calls, promises and frames

- **What a program can observe about promises limits every call path.** Each of these was tried and is wrong:
  - binding a caller's variable by value: `f <- function(a, b) { b; a }` called as `f(x, x <- 2)` reads the new `x`, and a callee can `assign()` into `parent.frame()`;
  - evaluating argument code at the call, which measured 6.9% faster on one program, for the same reasons;
  - forcing a promise before the call, because handlers then see `sys.calls()` without the callee;
  - passing the caller's own promise for a forwarded formal, because `substitute()` shows the caller's expression;
  - giving the function of `lapply` or `mapply` the element as a plain value, because `substitute()` and `sys.call()` see `X[[i]]`. In `mapply`, a pooled argument reference instead cost more than a new promise (2,540 against 2,320 instructions per element, 1,980 with values).

  An early read needs a proof that nothing writes the variable first. Start every value as unknown, so that a missing case costs speed and never correctness. A purely static check demotes too much, since `x + y` may dispatch on `x`, and testing that arguments are plain is not enough, since forcing a promise runs code without dispatch.
- **Binding arguments to values for callees proven free of effects was rejected.** It took a proof per closure, an order of first reads per formal and a check per call (1,241 lines and a second path in every binder), and still got a calling handler and a `parent.frame()` reader wrong. On a call it applies to it saves about 500 instructions. Without it 52 package suites take 322 s instead of 341 s, finbench and dsbench run 1.3% fewer instructions, kernels and benchmark programs are level (1.00x, 1.01x), and only two tiny recursive programs lose (1.21x to 1.26x).
- **An inlined `do.call` frame holds values where GNU R holds promises**, and gives them their code back when something asks for the frame's environment (`elided_codes`).
- **`GetFun` looks in the local frame first.** Frames gain bindings the compiler cannot see (`assign(envir = parent.frame())`, `<-` in a default), and those move no epoch.
- **Pooling frames or argument lists needs care**: compiled watches need stable cell addresses, and dead frames are held by uncounted references. A reused reference must name its frame, because a stale shared one silently reads the wrong frame. A forced reference's tag is nil whatever its kind, so compare its attribute with the target every time.
- **Making promises cheaper is not a lever by itself.** They are 1.4 of the 7.4 objects freed per call, below binding cells (2.8).
- **A variable that is found by a walk belongs in the generic lookup.** The walk's registers cost the fast handlers 8 to 12 instructions on every read.
- **A profile summary never chooses a path.** Only the boundary-call recorder may route calls to the general one.
- **Binding a formal while collecting arguments, splitting the handler into collection and entry, and merging the resume record into the frame were rejected** on tier 0's shape: more live values meant more spills (143 against 111), and the halves together cost 592 instructions against 515.
- **An S4 method needs a frame above its generic's.** Taking over the generic's frame or sharing its slots shows a later reader the method's variables.
- **A refused native entry is remembered per argument types, never per closure.** One closure can refuse while its callee compiles, or for one representation of an annotation only.
- **A hashed frame counts the `*tmp*` binding of a complex assignment**, although ry never binds it, because GNU R's count decides `ls(sorted = FALSE)`.
- **`NextMethod` on a primitive names the call `<generic>.default`**, which means "do not dispatch again". Without it `[.simple.list` recurses forever.
- **Sharing a names vector with the list it came from was rejected**: data.table's `setnames` rewrites names in place.
- **`setitimer` for time limits was rejected**: it interrupts packages' system calls, and Windows has none.

## Crate shape

- **`interp` stays one crate.** 58 of its 69 modules form one dependency cycle, and a split would save an estimated 1 to 2 s of a 10 to 15 s loop. Putting the engine behind a table of function pointers would recreate R's C API in Rust.
- **Incremental compilation for the `iterate` profile was rejected**: its code runs tier 0 at 2x to 3.6x the time, which defeats a profile meant for performance work.

## Side by side with GNU R

Both engines run the whole test suites under one native sampler (a stack every 2 ms of wall time, four cores, nothing else running). ry is the release build with PGO and BOLT, GNU R is 4.6.2. A builtin holds everything below it that is not R code or package code, and the seconds are scaled to runs without the sampler. "To go" is the time ry has to lose for that row to reach 3x.

| | dsbench: GNU R s | ry s | ratio | to go | finbench: GNU R s | ry s | ratio | to go |
|---|---|---|---|---|---|---|---|---|
| **tests** | **143.9** | **68.5** | **2.1** | **20.5** | **251.5** | **128.6** | **2.0** | **44.7** |
| closures and interpretation | 91.7 | 44.5 | 2.1 | 14.0 | 152.3 | 80.5 | 1.9 | 29.8 |
| native code of packages | 8.5 | 6.2 | 1.4 | 3.3 | 16.8 | 11.7 | 1.4 | 6.1 |
| files and connections | 2.6 | 2.2 | 1.2 | 1.3 | 4.3 | 4.8 | 0.9 | 3.4 |
| entry of `.Call` | 0.5 | 1.1 | 0.4 | 0.9 | 0.9 | 2.2 | 0.4 | 1.9 |
| matching and sorting | 1.0 | 0.9 | 1.1 | 0.6 | 1.5 | 2.3 | 0.7 | 1.8 |
| attributes and classes | 1.8 | 1.5 | 1.2 | 0.9 | 4.0 | 2.7 | 1.5 | 1.4 |
| building and converting vectors | 3.4 | 1.4 | 2.4 | 0.3 | 7.5 | 4.1 | 1.8 | 1.6 |
| subsetting | 7.3 | 2.3 | 3.2 | | 9.5 | 3.8 | 2.5 | 0.7 |
| deparse, print, parse | 2.6 | 0.8 | 3.3 | | 2.6 | 1.5 | 1.7 | 0.6 |
| strings | 2.2 | 0.7 | 3.1 | | 5.0 | 2.0 | 2.6 | 0.3 |
| regex | 3.7 | 0.9 | 4.1 | | 4.9 | 1.1 | 4.3 | |
| arithmetic and comparison | 4.3 | 0.9 | 4.9 | | 8.4 | 2.4 | 3.4 | |
| dates | 0.2 | 0.1 | 3.1 | | 12.8 | 2.3 | 5.6 | |
| collector | 8.2 | 2.1 | 4.0 | | 14.6 | 3.1 | 4.7 | |
| all other builtins | 5.8 | 2.9 | 2.0 | 0.9 | 6.3 | 3.9 | 1.6 | 1.8 |

GNU R's bytecode does `[`, `names` and the entry of `.Call` inline, so a single builtin's row says less than its family's. Below the families, no unit but these has more than 1.2 s to go: `unlink` (1.2 and 2.7 s, system calls), `match` (0.6 and 1.6), `highs` (1.5), data.table (1.3 on dsbench).

| the whole session, s | dsbench: GNU R | ry | ratio | finbench: GNU R | ry | ratio |
|---|---|---|---|---|---|---|
| all | 293.8 | 72.7 | 4.0 | 353.2 | 125.7 | 2.8 |
| tests | 143.9 | 68.5 | 2.1 | 251.5 | 128.6 | 2.0 |
| exit | 150 | 3.1 | 48 | 114 | 2.6 | 44 |

The rows `all` and `exit` are from the iterate profile (no PGO), the tests from the release build.

Inside the tests, by R-level profiles: test bodies hold 70 and 81% of ry's time (1.7x and 2.0x), testthat and waldo 28 and 18% (2.3x and 2.4x), and loading packages 3 and 1% (2.2x and 2.5x).

- **The floor is not the limit.** System calls and the machine code of packages take 6.7 s of ry's time on dsbench and 13.4 s on finbench, which allows about 21x and 19x.
- **Closures and interpretation are the only family that is worth 10% of the tests.** They hold 65 and 63% of ry's time. 3x for the suite from them alone needs them 1.9x and 2.3x as fast as they are. A contiguous layout of hot bodies gives nothing, and splicing small callees into them 4 to 5%. Time inside them is spread over calls (30%), the bytecode loop (18%), variable lookup (12%), allocation (10%), entry of builtins (9%), promises (7%) and environments (4%).
- **The other families together have 12 and 15% to go**, no one of them more than 5%, and they share no cause: package code and files are mostly work that no engine can save, and strings, regex, deparse and conditions, the families of interned strings and attribute lists, are at 2 to 4x already.
- **The exit is full collections, outside the tests.** lgr registers an exit finalizer per logger, and each calls `gc()` once per appender: 133 full collections on dsbench. Traced whole each time they take 32 and 31 s, a third and a fifth of the session; a `gc()` that traces only what changed since the last one takes 11 ms instead of 250, and the exit 3.1 and 2.6 s. The price: a session that calls `gc()` once pays nothing for tracing in two halves (35 ms against 43 on a heap of 400,000 small lists, 8.8 against 8.9 on base R alone), and a store that replaces one old object by another costs 5 ns more in an environment (74 against 69) and nothing in a list.

## Where the time goes

A cost per event fitted to native samples (50 files of each code base, release build with PGO and BOLT, events from callgrind), because an assumed cost names the wrong lever. Data misses come first, and instructions second.

| | dsbench | finbench | one event costs |
|---|---|---|---|
| data misses | 43% | 34% | L1 13 to 17 ns, L2 15 to 27 ns |
| instructions | 22 to 27% | 30% | 0.12 to 0.16 ns |
| code misses | 21% | 17% | L1 2 to 3 ns, L2 40 to 56 ns |
| mispredicted branches | 7 to 10% | 6% | 2 to 3 ns |
| not explained | the rest | 14% | |

The data misses have no single owner. Reads of long-lived objects are 35% of them, and what a function body owns (code words, constants, profiles, plans, lookup cells) is 12% on finbench and 22% on dsbench. Compare a design by the native time of a build, and use the table only to choose what to try.

The same three code bases by purpose, in % of the time outside the collector (callgrind with the fitted costs, a helper's cost charged to its caller):

| | finbench | dsbench | biobench |
|---|---|---|---|
| builtin bodies | 22.0 | 21.7 | 21.2 |
| builtin entry | 6.7 | 6.6 | 6.3 |
| R C API and `.Call` | 6.4 | 5.7 | 5.4 |
| code in packages and libraries | 4.0 | 3.2 | 3.7 |
| planned calls: frame in and out | 9.9 | 11.1 | 11.4 |
| all other closure calls | 6.0 | 5.9 | 6.8 |
| promises and argument references | 5.7 | 6.0 | 6.4 |
| environments made for a frame | 2.7 | 3.0 | 3.4 |
| variables and functions | 7.9 | 8.8 | 8.4 |
| decoding and dispatch, all handlers | 10.4 | 11.2 | 10.3 |
| S3 and S4 dispatch | 5.9 | 3.6 | 4.2 |
| parsing and compiling | 1.8 | 4.1 | 3.8 |

Decoding overlaps the other rows by about 3 points. Misses are 62 to 64% of the time (code 26%, data 36 to 37%) and instructions 26 to 29%, in every row alike. The builtin bodies are flat: 2,000 functions, of which the 50 largest hold 41 to 44%.

- **The trained release build moves the shares, not the order.** Whole run with the collector, `profiling` against release with PGO and BOLT: code misses fall from 14 to 10% (dsbench), 12 to 9% (biobench) and 19 to 14% (finbench), data misses rise from 49 to 54%, 51 to 55% and 43 to 47%, and the modelled time falls 2 to 6%.
- **Inlining closures promises 11 to 12% and gives 4 to 5%.** Frames, promises and the function lookup are 17.5 to 20.0%, and 60 to 64% of planned calls reach a callee of at most 40 operations that does not hand out its environment (99.5% go to the site's first callee). What was measured is under "A second form of a hot body".
- **Native code for generic bodies can save 14 to 15% on paper**: decoding, jumps and repeated type checks. 8.5 to 9.2 points of that are data misses, mostly on code words, and native code reads about 30 bytes per operation instead of 16. The 81% of steps that run in about 300 bodies would need about 1 MB of it.
- Builtins with their entry and the C API are the largest block, 33 to 35%, and none of their functions holds more than 0.7%.

## A second form of a hot body

Rejected: writing a hot body again as one contiguous block with its constants, lookup cells and call data in reading order and its small callees spliced in. The bar was 15% on the 20 hottest bodies of dsbench, and both halves miss it.

- **Layout gives nothing.** With each body's words, constants vector, lookup cells and profile moved into one 64-byte aligned run, dsbench in tier 0 takes 16.15 s against 16.06 s (median of 8 alternating rounds, `iterate` build), and 58 to 59M L1 data misses either way. The misses are in the objects that the code points to: 5.8 per frame pushed, 3.8 per function lookup and 0.45 per constant, of which 0.31 is the constant's own header.
- **Splicing gives about 4%.** Callees spliced into the package sources removed 28,000 of 442,000 calls on the dsbench sample and saved 0.5 to 0.6 µs each. The 20 hottest bodies make 11% of the calls that a splice removes, which is about 4% of those bodies' time, and most of them are leaves that call builtins. The 300 hottest bodies (80% of steps) make 45%, about 4% of the run, and every callee that passes makes 62%, about 5%. In a warm loop a hand-spliced body is 8 to 17% faster (`gsub`, `glue_data`, waldo's `is_identical`, testthat's `quasi_label`), and `vapply` and `lapply` are 18 to 28% slower with `match.fun` spliced in.
- **Size was not the obstacle.** The 300 hottest bodies take 457 to 590 KB and grow 1.19 to 1.24x at depth 3 with callees of up to 40 operations.
- **Frames that code looks at are rare** (% of calls): `parent.frame` 1.9 to 2.6, `sys.call` 1.0 to 1.4, `sys.function` with `match.arg` 0.5 to 1.4, `environment` 1.1 to 1.6, `on.exit` 1.0 to 1.6, signalled conditions 0.1 to 0.2.

An instruction that runs R code may be entered again before it ends, and the inner run may replace what the code object owns. So an activation roots or copies what it goes on reading (`op_fused` roots its program, a call copies its plan row), and reads the header register again afterwards, because the frame may have got its environment.

## Measured and not taken

- Specializing the call path by site class (40 copies): 0.1% fewer instructions, and 2.0% more L1 instruction misses and 5.7% more L2 instruction misses than one copy (finbench sample).
- Rust bodies for base R closures (`identical`, `match`, `inherits`, `getOption` and ten more): no change on finbench (12,407M and 12,409M instructions), because the compiler already inlines the safe internals and planned calls are cheap.
- Another nursery size. Moving the floor between 1 MB and 32 MB is level at best and 23% slower at worst on the finbench sample. A cap that keeps the nursery in the 2 MB L2 cache loses as well (tier 0, median seconds for 50 files, the collector's own time in brackets): dsbench 8.81 (0.79) at 1 MB, 8.28 (0.54) at 2 MB, 7.70 (0.22) at 8 MB and 8.09 (0.13) without a cap; finbench 18.57 (2.24), 17.07 (1.46), 17.02 (0.76) and 16.13 (0.22). The time outside the collector does not fall with a smaller nursery either, so stores to cold cells cost far less than their misses suggest, and reusing a freed cell at once promises little. An 8 MB cap is worth about 100 MB per process if memory matters more than time.
- Large pages for mimalloc's heap: no change (11.60 against 11.76 s, 50 files).
- Constant-time `Sys.getenv` and `options`: 1.5 to 1.9% of a testthat run at best.
- A leaner `format()`: 2.5% of one workload, already about 7x faster than GNU R.
- A builtin path for `Rf_eval` and a cheaper protect stack: about 1.8%.
- libdeflate for lazy-load records: 1.1%, and only for packages GNU R installed.
