# expect: ok
# strict: false
# In a file that is not strict, a number bound outside every function is one of R's, so R's
# functions take it as it is.
n <- 4
half <- function(x: F64) -> F64 x / 2
print(sqrt(n))
print(half(3))
#> [1] 2
#> [1] 1.5
