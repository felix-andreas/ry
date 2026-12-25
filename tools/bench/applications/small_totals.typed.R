# The typed twin of small_totals.R: the same report as a `DataFrame` pipeline, on a table built for
# each day.
totals <- function(rows: DataFrame{tag: character[], kind: character[], value: double[]}) -> DataFrame{tag: character[], amount: double[]} {
  rows |>
    DataFrame.filter(Expr.col("kind") == "A") |>
    DataFrame.group_by("tag") |>
    GroupBy.agg(amount = Expr.sum(Expr.col("value"))) |>
    DataFrame.sort("tag")
}
weigh <- function(amounts: List<F64>) -> F64 {
  weighted: F64 <- 0.0
  for (index in List.range(1, List.len(amounts))) {
    weighted <- weighted + amounts[[index]] * Num.to_f64(index)
  }
  weighted
}
report <- function(tag: character[], kind: character[], value: double[], days: integer) -> F64 {
  weighted: F64 <- 0.0
  for (day in seq_len(days)) {
    result <- totals(DataFrame(tag = tag, kind = kind, value = value + day))
    weighted <- weighted + weigh(List.from_r(result$amount))
  }
  weighted
}
id <- seq_len(500L)
tag <- sprintf("t%03d", id %% 100L)
kind <- ifelse(id %% 3L == 0L, "B", "A")
value <- (id %% 17L) / 8
measure("small_totals", function() report(tag, kind, value, 5000L))
