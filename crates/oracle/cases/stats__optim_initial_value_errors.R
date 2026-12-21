# optim's objective refuses a non-finite parameter before calling R code, and every method
# reports an objective it cannot evaluate at the start with the same message.
fr <- function(x) 100 * (x[2] - x[1]^2)^2 + (1 - x[1])^2
grr <- function(x) c(-400 * x[1] * (x[2] - x[1]^2) - 2 * (1 - x[1]), 200 * (x[2] - x[1]^2))
show <- function(expr) tryCatch(expr, error = function(e) cat("error:", conditionMessage(e), "\n"))
show(optim(c(), fr, grr, method = "CG"))
show(optim(c(), fr, method = "Nelder-Mead"))
show(optim(c(NA, 1), fr, grr, method = "CG"))
show(optim(c(Inf, 1), fr, grr, method = "BFGS"))
show(optim(c(NaN, 1), fr))
calls <- 0
counted <- function(x) { calls <<- calls + 1; fr(x) }
show(optim(c(NA, 1), counted, method = "CG"))
print(calls)
