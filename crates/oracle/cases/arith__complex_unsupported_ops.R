# Complex modulo and integer division raise "unimplemented complex operation" when the recycled
# result is non-empty, return complex(0) when empty, and warn on non-multiple lengths first;
# ordering comparisons raise "invalid comparison with complex values".
show <- function(expr) {
  withCallingHandlers(
    tryCatch(
      print(expr),
      error = function(e) cat("error:", conditionMessage(e), "|", deparse1(conditionCall(e)), "\n")
    ),
    warning = function(w) {
      cat("warning:", conditionMessage(w), "\n")
      invokeRestart("muffleWarning")
    }
  )
}

run_div <- function(a, b) a %/% b
run_mod <- function(a, b) a %% b
run_lt <- function(a, b) a < b

z <- complex(real = c(Inf, -Inf, Inf, NaN, NA, 1.5), imaginary = c(1, -2.5, NaN, 0, 3, -Inf))
show(run_div(z[1], 1:3))
show(run_mod(z[1], 1:3))
show(run_div(1:3, 1 + 2i))
show(run_mod(1.5, 1 + 2i))
show(run_div(TRUE, 1 + 2i))
show(run_mod(1 + 2i, 3 + 4i))
show(run_div(c(1 + 2i, 3 + 4i), 1:3))
show(run_mod(c(1 + 2i, 3 + 4i), 1:3))
show(complex(0) %/% 1:3)
show(complex(0) %% 1:3)
show((1 + 2i) %/% integer(0))
show((1 + 2i) %% integer(0))
show((1 + 2i) %/% NULL)
show(run_lt(1 + 2i, 3 + 4i))
show(run_lt(1:3, 1 + 2i))
show(floor(1 + 2i))
