# `max` and `min` of two numeric scalars, which compiled code answers itself: integers stay
# integers, NA beats NaN whichever comes first, and the first of two equal values wins, which
# shows in the sign of a zero. Each function sees one pair of argument types, so its compiled
# code speculates on them.
integers <- function(a, b) c(max(a, b), min(a, b))
doubles <- function(a, b) c(max(a, b), min(a, b))
mixed <- function(a, b) c(max(a, b), min(a, b))
signs <- function(a, b) c(1 / max(a, b), 1 / min(a, b))
show <- function(result) cat(typeof(result), format(result), "\n")
for (round in 1:3) {
  show(integers(3L, 7L))
  show(integers(7L, 3L))
  show(integers(NA_integer_, 2L))
  show(integers(2L, NA_integer_))
  show(doubles(1.5, -2))
  show(doubles(-Inf, Inf))
  show(doubles(NaN, NA_real_))
  show(doubles(NA_real_, NaN))
  show(doubles(NaN, 1))
  show(doubles(1, NaN))
  show(doubles(NA_real_, 1))
  show(mixed(2L, 2.5))
  show(mixed(3L, -1))
  show(mixed(NA_integer_, 2.5))
  print(signs(-0, 0))
  print(signs(0, -0))
}
