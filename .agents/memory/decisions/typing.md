# Checker, syntax, analysis core and editor

## Settled by the user

- **The type system is Hindley-Milner and fast to check.** Admit only features that keep inference to unification over the existing constraints, decidable and near-linear. Type classes, traits, general subtyping and any search over a program-wide constraint set are out, and so are operator-specific constraints (`T: Add<T>`), which are traits by another name (`development/design/open-questions.md`).
- **ry has no macros**, and nothing generates code before checking.

## Inference

- **Variables are mutable slots, and branches join to a union.** A fresh binding per `<-` was unsound: `x <- 1L; if (f) x <- "two"; x + 1L` checked clean.
- **A union with several members comes from joins and annotations, never from unification.** A flexible argument commits at its first use, in program order, which only decides which site is blamed.
- **Overloads are a short ordered probe.** They exist because R's coercion table needs them: `abs(TRUE)` is an integer. A growing number of them means building promotion or shape features, never traits. Picking "the most specific" overload was rejected (ten more false reports).
- **When a call's fits disagree, the result is unknown**, not a union, which turns silence into false operand errors.
- **`Record`, `DataFrame`, `LazyFrame` and `GroupBy` types may end in a declared row `..R`; `list`, `Tuple` and tag unions take none.** Openness is always written, because implicit width subtyping would hide record typos, the most common record finding.
- **Two open operands of a comparison stay two types.** R compares across types, and unifying them made `keep(as.Date(x), "2019-01-01")` a `Date | character`. A ry value checks the pair at the call.
- **An operand is never constrained to `numeric` by a comparison**, which leaked into callers. The cost is that `while (n && out)` makes a counter `logical`.
- **Calls follow R's laziness**: a missing argument that is never read is no error. A conditional write of a formal covers only the paths that run it, and no report is made for the others.
- **`NULL` is not the type of an absent field.** It spreads into false errors.
- **A type past the size limit becomes `Unknown`**, never an invented recursive type. A recursive group widens an export that keeps growing. Lowering the limit does not help, because it bounds one type and not the rounds.
- **A shared subtree is resolved once.** A walk with a depth cap took 397 million steps against 4.2 million and left deep types unexpanded.
- **Reaching salsa's cycle recovery is a bug.** Cycle members are never backdated, so restoring one panics.
- **An undeclared type name errors at the reference and then behaves as `Unknown`.** The gate lists what to skip (`Unknown`, `Any`): a list of what to check silently skipped nominal types.
- **ry's containers are covariant** because they are immutable.
- **`Reduce` with a named function folds it.** Making the callback's parameters optional rejects callbacks without defaults.
- **`numeric` is closed under arithmetic and `arithmetic` is not.** A class with only `Math` or `abs` methods is therefore rejected by an `abs` wrapper.
- **`ifelse` is the union of its branches**, and an all-`NA` logical is converted where text is declared, because compiled code would otherwise see logical storage.
- **A fold over an open accumulator gives `Promoted<T>`.** As a constraint on `T` it retyped every other use of the parameter.
- **A top-level literal settles in its own statement**, because each statement is its own item. It is a ry value in a strict file only. Letting any ry syntax or ry type in a file decide it was rejected: one typed function made `n <- 5` an `I64`, and `seq_len(n)` far away failed at run time.
- **`@elementwise(x)`** exists instead of a shape variable, which every renderer, parser and unifier would carry for one fact.
- **Purity is declared, never inferred.** One added `cat()` would change every transitive caller's interface.
- **The checker presumes R code is correct where R leaves the question open.**

## Names

- **An `import(pkg)` without stubs silences every unresolved bare read in the package**, because its exports are unknowable.
- **A called name is looked up as a function.** Probing by unification fails, since an open variable unifies with any function.
- **data.table awareness activates on inputs only**, or naming, stubs and naming form a cycle.
- **A project's `%op%` is a call unless it quotes an operand.** The tree keeps it binary, because `%<-%` and `%in%` read that form.
- **Windows-only exports resolve everywhere.** A check does not know where the code will run.
- **A rename is refused when a parameter's function is stored in a field whose reads cannot all be traced.** That is not a miss to fix.

## Syntax

- **Inline annotations are a superset of R.** `declare(type())`, `let x: T`, `x <- v :: T`, `function(x): T`, `@type Name = T` and `newtype` were rejected: a run-time call per binding, a keyword, the namespace operator, or a second word for one idea.
- **Stub files are `.Rtypes`**, a suffix no R tool claims.
- **The signature is resolved in the syntax crate**, because the runtime lowers code that the checker never sees.
- **Messages are lowercase and end without a full stop.** Two shapes would need a judgment per message that no test can hold.

## Incremental analysis

- **A check reads per-name and per-item queries.** A project-wide set of names lowered every file before the first check ended, a per-file set re-checked the file on every new name, and a memo per looked-up name cost 100,000 memos and 18 MB for names that nothing binds.
- **A file's check names only what its interface reaches.** With groups from a whole-project graph, a one-file check took 2.3 s instead of 0.25 s.
- **A setter that names no durability keeps the current one, and salsa never backdates a memo whose durability drops.** One such drop re-runs every item check on the first edit. Measuring tools set the server's durabilities, or they measure something else.
- **An item's stamp is not a hash and is not in a value other items read**: a collision keeps a stale tree, and a body edit would re-run readers.
- **Types and names are never swept.** Literals have no type of their own, so the universe saturates. Literal text is never interned.
- **A per-item store for types with variables was rejected**: they leave the item through editor facts and diagnostics.
- **bumpalo's `allocator_api` feature stays off wherever Cranelift is linked**: with it, `regalloc2` does not compile.
- **Salsa's version is pinned.** Its API breaks several times a year, and a fixpoint that does not settle panics at 200 rounds, which is a bug and never a fallback.

## Editor and lints

- **Style lints are opt-in (user directive).** On by default: lints for code that is probably wrong, and the warnings the mandate asks for.
- **Only the `.lintr` at the project root applies.** `line-length` is the only layout lint, since the formatter never splits lines.
- **`# ry: expect(code)` reports when its finding is gone.** `nolint` and `allow` never do, because existing comments were written without that promise.
- **Completion demotes names whose declared type cannot fit and never promotes.** Promotion put inferred helpers above `is.na`. Ranking by words shared with the enclosing function lost six to eight points at two characters.
- **A call-hierarchy item answers only in its own document**, whose ranges it holds.
- **The Zed extension has its own version.** The VS Code extension carries the command's version without a prerelease suffix, which the marketplace rejects.
