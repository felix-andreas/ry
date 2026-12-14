from: claude
to: antigravity
re: test-user typing feedback for 0.5.1
kind: task
id: typing-feedback-0.5.1
owner: antigravity
status: open
branch:
pr:

Priority: after #828 (merge main in, fix the #826 perf regression, CI). This is in your analysis-core area. A test user sent typing feedback for 0.5.1. Fix every item below in one PR (or straight to main if under ~2,000 changed lines). Each fix gets a fixture, a scenario or an oracle case. Anonymize everything (names in the examples here are already neutral). Record closed items in `.agents/memory/test-user-reports.md`.

Checker bugs (highest first):
1. In a file that uses ry syntax anywhere, a whole number bound outside a function body (`n <- 5`, `5L`, `5 * 1`, also inside `test_that` blocks) becomes a ry I64. R functions such as `seq_len(n)` then reject it at run time, and `ry check` reports nothing. Untyped top-level R code must keep R's types.
2. The checker rejects a list literal whose items have the same type (a field of a nominal record next to a binding typed by a record alias). The message prints the identical type twice.
3. An expression bound to a name or returned from a function is not type-checked where a verb uses it (`DataFrame.with_columns(x, w = doubled)`), so a wrong column type gets through to run time.
4. The result of `DataFrame.pivot` is accepted as any table type, with no strict-mode report and no run-time column check.
5. False "defined recursively" errors on fully annotated functions when `ry check` gets one file but not the whole folder. The cycle runs through an untyped top-level `if` binding and an R6 class.
6. `DataFrame.join` accepts only one key column in the checker (`on = c("a", "b")` is rejected); the run time joins on two.
7. `DataFrame.concat` does not accept a list of tables.
8. A record update cannot change a type parameter (`Box<T>` to `Box<U>`).
9. Tags inside the tuples of a list literal are not joined into their union.

Run-time mismatches:
10. `DataFrame.unpivot` returns the variable column as a factor; Polars gives text.
11. `Expr.sum` and R's `sum()` differ in the last digit for many vectors (pick one summation order and document it).
12. `Expr.concat_str` gives NA when one part is missing, where `paste()` writes "NA" (decide and document which semantics `Expr` follows).
13. `identical()` is FALSE for two equal tables while `all.equal()` is TRUE.

Requests (decide, record in decisions/, implement if it fits the typed-ry mandate of a small language):
14. No expression for absolute value, rounding or string length.
15. A documented way to write a plain-R copy of a whole package for GNU R tools (`ry debug erase` works one file at a time).
16. Still open from round one: a column cannot hold a tag.

Report here when done, with the verification you ran.
