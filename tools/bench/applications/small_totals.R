# Many small tables: the rows of one kind totalled per tag, 500 rows at a time, as a per-entity
# report does. The table is small enough that the fixed cost of each step decides the time.
totals <- function(tag, kind, value) {
  keep <- kind == "A"
  sums <- rowsum(value[keep], tag[keep])
  setNames(as.numeric(sums), rownames(sums))
}
report <- function(tag, kind, value, days) {
  weighted <- 0
  for (day in seq_len(days)) {
    amount <- totals(tag, kind, value + day)
    weighted <- weighted + sum(amount * seq_along(amount))
  }
  weighted
}
id <- seq_len(500L)
tag <- sprintf("t%03d", id %% 100L)
kind <- ifelse(id %% 3L == 0L, "B", "A")
value <- (id %% 17L) / 8
measure("small_totals", function() report(tag, kind, value, 5000L))
