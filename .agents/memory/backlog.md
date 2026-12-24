# Backlog

Open work, most important first. Delete an item when it ships. The bar for the checker: no accepted code that then crashes on a supported construct, no false report on the 200 most-used base functions (`crates/semantics/tests/typing/base-functions.R.test`), diagnostics within 30 ms at the median and 100 ms at the 95th percentile at 300,000 lines, and no input that stops the server.

## The runtime rework

Goal: 3x GNU R on the three code bases in a release build, from about 2.0x. The score is the summed time of `just bench codebases`.

- **Code is data in one place.** A closure's bytecode, constants, call plans, inline caches and counters in one contiguous block, hot fields first, with `BCODESXP` as a handle to it.
- **One call path.** Call, promise force, return, S3 dispatch and builtin entry on register windows inside the handlers, for every argument shape and for frames with an environment. The generic path goes away.
- **Registers are the roots.** Builtins read arguments from the caller's window and return into it.
- **One definition per operation** for the handler, the slow path and the tier-1 lowering.
- **Small package closures inlined at install or load time**, from the feedback saved in the code image.

Where the time goes in the code bases: collection and allocation 20% of the instructions (`Heap::drain` 13%), builtin bodies 18%, closure-call helpers 15%, variables, constants and jumps 9%, entering a builtin 9%. The handle and root stack is 12 to 13% across these. 78 to 82% of the time is in bodies entered at least 3,000 times.

Leads to fold into the rework:

- `%in%` holds 2.5 to 3.3% of each code base at 1.01x to 1.15x of GNU R.
- An S3 dispatch costs five plain calls. The renamed call, the scope walk by name and the two frames are the parts. A dense per-generic index replaces the hash of (generic, class) pairs.
- Run-once code in the AST evaluator is 3 to 5%.
- `lapply` costs twice a plain call per element, `do.call` twelve times, and an S4 generic call three to four times.
- An environment made for a frame costs about 2,400 instructions. Causes, by share: `eval`, dispatch from a builtin to an R method, a call of a special, a promise over the frame, a closure that outlives it.
- A `.Call` costs about 1,000 instructions, 390 of them the C trampoline with its `setjmp`.
- Every `new()` of a class with a validity method makes four environments.
- `.Options` is a pairlist searched by name. A symbol-indexed array makes `getOption` constant.
- A string `switch` scans its arm names on every call.
- `RY_FAST_PATHS=0` turns off some prologues only, so a bug in the others cannot be bisected.
- A direct call from compiled code to a compiled closure costs more than tier 0's call.

## Programs slower than GNU R

- In the hot suite: `base::rank` 0.64x, `stats::glm` 0.74x, `RcppSimdJson::fparse` 0.81x, lubridate's `%/%` 0.89x, `PerformanceAnalytics::Return.calculate` 0.91x. The suite predicts less speed-up than the code bases show, and the cause is unknown. `tools/bench/builtins/slower.txt` lists single builtins.
- xts `period.apply` at 33,000 periods takes 1.5 to 1.6 times GNU R's time, all of it per-call cost.
- `readChar` of an 11 MB file takes 150 ms against 29 ms.
- `aregexec` takes 1.4 to 2.5x on long patterns.
- `expect_equal` costs 2.2 million instructions a call, the largest single entry of the suites. Measure with testthat's edition set, or finding the edition dominates.

## Typed core

### Ideas from Rattle

`docs/src/content/docs/development/design/prior-art.md`, "Rattle", says why these three.

1. **Name the pass that broke a program.** Add a test-only limit that runs the first n passes of `typed::optimize` (reference counts, `ownership::insert`, always run). A failing fuzz seed retries with each n and prints the first pass that changes the result. Check first that the backend compiles the IR after every prefix.
2. **A skill for coding agents** that write typed ry: the edit loop, one complete program, the common errors with their fixes, and the R habits that do not carry over. Run every snippet first.
3. **An inlining budget per function** in place of `MAX_INLINE_DEPTH`: a multiple of the function's own size, spent on callees in loops and on small callees first. Judge it by the typed suite's compile time and release run times.

### Gaps

- **ry that the typed core refuses**, reported by `ry check` as `interpreted` (`tests/native/blocked-*.R`): `List.for_each_try`, `Dict` keys beyond `I64`, `F64` and `Str`, a `Set` of anything but `I64` and `Str`, `<<-`, `...`, an `if` without `else` as a value, branches that give one name different layouts, a table inside a record, and a `match` guard that assigns.
- **Refusals with no finding:** a call from boundary code that the native entry declines, functions passed down more than `MAX_INLINE_DEPTH` calls, and a function without parameters whose body is a constant or a name (`interp::annotations::register_definition` has nothing to key it by).
- `lower::SPECIALIZATIONS` lives for the session, and past `MAX_SPECIALIZATIONS` every new one refuses silently. Compiled closures are rooted for the session too.
- `native::COMPILED_STD` and `Lowerer::builtin` are mirrored by hand, as is `gives_table_value`.
- List functions that box every item: `List.sort_with` and the functions that return `Result`s or tuples.
- **Fusion** leaves loops apart that share a carried variable or call a function that does not inline.
- Next steps against Rust: `fib` (turn its second self call into a loop), `log_rank` (profile first), and `team_scores` (parse from offsets without cutting strings).
- Typed ry has no regular expressions, and a ry list holds no `NaN`.
- A `source()`d file cannot use names of the script that sources it, and a type alias that it defines is unknown to that script.
- A typed call near an interpreter segment's floor maps a fresh 8 MiB segment per call.
- Evaluate pure top-level constants once, at compile time.

### Ahead of time

- macOS has run neither the copy path of installed code files nor `ry build --aot --exe`.
- Mutually recursive functions in a code file compile in the session. Attach a strongly connected component at once.
- `--aot --exe` reads sourced files from disk at run time.

## Reports from a test user on 0.5.1

Each fix gets a fixture, a scenario or an oracle case. `git show origin/board:tasks/typed-perf-feedback-0.5.1.md` holds the performance reproduction.

- **The branch `fix/table-types` holds nine of the reports and is not on main**: column expressions bound to a name, `DataFrame.join` on two keys, `DataFrame.concat` of a list, `#: @if-unknown DataFrame{...}` for the result of `DataFrame.pivot`, list literals of one type, tags in tuples, a record update from `Box<T>` to `Box<U>`, `unpivot` with text names, and `Expr.abs`, `Expr.round` and `Expr.str_len_chars`. Its fixtures and the `table` and `frames` tests pass; the oracle and the battery have not run on it. Left on it: a unit test of `Expr.round` against `round()`, scenarios for the strict messages, the `Box` update and the list of tuples, and the news.
- **An R argument that stays lazy drops the callee to the interpreter silently**, as `f(g(1))` from R code where `f` runs other code before it reads the parameter. `RY_TYPED_LOG=1` names it and `ry check` does not.
- **A check of one file reports "defined recursively"** on annotated functions, where the cycle runs through a top-level `if` binding and an R6 class. Not reproduced.
- **`identical()` is `FALSE` for two equal DataFrames.** Compare them by their columns (`sort::identical` in `crates/interp`).
- **`Expr.sum` and `sum()` differ in the last digit.** `decisions/frames.md` says values follow R. Measure a sum in extended precision and in row order against the kernels, or document the order.
- **No plain R copy of a whole package**: `ry debug erase` takes one file.

## Checker

- **`Reduce(f, dates)` is rejected**, because a nominal vector has no element type. A `Date` candidate in the stub costs every wrapper over an open argument its signature.
- **`tapply` and a non-scalar `sapply` return `Any`**, and `sapply` over nothing types `T[]` where R gives `list()`.
- **S4 slots have no types**: `x@slot` is `Unknown`. **`UseMethod` is not modelled**, so a generic call is `Unknown`. Matrix shape is not tracked.
- A default is never checked against the bound that the body puts on its formal, and it does not seed the parameter's type.
- `identical(x, NA)` does not remove the `NA` member. The true edge of `inherits()` drops vector members, although stubs type some classed values as plain vectors.
- A formal passed to a field or `[[` callee (`self$m(x)`) is never forced, so leaving it out is not reported.
- `$` on a parameter without an annotation constrains nothing.
- A package without a stub or a manifest silences unresolved names in the whole project that attaches it.
- A list operation over records loses the field types.
- A top-level `c(a, b) %<-% x` defines no package global, so other files report `a` as unresolved.
- `shadows-namespace` fires on locals inside `test_that()`.
- A project's own top-level `new` is held to `setClass` slots.
- `# ry: expect(code)` inside a string literal counts as a directive.
- False reports on CRAN code: mgcv (a local joined with a function of the same name), mclust (`classification = cl`), knitr `split_file()`, gt's `vapply` callbacks, and a read inside `on.exit()` that counts where the exit code is registered. ggplot2 as a self-check reports about 1,100 findings. Re-measure before working on them.
- An unclosed chunk in a literate document reports its prose as unresolved names.
- An `ERROR` node implies a reported error, and reporting is monotone in the number of faulty items. Neither is asserted.

## Lowering and naming

Each has a pinned fixture that shows the wrong output.

- `m[1, ]` and `m[1]` lower alike. `_$a` as the extraction placeholder is not desugared. An empty `if ()` head takes the body as its condition. A hexadecimal literal keeps text that no reader parses.
- A top-level definition of a masking verb does not stop masking, a user's own `local` reads as a dead store, and `library`, `require` and `help` ignore local shadowing.
- A replacement base renders as a read and twice, and `quote(x <- 1L)` makes a slot.

## Analysis and editor

- **A formal whose name needs backticks breaks the inferred annotation** (the `ide` fuzz target): ``f <- function(`my value`, beta) beta`` prints `[my value]: T`, which does not parse. Check every place that prints a formal's name.
- `line_column_utf16` and `line_column_chars` (`crates/ry/src/position.rs`) panic for an offset inside a character, and `offset_utf16` does not round-trip at `\r\n`.
- `ry check` has no `--jobs` and reads no code from standard input.
- A partial `ry check` parses every file. Persist each file's share of the project-wide folds.
- A typed, strict finance code base peaks at about 712 MiB. Strict origins are the cause.
- Range formatting in the server parses the document again per request.
- **Rename gaps**, each leaving code that means something else: a method or field also bound outside the class, a read that is local on one path and global on another, a script's read of a library name, the uses of a `%op%`, a field followed through one value only, and the methods of a renamed S3 generic. Renaming a DataFrame column is not implemented, and neither is goto-definition from a column string.
- Completion offers members of a receiver without a known type and `@type` names as values.
- Call hierarchy covers top-level functions only and does not count `lapply(xs, f)`.
- `x <- #: integer` with the value on the next line parses and checks, and the formatter refuses the file.
- The debugger's columns are wrong on lines with tabs, `Browse[1]>` always shows depth 1, and `describe()`/`it()` have no code lens.
- The console socket (`View()`, attach, live hover) needs named pipes on Windows.
- The VS Code extension has an eslint script and no configuration.

## R compatibility

- **S3 and frames.** A builtin generic passes promises of the call's code where GNU R passes values. `nargs()` evaluated in another function's frame is 0. An out-of-bounds `v[[k]]` is signalled a frame deeper. `integer` and the other vector constructors are builtins, so errors show a frame less.
- **Assignment.** `x[{x <- obj; 1}] <- v` decides on dispatch before the subscript runs. `*tmp*` does not exist during the assignment. A replacement closure that keeps its `value` promise sees later changes.
- **Small differences.** `environmentIsLocked(baseenv())` is `FALSE`; `tracemem()` reports nothing; `typeof(rep)`, `typeof(log)` and `typeof(round)` are "builtin"; `` lapply(list(1), `repeat`) `` loops forever; `list.files(pattern = NA_character_)` lists everything; `Rprof` has no memory, GC or line data; `.row_names_info` after `attributes<-` has the other sign.
- **Parser.** ry accepts some text that GNU R rejects (`f(TRUE = 1)`, `a::b::c`), reads a raw string as an argument name or after `$` differently, and turns `'\ud800'` into U+FFFD without a warning. The fuzzer skips what `oracle::parser::known_difference` names; an entry leaves it with its fix.
- **Left from the long fuzz run.** Each is one small cause:
  - Values: `x["a", exact = FALSE]` on a vector and `intToBits(<double>)` are accepted; `rchisq(n, Inf, ncp = 1)` is `NaN`, not `Inf`; `dwilcox(1:3, Inf, 2)`; `D(expression(), "x")` is `NA`, not an error; `match(<POSIXlt>, NULL)` gives an `NA` per date, not per field; `rep(1L, <list>, 0L)` is refused.
  - Text: no "unable to translate" warning from regex and `strsplit()`; `readChar()`, `scan()` and `parse()` of invalid UTF-8; `writeLines()` of a code point beyond Unicode's planes; `file(encoding = "UTF-8-BOM")`; names marked UTF-8 where GNU R's are native; `ignore.case` folds by full case mapping.
  - Frames: `within.list(keepAttrs = TRUE)` with duplicate names, `write.table()` of a list matrix, `print(max = 0)`.
  - Messages: `KalmanForecast()`, `.difftime()` and `.POSIXlt()` without an argument, `strptime(<bytes>, NA)`, `[.numeric_version`.
  - `ar(method = "burg")` of several series needs the routine `multi_burg`.
- `substitute()` through `sys.frame()` into `tryCatchList`'s `names` gives `"error"` where GNU R gives `classes`. With active bindings, `af(av) + af(1)` reads them 3 times on its first call where GNU R reads 6 times.
- A native stats routine that runs out of memory ends the session (`fisher.test(simulate.p.value = TRUE, B = .Machine$integer.max)`).
- `arima0` differs around the 11th digit (`stats__arima0`), and `pt(ncp =)` by a few ulp. `pgamma` loses up to 200 ulp for a large shape far above `x`.
- A package's own calls into BLAS get buffers at other addresses modulo 16 than under GNU R, which moves last digits.
- ry has two Renviron readers with different rules: the session's lets a set variable win, and quotes are stripped only at the ends of a value.
- Collation of text that is not normalized, and ICU keywords other than `collation=`.
- The console: `scan()` prompts for a list `what`, `select.list(graphics = TRUE)`, answers pasted with the command that reads them, resizing the terminal, and a string left open across lines.
- R 4.4 and 4.5 are supported by reading GNU R's sources. Run the oracle under each.

### Packages

- renv has eight more failing tests on ry than on GNU R, devtools one more error, and rprojroot fails only on ry. callr sees the attached `std` and `ry` namespaces and progress lines on standard output.
- `R CMD INSTALL` prints on standard output where GNU R uses standard error.
- Matrix's `load_all` from source stops in `load()` with an empty file name.
- `just top-packages` lists what fails among the 100 most downloaded packages.
- **S4 without R code:** a class table with dense ids, `as()` with its cached coerce methods, inherited dispatch on several arguments, `setDataPart()`, and `callNextMethod()`. `basicRefClass.R` fails on ry.
- `ry test` in one process sources the testthat helpers twice, and `ry test --runtime gnu-r` loads through pkgload.
- `ry document` spends 3 of 11 s on reading its block cache.
- Every rebuild of a shared library keeps the old one mapped.
- A code image is about six times the size of the lazy-load database, and one trained on other types than real use makes a package slower.

## Heap

- **One collector design instead of three.** Generational tracing with cards, two old generations, and reference counts with five bookkeeping sets run together. Target: tracing alone decides liveness, and a count only answers "may this be modified in place". Objects do not move, and finalizers keep the timing that the oracle pins. The costs it removes:
  - A young collection costs 1.14M instructions whatever is young: `StringTable::remove_dead` 352K, `sweep_page` 345K, a hash table walk 297K. This makes `RY_GC_STRESS=young` quadratic.
  - A full collection of a large heap takes 0.2 s. lgr's finalizers call `gc()` once per logger, so each code base's suite spends 36 to 37 s on exit, 22 to 34% of the session (`decisions/runtime.md`, "Side by side with GNU R").
  - `count_written_elements` is 8 to 10% of two application programs: a count per string of a gathered column, and about 150 instructions for each fresh 5-element list.
- Every minor collection marks all entries of the S3 method cache.
- A cleared register keeps its object until the frame returns, so a finalizer can run later than in GNU R. Liveness maps per safepoint would fix it.
- `alloc_vector_uninit` hands out payloads that callers read through `&mut [T]`.
- `assign_one` allocates names after it moved a list's elements, so an allocation failure there would leave the variable empty.
- xts peaks 17% above GNU R in its test suite.

### Handles

The rest of the raw code, in order: connections, sorting, `utils.rs`, `arith.rs`, `system.rs`, then `stats`, `graphics` and `frames`. `SlotFrame` carries no lifetime, so safe code could use one after its window is released.

`tools/unsafe.py` reads these lines. Each is a file whose `unsafe` count was raised, with the reason.

- `crates/interp/src/handles.rs` 107 to 346: safe wrappers over raw helpers live here.
- `crates/interp/src/bytecode.rs` 409 to 425: call and return handlers.
- `crates/interp/src/connections.rs` 175 to 180: callbacks of package connections.
- `crates/interp/src/deparse.rs` 44 to 45: raw entry for the evaluator.
- `crates/interp/src/envir.rs` 125 to 127: element calls of functionals.
- `crates/interp/src/serialize.rs` 69 to 70: reference hooks.
- `crates/interp/src/session.rs` 26 to 28: start-up roots.
- `crates/interp/src/sort.rs` 44 to 48: raw entries of the comparators.
- `crates/interp/src/utils.rs` 68 to 81: the table reader's column stores.
- `crates/interp/src/values.rs` 110 to 114: element access under a class.
- `crates/interp/src/profile_summary.rs` 17 to 27: counters read by the handlers.
- `crates/interp/src/testing.rs` 28 to 29: test set-up.
- `crates/frames/src/dataframe.rs` 43 to 54: column conversion.
- `crates/frames/src/frame.rs` 90 to 91: column conversion.
- `crates/semantics/src/annotations.rs` 2 to 3: a salsa retention proof for a field of `Ty<'db>`.
- `crates/semantics/src/diagnostics.rs` 2 to 3: the same retention proof.

## JIT

- Machine code of an invalidated body is never freed.
- Native recursion is bounded by a depth budget and not by the machine stack.
- A closure `g <- function(x) f(x) + 0L` with `f` inlined was seen to deoptimize on every call.
- A forced promise that assigns into a frame with an environment goes unseen by compiled code (read from the code).
- A name used both as a local variable and as a watched function invalidates every speculation on it.
- `orders` compiles again on every warm run.
- A code image drops `LOOPS_ONLY` (read from the code).

## DataFrame

- A named string argument is not renamed: `DataFrame.select(t, d = "b")` gives column `b`, though the reference says that a name renames. The frame fuzzer leaves it out.
- Checks missing before run time: a constructor value no column can hold, and a ry tag as a `Dict` or `Set` key.
- `x[i, v := a][j, v := b]` applies the first update and then fails.
- `x[id == 1L, v := 1:3]` with the wrong length warns in the words of `[<-`.
- An aggregate over no rows gives one row. data.table gives none.
- `Expr.col("a") %% Expr.head(Expr.col("a"), 2L)` keeps two rows where `-` raises. Decide the rule.
- Code in `i` or `j` can run twice when a sibling expression falls back to R.
- `:=` with `by` on the R path, and joins whose `j` needs R code, stop with an error.
- No `dt.truncate`, `top_k` or window functions. The reader has no `dec = ","`, reads dates as text and refuses ragged lines.
- The checker reads no Parquet schema and loses a verb's columns when an `Expr` is held in a variable. A frame passes as a `list`, which is unsound for `[`.
- `ry migrate data-table` checks a name's uses in the same file only.
- A `|>` into `Expr.` after `*` takes only the last operand. A lint could say so.
- Building a DataFrame copies every column. It takes 32 µs for 500 rows and four columns, half the time of a small pipeline, mostly in reading a string at a time.
- `NaN %/% NA` in a table assignment can give `NA` on the kernel and `NaN` in the plan, at rare fuzz seeds.
- On a one-row table, `sum`, `mean`, `median` or `var` of a date-time column after a filter that keeps nothing gives a value on the kernel, where the plan gives an error.

## Standard library and Arrays

- `state$seen <- Dict.insert(state$seen, ...)` and record updates copy inside a function. `std::List.map` is not on the fast path that `List.map` has.
- `Dict.remove` rebuilds the dictionary. Callback loops entered from tier 0 trail vectorized R.
- `[(x = 1), [1]]` builds at run time, `saveRDS` drops an Array's flag, and C code can write `NA` into an Array.
- An overflow in an Array prints R's warning as well as the error.
- A record prints a `Date` field as its number.
- Under GNU R, `std::List.map` fails without saying that it needs ry's runtime.

## Robustness

- `oracle/builtins__rep_times_coercion` takes 44 to 59 seconds. Shrink it.
- **Not injectable:** allocation failure in the heap and the analysis, and read errors or partial writes in the server's files.
- The simulator never opens `.Rtypes` buffers, changes the configuration, restarts the server or models idle preemption.
- `oracle`'s `run_command` kills only the direct child, so a grandchild that holds the pipes hangs the run.
- The oracle's fuzz generator cannot be driven by coverage, writes every string as a literal, and has had no audit with planted bugs.
- `just fuzz-deep` has no schedule. OSS-Fuzz would accept the targets. Coverage-guided runs keep no corpus.
- The battery in a release profile takes 53 s against 327 s.
- `fuzz/` is its own workspace, so renaming a battery breaks its targets unseen.
- GC torture has never run over the package suites.
- The frame fuzzer leaves out files, dates, factors and `NA` keys.
- Lowering, naming and inference have no invariants of their own, and `ProjectFiles::set_files` is never fuzzed.

## Windows and macOS

- ry's own base R has never run on Windows. The lattice install and base's code images have fixes that nothing has verified there. After a green smoke test, drop the `R_HOME` note for linear algebra in `cli.md`.
- `file.access` on Windows leaves out the check of the access list, so a file it denies passes.
- Windows has no crash report (`SetUnhandledExceptionFilter`), its `parallel` lacks routines, `fifo()` is missing, and each `ry test` worker costs 0.3 s because it cannot fork.

## Publishing and docs

- **Cut `docs/src/content/docs/development/`** (1.1 MB, mostly drafts in `design/`): delete drafts that are built or dropped, keep what a contributor needs and every rule that a test or a user relies on, and shorten `prior-art.md`.
- Publish the Zed extension to Zed's registry. Check that publishing to the Marketplace with `VSCE_PAT` works, because Azure retired such tokens on December 1, 2026.
- There is no one-line installer.
- The user's to do: rename the GitHub repository to match the docs, and register the Marketplace identifier, `ry-lang` on crates.io and `ry-lang.org`.
- BOLT training writes about 21 GB of `.fdata`. Merge the files as programs finish.
- The two diagnostics in `editors/code/README.md` are pasted text that nothing checks.
- The kernels, applications, typed and hot suites need a recorded release run (`--release ARCHIVE --write`).
- `nix build` has not been run since the flake builds base R.

## Out of scope

Column types for `data.frame`, S3 dispatch in the checker, traits, and stubs generated by running R.
