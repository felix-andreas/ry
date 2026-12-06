# A code argument that assigns to its caller's variable, from callers whose loops compiled code
# keeps unboxed: the caller reads the promise's write after the call, whether the callee is
# inlined, forces the promise only on some iterations, or the write is an element assignment.
f <- function(x) x
g2 <- function(x) x + 0
lazyf <- function(x, go) if (go) x else 0
a1 <- function() { y <- 1; for (i in 1:5) f(y <- y + 1); y }
a2 <- function() { y <- 1L; s <- 0; for (i in 1:5) s <- s + f({ y <- y + 1L; y }) + y; c(s, y) }
a3 <- function() { y <- 0.5; s <- 0; for (i in 1:6) { s <- s + y; g2(y <- y * 2); s <- s + y }; c(s, y) }
a4 <- function() { y <- 1; for (i in 1:6) { lazyf(y <- y + 1, i %% 2 == 0) }; y }
a5 <- function() { v <- c(1, 2, 3); for (i in 1:3) { f(v[i] <- v[i] * 10) }; v }
a6 <- function() { y <- 1; z <- f(y <- 5) + y; c(y, z) }
a7 <- function() { n <- 0; while (n < 10) f(n <- n + 3); n }
a8 <- function() { y <- 2; h <- function() y; f(y <- 9); h() }
a9 <- function() { y <- 1; for (i in 1:4) y <- y + f(y <- y * 2); y }
for (k in 1:6) cat(a1(), a2(), a3(), a4(), a5(), a6(), a7(), a8(), a9(), "\n")
