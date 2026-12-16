# An S3 `$` method assigns in the caller before the callee first reads `x`.
`$.spy` <- function(x, name) { assign("a", 100, envir = parent.frame(2)); 1 }
callee <- function(l, x) l$a + x
g <- function(n) {
  l <- structure(list(), class = "spy")
  for (i in 1:n) { a <- i; r <- callee(l, a) }
  r
}
print(g(3))
print(g(30))

# A plain list dispatches nothing, so the value at the call is the one read.
plain <- function(n) {
  l <- list(a = 1)
  for (i in 1:n) { a <- i; r <- callee(l, a) }
  r
}
print(plain(30))

# The method runs only on one branch.
branchy <- function(l, x, flag) if (flag) l$a + x else x
h <- function(n) {
  l <- structure(list(), class = "spy")
  out <- 0
  for (i in 1:n) { a <- i; out <- out + branchy(l, a, i %% 2 == 0) }
  out
}
print(h(30))

# The method runs inside a loop before the read.
looped <- function(l, x) { s <- 0; for (k in 1:2) s <- s + l$a; s + x }
k <- function(n) {
  l <- structure(list(), class = "spy")
  for (i in 1:n) { a <- i; r <- looped(l, a) }
  r
}
print(k(30))
