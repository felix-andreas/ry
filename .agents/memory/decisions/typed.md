# Typed ry

## Settled by the user

- **The bar is 2x Rust's time or better**, as the typed suite's geometric mean.
- **`--aot` asks for ahead-of-time compilation**: `ry run --aot main.R` compiles before the program starts, `ry build --aot` and `ry install` compile into the installed package, and `ry build --aot --exe main.R` writes one executable.
- **There are no row variables.** An open tag union cannot pass unlisted tags through with their types.
- **An R list does not convert to a record at a call.** The conversion would be implicit, checked deep inside a call, and a second route beside `List.from_r()` and `Num.from_r()`.

## Values and boundary

- **`NA` has no ry value.** `List.from_r` fails on it, `List.from_r_or` replaces it and `List.from_r_missing` returns `Result`s. A lenient conversion is the silent `NA` that the boundary exists to stop, and a mode argument would make the result type depend on a value.
- **A checked conversion widens as R coerces and fails on anything else**, in the interpreter and in compiled code. Failing on every difference in storage stopped correct programs, and recompiling for the arriving type is a second path that only wrongly typed programs use.
- **Arguments written in R are reported when unforced, never forced at the boundary.** Forcing would change the order of effects and run arguments that the function never uses.
- **A global is read where the code runs.** Converting it at compile time misses a rebinding.
- **`List.sum` adds in order in double precision.** Matching `sum()`'s long double kept the sum off vector registers, and a vectorized order would need the same lane layout in the interpreter, the kernels and a user's loop.
- **Strings sort by the interpreter's collation, read per call**, because a failed native call is run again in the interpreter and the tiers must agree.
- **An `Array` is the one storage of a ry list.** A second representation solves nothing: ownership was the problem.
- **A native call that gives up is replayed from where it stopped.** Running it again repeats effects, and a copied closure loses its signature.

## Compilation

- **A wrong whole-number range is a miscompile.** Each rule follows what the backend emits: a length keeps its type's whole range, and a logical is not assumed to be 0 or 1, because C code can store another true value.
- **Ranges are computed on the typed form.** The SSA form would have to recover types and checked operators.
- **Boxes are removed by treating variables as variables.** Requiring one dominating construction missed values built on both arms of an `if`.
- **The typed code file is position-independent with one table per process.** Patching addresses makes pages private, a pinned register costs every function, and session code needs its own mode because its memory is not near a table.
- **A layout change bumps `file::VERSION`.**
- **A call to a function that is still compiling goes through a code cell**, one load per call. Compiling recursive groups as a unit needs the call graph before lowering finds it.
- **`--aot` compiles what a script defines, not every parsed file and not `source("...")` strings found by scanning.** The first compiles closures that nobody binds, and the second misses computed paths.
- **Helpers of a kernel compiled per processor feature are `#[inline(always)]`**, or they are compiled without the feature. The step of an array walk is out of line and `next` inline, or a row read is 50% slower.
- **An empty list settles its item type at first use.** Passing the checker's type down needs a second description of types in the runtime.
- **Splitting on one byte scans a word at a time.** `memchr` costs more per call than short fields save.
- **A name that two branches set to different layouts is refused.** R reads it after the join, and only a flag per variable could say which one holds.
