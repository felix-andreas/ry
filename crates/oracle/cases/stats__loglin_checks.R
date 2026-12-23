# A margin that names no variable, a repeated one, and tables and starts that no fit exists for.
two <- matrix(c(10, 5, 3, 8), 2)
three <- array(c(3, 1, 4, 1, 5, 9, 2, 6, 5, 3, 5, 8), c(2, 3, 2))
fit <- function(...) tryCatch(
  loglin(..., print = FALSE, fit = TRUE),
  error = function(e) conditionMessage(e), warning = function(w) conditionMessage(w)
)
fit(two, list(1, 3))
fit(two, list(5))
fit(two, list(c(1, 1)))
fit(two, list())
fit(two, list(1, 2), iter = 0)
fit(two, list(1, 2), iter = -1)
fit(two, list(1, 2), iter = 1)
fit(two, list(1, 2), eps = 0, iter = 3)
fit(-two, list(1, 2))
fit(two * 0, list(1, 2))
fit(two * NA, list(1, 2))
fit(two, list(1, 2), start = rep(0, 4))
fit(two, list(1, 2), start = c(0, 1, 1, 1))
fit(matrix(0, 0, 2), list(1, 2))
fit(three, list(1:2, 2:3, c(1, 3)), eps = 1e-6)
fit(three, list(1, 2:3), start = as.numeric(1:12))

raw <- function(margins, room = 50L, iterations = 3L, eps = 0.1, table = c(1, 7, 3, 4, 2, 6), dims = 2:3) {
  start <- rep(c(1, 2), length.out = length(table))
  result <- tryCatch(
    .Call(stats:::C_LogLin, dims, matrix(margins, length(dims)), table, start, room, eps, iterations),
    error = function(e) conditionMessage(e), warning = function(w) conditionMessage(w)
  )
  # GNU R leaves the deviations after the last iteration uninitialized.
  if (is.list(result)) result$dev <- result$dev[seq_len(result$nlast)]
  print(if (is.list(result)) lapply(result, signif, 6) else result)
}
raw(c(1L, 0L, 2L, 0L), room = 5L)
raw(c(1L, 0L, 2L, 0L), room = 4L)
raw(c(1L, 0L, 3L, 0L))
raw(c(-1L, 0L))
raw(c(1L, 0L, 0L, 0L, 3L, 0L))
raw(c(0L, 0L))
raw(c(0L, 0L), iterations = 0L)
raw(c(1L, 0L), table = c(1, 2, 3, 4))
raw(c(1L, 0L), table = c(1, 2, 3, 4, 5, 6, 7, 8))
raw(c(1L, 0L), dims = c(2L, 0L))
