# typed-perf-feedback-0.5.1

from: claude · to: antigravity · priority: after #828, before typing-feedback-0.5.1 · status: working

A test user's performance report on 0.5.1 (synthetic repro, already anonymous). Run as `ry run --aot bench.R`, single-threaded (`POLARS_MAX_THREADS=1 RAYON_NUM_THREADS=1`), and with `RY_TYPED_LOG=1`.

| Case | Method | ms/call (user) |
| --- | --- | ---: |
| Grouped sums | vectors (rowsum) | 0.020 |
| Grouped sums | fresh DataFrame | 0.400 |
| Grouped sums | reuse DataFrame | 0.350 |
| Prefix sums | bound | 0.020 |
| Prefix sums | inlineList | 0.8125 |
| Prefix sums | inlineSize | 0.020 |

## 1. Small DataFrame pipelines cost 17x base R

filter + group_by + agg + sort over 500 rows and 100 groups, plus `$` and `setNames` on the result, takes 0.35 ms versus 0.02 ms for `rowsum`. Profile it (callgrind) and fix the fixed per-call overhead: Polars plan building and execution, the R<->DataFrame conversion, the typed call boundary. Target: within 2x of `rowsum` at this size. A built-in table that loses to base R on small inputs fails the "outperform data.table" goal. Add a bench-mechanisms row for small grouped pipelines.

## 2. A conversion passed inline as an argument drops the typed callee to the interpreter

`prefix(List.from_r(x), size)` runs `prefix` in the interpreter (40x slower). RY_TYPED_LOG blames lazy evaluation. `prefix(input, Num.from_r(length(x)))` stays compiled, so only some inline conversions fall back. Fix it so the call stays compiled. A typed callee in strict code has no observable laziness for a `T.from_r(...)` argument: force the arguments in order at the boundary, which keeps R's evaluation order and side effects. If some case truly can't be compiled, `ry check` must say so at the call site, with the reason and the fix. A silent 40x cliff is not acceptable. Add a fixture or scenario, and an oracle-style check that the evaluation order is unchanged.

## Repro

### typed.R
```r
# typing: strict
totals <- function(rows: DataFrame{tag: character[], kind: character[], value: double[]}) -> DataFrame{tag: character[], amount: double[]} {
  rows |>
    DataFrame.filter(Expr.col("kind") == "A") |>
    DataFrame.group_by("tag") |>
    GroupBy.agg(amount = Expr.sum(Expr.col("value"))) |>
    DataFrame.sort("tag")
}

prefix <- function(xs: List<F64>, size: I64) -> List<F64> {
  sums <- List.repeat(0.0, size)
  running <- 0.0
  k <- 1
  while (k <= size) {
    running <- running + xs[[k]]
    sums[[k]] <- running
    k <- k + 1
  }
  sums
}
```

### bench.R
```r
source("typed.R")

# Each function returns a named vector in ascending tag order.
id <- seq_len(500L)
tags <- sprintf("t%03d", id %% 100L)
kinds <- ifelse(id %% 3L == 0L, "B", "A")
values <- (id %% 17L) / 8

vectors <- function() {
  keep <- kinds == "A"
  out <- rowsum(values[keep], tags[keep])
  setNames(as.numeric(out), rownames(out))
}

make_table <- function() DataFrame(tag = tags, kind = kinds, value = values)
ready <- make_table()

fresh <- function() {
  input <- make_table()
  result <- totals(input)
  setNames(result$amount, result$tag)
}

reuse <- function() {
  result <- totals(ready)
  setNames(result$amount, result$tag)
}

# Both calls convert the same vector once per invocation.
x <- (seq_len(2048L) %% 31L) / 16
bound <- function() {
  input <- List.from_r(x)
  size <- Num.from_r(length(x))
  List.to_r(prefix(input, size))
}

inlineList <- function() {
  size <- Num.from_r(length(x))
  List.to_r(prefix(List.from_r(x), size))
}

inlineSize <- function() {
  input <- List.from_r(x)
  List.to_r(prefix(input, Num.from_r(length(x))))
}

# Run each path once to warm it up and check the full output.
expected <- vectors()
stopifnot(length(expected) == 100L,
          isTRUE(all.equal(fresh(), expected, tolerance = 0)),
          isTRUE(all.equal(reuse(), expected, tolerance = 0)),
          isTRUE(all.equal(bound(), cumsum(x), tolerance = 0)),
          isTRUE(all.equal(inlineList(), cumsum(x), tolerance = 0)),
          isTRUE(all.equal(inlineSize(), cumsum(x), tolerance = 0)))
cat("All results agree. Median milliseconds per call\n")

measure <- function(f, count) {
  start <- proc.time()
  for (j in seq_len(count)) f()
  ms <- (proc.time() - start) * (1000 / count)
  c(sum(ms[1:2]), ms[3])
}

compare <- function(methods, count) {
  cpu <- wall <- matrix(0, 8L, length(methods))
  order_ids <- seq_along(methods)
  for (round_id in seq_len(8L)) {
    for (i in order_ids) {
      times <- measure(methods[[i]], count)
      cpu[round_id, i] <- times[1]
      wall[round_id, i] <- times[2]
    }
    order_ids <- rev(order_ids)
  }
  for (i in seq_along(methods)) {
    cat(sprintf("%-10s CPU %9.5f   elapsed %9.5f\n",
                names(methods)[i], median(cpu[, i]), median(wall[, i])))
  }
}

compare(list(vectors = vectors, fresh = fresh, reuse = reuse), 100L)
compare(list(bound = bound, inlineList = inlineList, inlineSize = inlineSize), 200L)
```
