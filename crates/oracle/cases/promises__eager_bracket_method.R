# An S3 `[` method assigns in the caller before the callee first reads `x`.
`[.cls` <- function(x, i) { assign("a", 100, envir = parent.frame(2)); 1 }
callee <- function(l, x) l[1] + x
g <- function(n) {
  l <- structure(list(), class = "cls")
  for (i in 1:n) { a <- i; r <- callee(l, a) }
  r
}
print(g(3))
print(g(30))

# `[[` dispatches the same way.
`[[.cls` <- function(x, i) { assign("a", 200, envir = parent.frame(2)); 2 }
double_bracket <- function(l, x) l[[1]] + x
h <- function(n) {
  l <- structure(list(), class = "cls")
  for (i in 1:n) { a <- i; r <- double_bracket(l, a) }
  r
}
print(h(30))

# Forcing one argument runs code that changes what the other reads.
forced_first <- function(y, x) y + x
m <- function(n) {
  for (i in 1:n) { a <- i; r <- forced_first({ a <- 1000; 0 }, a) }
  r
}
print(m(30))

# A subset of a subset keeps the object, so the second `[` dispatches too.
chained <- function(l, x) l[1][1] + x
p <- function(n) {
  l <- structure(list(), class = "cls")
  for (i in 1:n) { a <- i; r <- chained(l, a) }
  r
}
print(p(30))
