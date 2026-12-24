# expect: ok
# Outside every function a number is R's, so the annotation makes `rate` a ry number. A plain
# `rate <- 2.0` is a finding that says to write it.
rate: F64 <- 2.0
half <- function(x: F64) -> F64 x / 2
print(half(rate))
#> [1] 1
