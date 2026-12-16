# `late` forces its second argument first, and that promise assigns the caller's `x` before
# `..2` reads it, so a value of `x` taken when the call started would be stale.
writes <- function(p) { assign("x", 100L, envir = parent.frame()); p }
late <- function(p, q) { q; p }
dots <- function(...) late(..2, ..1)
f <- function(n) {
  out <- integer()
  for (i in 1:n) { x <- i; out <- c(out, dots(writes(i), x)) }
  out
}
print(f(3))
print(f(30))

# Forwarded whole, the same order applies.
forward <- function(...) late(...)
g <- function(n) {
  out <- integer()
  for (i in 1:n) { x <- i; out <- c(out, forward(x, writes(i))) }
  out
}
print(g(30))

# The fuzz program that found it: `writes` reaches the caller through `.Internal` calls, and the
# third call is the first one bound from the site's plan.
parent <- function(n) .Internal(parent.frame(n))
writes2 <- function(p) { .Internal(assign("x", 100L, parent(1L), FALSE)); p }
dots2 <- function(...) late(..2, ..1)
h <- function(a, b) {
  x <- a
  y <- b
  x <- writes2(x + 1L)
  y <- dots2(writes2(y), x)
  c(x, y)
}
for (i in 1:5) print(h(-2L, 7L))
