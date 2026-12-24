# Forcing or reading one argument can run code that assigns the caller's variable, which a later
# argument reads: a method for `$`, `[`, `[[` or `+`, an active binding, or a default. Each call
# runs in a loop, where compiled code may take it over.

times <- 1000

shared <- new.env()
makeActiveBinding("field", function() { a <<- 100; 1 }, shared)
from_binding <- function(l, x) l$field + x
run <- function() {
  sum <- 0
  for (i in seq_len(times)) { a <<- i; sum <- sum + from_binding(shared, a) }
  sum
}
print(run())

`$.dollar` <- function(x, name) { assign("a", 100, parent.frame()); 1 }
from_dollar <- function(l, x) l$f + x
run <- function() {
  l <- structure(list(f = 0), class = "dollar")
  sum <- 0
  for (i in seq_len(times)) { a <- i; sum <- sum + from_dollar(l, a) + a }
  sum
}
print(run())

`[.subset` <- function(x, i) { a <<- 100; 1 }
`[[.subset` <- function(x, i) { a <<- 200; 2 }
single <- function(l, x) l[1] + x
double <- function(l, x) l[[1]] + x
chained <- function(l, x) l[1][1] + x
element <- function(l, x) l[[1]][1] + x
looped <- function(l, x) { for (e in l) e[1]; x }
atomic <- function(v, x) v[[1]][1] + x
run <- function() {
  object <- structure(list(), class = "subset")
  held <- list(object)
  plain <- c(1, 2)
  sums <- numeric(6)
  for (i in seq_len(times)) {
    a <<- i; sums[1] <- sums[1] + single(object, a)
    a <<- i; sums[2] <- sums[2] + double(object, a)
    a <<- i; sums[3] <- sums[3] + chained(object, a)
    a <<- i; sums[4] <- sums[4] + element(held, a)
    a <<- i; sums[5] <- sums[5] + looped(held, a)
    a <<- i; sums[6] <- sums[6] + atomic(plain, a)
  }
  sums
}
print(run())

`+.bump` <- function(e1, e2) { a <<- 100; 1 }
one <- structure(1, class = "bump")
listed <- function(x, y) { l <- list(x); l[[1]] + 1; y }
stored <- function(x, y) { l <- list(1); l[[1]] <- x; l[[1]] + 1; y }
walked <- function(x, y) { for (e in list(x)) e + 1; y }
default <- function(x, z, y = x) { z + 1; y }
nested_default <- function(x, z, w = list(x), y = w[[1]]) { z + 1; y }
broken <- function(x, b, y) {
  t <- 1; repeat { t <- list(x); if (b) break; t <- 1; break }; t[[1]] + 1; y
}
conditional <- function(x, b, y) {
  t <- 1; n <- 0; while ({ t <- list(x); n < 1 }) { n <- n + 1; t <- 1 }; t[[1]] + 1; y
}
skipped <- function(x, b, y) {
  t <- 1; for (i in 1:2) { t <- list(x); if (b) next; t <- 1 }; t[[1]] + 1; y
}
switched <- function(x, b, y) {
  t <- 1
  repeat { t <- list(x); switch(b, one = break, two = NULL); t <- 1; break }
  t[[1]] + 1
  y
}
run <- function() {
  sums <- numeric(9)
  for (i in seq_len(times)) {
    a <<- i; sums[1] <- sums[1] + listed(one, a)
    a <<- i; sums[2] <- sums[2] + stored(one, a)
    a <<- i; sums[3] <- sums[3] + walked(one, a)
    a <<- i; sums[4] <- sums[4] + default(a, one)
    a <<- i; sums[5] <- sums[5] + nested_default(a, one)
    a <<- i; sums[6] <- sums[6] + broken(one, TRUE, a)
    a <<- i; sums[7] <- sums[7] + conditional(one, TRUE, a)
    a <<- i; sums[8] <- sums[8] + skipped(one, TRUE, a)
    a <<- i; sums[9] <- sums[9] + switched(one, "one", a)
  }
  sums
}
print(run())

environment_element <- new.env()
makeActiveBinding("z", function() { a <<- 100; 1 }, environment_element)
through_list <- function(x, y) { list(x)[[1]][["z"]]; y }
warned <- function(x, y) { x + c(1, 2, 3); y }
read_first <- function(x, y) { y; x + c(1, 2, 3); y }
run <- function() {
  sums <- numeric(3)
  pair <- c(1, 2)
  for (i in seq_len(times)) {
    a <<- i; sums[1] <- sums[1] + through_list(environment_element, a)
    a <<- i; sums[2] <- sums[2] + warned(pair, a)
    a <<- i; sums[3] <- sums[3] + read_first(pair, a)
  }
  sums
}
print(withCallingHandlers(run(), warning = function(w) {
  a <<- 100
  invokeRestart("muffleWarning")
}))

writes <- function(p) { assign("x", 100L, parent.frame()); p }
late <- function(p, q) { q; p }
dots <- function(...) late(..2, ..1)
swapped <- function(a, b) {
  x <- a
  y <- b
  x <- writes(x + 1L)
  y <- dots(writes(y), x)
  c(x, y)
}
sum <- c(0, 0)
for (i in seq_len(times)) sum <- sum + swapped(-2L, 7L)
print(sum)
