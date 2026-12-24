# Compatibility: builtins, C API, packages, R versions

## Native code in place of R code

- **data.table is a normal package (user directive).** A bridge that answered its `[` from ry's engine got 74 of 1,028 answered queries wrong in a differential (lost warnings, missing errors, NA bit patterns). Routing its `fread` to ry's reader was slower as well: converting columns to R vectors costs more than the read.
- **Make the primitives fast first.** Measure the R body on ry against GNU R and fix each slower primitive. Native code covers only what remains.
- **A native port keeps what the R body shows.** Code run by forcing an argument inside an inner function sees that function in `sys.calls()` (`as.Date.character` forces `x` inside `charToDate`).
- **The methods package's caches replicate GNU R's quirks**, because its state must `serialize()` identically: `.recacheSubclasses` overwrites every member's extension of a union, and `cacheMetaData` drops duplicate generic names but not their packages.
- **`new()` copies the prototype shallowly.** C code that writes into a slot without `MAYBE_SHARED` would change the class prototype. Such code breaks on GNU R too when the slot came from a shared value, and a deep copy per object was too dear.
- **Wrappers that read their own frame are not inlined** (`parent.frame`, `sys.call`, `eval`, `get`, `exists`, ...). Together they are about 1.1% of a testthat run.
- **An entry that evaluates the argument expression itself was rejected**: it would have to prove the evaluation unobservable.

## Numbers

- **Results match GNU R bit for bit**, so no kernel contracts to a fused multiply-add, and a faster matrix product keeps each entry's sum sequential.
- **Long doubles are computed exactly**, on the x87 where its precision is 64 bits, with a software model about 10x slower elsewhere (Windows sets 53 bits).
- **A constant base goes to C's `pow` through `black_box`.** LLVM rewrites `pow(16, y)` to `exp2(4 * y)`, whose last bit differs, and `smooth.spline` amplifies it into another fit.
- **`nlminb` with every variable on a bound** reads an uninitialized value in GNU R's build. ry stores that value, because every neater one gets a case wrong (`stats__nlminb_port_paths`).
- **An AVX2 double kernel was rejected**: 15 to 25% slower end to end on 10,000 elements, although faster on small chunks.
- **Fused vectors as lazy ALTREP objects were rejected**: every reader would materialize them, and the time a warning appears would become visible.
- **Hash tables for `match()` start large.** Starting small and doubling cost about 100 instructions per element.
- **Lazy-load records in xz use preset 6**, because GNU R decodes them with that preset's dictionary size.
- **`perl = TRUE` is PCRE2.** Translating patterns into another engine never matches its backtracking or messages.
- **Removing directories on a background thread was rejected**: no gain on the corpus, and a join before every fork.

## Behavior that looks optional and is not

- **The presented R version is that of the base package the runtime runs.** With C at 4.6 and R code at 4.3, rlang breaks.
- **Valid UTF-8 is marked UTF-8 even when a caller asks for "unknown"**, because strings intern by pointer.
- **Only the user-visible `as.double` keeps a sequence compact.** A builtin's own coercion that expands later, while it holds unrooted results, crashed.
- **`dyn.load` refuses GNU R's own base libraries**, `tcltk.so` included. They read R's object layout.
- **`stdout()` is the current sink target**, and connection 1 is never redirected. A sink's connection is a collector root. A connection's `conn_id` is checked only for non-NULL, because curl stores its handle there.
- **`attach(env)` attaches a copy** and leaves the original's enclosure alone.
- **`Rf_setAttrib(R_NilValue, name, R_NilValue)` succeeds**, which data.table relies on.
- **`R CMD INSTALL` of a directory copies the shared objects back into `src/`**, which `pkgbuild` expects.
- **`sort.list` is never an S3 method of `sort`.**
- **`Rf_rnbeta` is exported** although GNU R does not define it, because Rcpp refers to it.
- **A loop accepts a `break` from another call only when GNU R's compiler would give it a context**: its body calls `eval`, `evalq` or `source`, or writes `break` inside an ordinary call.
- **A foreign call appears in a traceback only where GNU R's AST evaluator made it.**
- **Error checks follow GNU R's order and wording**, because packages compare them, and a lenient fallback hid a real dispatch bug.
- **Accepted differences:** `fisher.test` computes the p-value where GNU R's hash gives up; `gsub("\\b", ...)` skips TRE's second match after an empty one; a bytes string pads by its escaped width; `pf(x, 1, 1, ncp = 20, lower = FALSE, log = TRUE)` is the more precise value, as are noncentral densities; a warning may name another call when a builtin runs through a computed function; GNU R's "long vectors not supported" for a value that is no vector; its 5- and 6-byte UTF-8 forms; a factor compared with an object of another class, whose codes GNU R reads as doubles; names it keeps from an unnamed temporary times a one-element array; the digits of `as.symbol(<double>)`, which it takes from the last `print()`; `as.POSIXct()` of an hour that a clock change repeats, which depends on GNU R's previous conversion; `gregexpr("", x, perl = TRUE)` on non-ASCII text and `strsplit(x, "^")`, where GNU R is wrong.

## The C API and native packages

- **Jumps never cross a Rust frame.** API callbacks run from C, and variadic functions are C. Wrapping every function in C was rejected: two copies of each signature for no safety.
- **A direct entry point (`fast`) must not raise, warn, run R code or call native code, and declines before it changes anything.**
- **`xerbla_` raises for a package's call and returns while ry's own Fortran call is active.**
- **The routine list of `.Call` is read on every call.** It is a mutable R value, so a cache needs a guard on its identity and elements.
- **`NORET` is `[[noreturn]]` only in C23**; clang rejects it in Rcpp's declaration.
- **BLAS and LAPACK are linked by versioned file** with `-l:file` on the command line. `gold` rejects that in a linker script.
- **On macOS, a flat namespace, `DYLD_INSERT_LIBRARIES` and rebuilding every package were rejected** in favor of rewriting a copy of the binary. An absolute path does not fit in place of `@loader_path`.
- **There is one serializer writer.** A second one drifted (no version 2, no reference hooks) and gave digest wrong hashes.
- **ALTREP elements go through the class methods in one access path**, so that none of about 370 call sites can read raw storage.

## Packages and loading

- **ry's per-package data never lives inside the package**, so both runtimes load identical bytes and shared libraries are never written. Rebuilding a stale image at load was rejected for the same reason.
- **The runtime is never chosen by failure.** A fallback hides what a transition must show.
- **The analysis finds the library by a fixed rule and never evaluates `.Rprofile`.**
- **ry has no package manager of its own.** If one comes, it reads and writes `renv.lock`.
- **A `libR` built from other sources is refused.** `Cargo.toml`, the lock file and the compiler version are left out of the comparison.
- **A load defers S4 definitions, and forcing them on any member lookup was rejected**: `methods` calls `is(NULL, ...)` all the time. A persisted metadata cache was rejected as derived state across processes.
- **The strict load check uses the check record, and a verdict-only pass was rejected**: lints configured as errors count, and it would save 0.3 of 5.3 CPU seconds. Before the verdict, imports may load, and this package's own effectful code may not run. A test's `library()` of an undescribed package makes package reads tolerated, which a check of the package alone never sees.
- **A release is one `ry` file with the runtime embedded.** A section written after linking needs object rewriting per platform.
- **Stale R homes in the build cache are pruned only by their own build**, or builds sharing the cache delete each other's.

## Test workers

- **`ry test` forks its workers.** Long-lived callr workers cost the relay and one start each, and a fork per file repeats the warm-up. Refusing `mcfork` breaks `mclapply` code that never touches a thread pool, and counting threads is useless because cli always has one. A child has no pool threads, so work broadcast to the pool must be skipped there.

## The oracle

- **The recorded suite names its GNU R build.** A tolerance was rejected, because iteration counts and warnings move and not only digits. A GNU R killed by a signal skips the case, and a crash of ry always fails it.
