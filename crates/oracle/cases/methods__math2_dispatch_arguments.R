# `round` and `signif` with a missing `digits`, and how they hand their arguments to methods.

# A missing `digits` variable rounds to the default, interpreted and compiled; `log` errors.
f <- function(d) round(2.567, digits = d); f()
g <- function(d) round(2.567, d); g()
h <- function(d) signif(2.56789123, d); h()
k <- function(d) signif(d = d, 2.56789123); k()
e <- function(x) round(x); tryCatch(e(), error = function(e) conditionMessage(e))
l <- function(d) log(8, d); tryCatch(l(), error = function(e) conditionMessage(e))
cf <- compiler::cmpfun(function(d) round(2.567, d)); cf()
cl <- compiler::cmpfun(function(d) log(8, d)); tryCatch(cl(), error = function(e) conditionMessage(e))
cs <- compiler::cmpfun(function(d) signif(2.56789123, d)); cs()
loop <- function(d) { s <- 0; for (i in 1:300) s <- s + round(i / 7, d); s }; loop(); loop(1)

# An S4 Math2 method's `digits` is missing when `round` got none, and passing it on rounds to 0.
# `signif` fills in `digits = 6` before it dispatches.
setClass("Num", representation(x = "numeric"))
setMethod("Math2", "Num", function(x, digits) {
  print(sys.call())
  print(missing(digits))
  round(x@x, digits = digits)
})
n <- new("Num", x = 1.23456)
round(n)
signif(n)
round(n, 2)
signif(digits = 3, x = n)
round(digits = 1, x = n)
compiler::cmpfun(function(v) signif(v))(n)

# The S3 group method's call holds the matched values.
Math.foo <- function(x, ...) { print(sys.call()); print(list(...)); unclass(x) }
o <- structure(1.5, class = "foo")
signif(o); signif(o, 2); signif(digits = 3, x = o); round(o); round(digits = 1, x = o)
