# Compiled code holds a scalar variable unboxed, and hands tier 0 the object it was unboxed from
# while the variable is clean: an argument passed on to a callee, or returned as it was read.
# That object is the caller's too, so an element assignment on it in any frame copies, and the
# caller's value stays as it was. Each function runs several times so compiled code runs it.
bump <- function(v) { v[1] <- v[1] + 100; v }
pass_on <- function(a) { r <- bump(a); c(a, r) }
for (k in 1:4) print(pass_on(k + 0.5))

identity_of <- function(a) a
for (k in 1:4) {
  y <- k * 2
  x <- identity_of(y)
  x[1] <- -1
  print(c(x, y))
}

twice <- function(a) { bump(a); bump(a); a }
for (k in 1:4) print(twice(k + 0L))

flag <- function(b) { r <- bump(b); list(b, r) }
for (k in 1:4) str(flag(k > 2))

from_enclosure <- local({
  shared <- 7
  function() { r <- bump(shared); c(shared, r) }
})
for (k in 1:4) print(from_enclosure())
