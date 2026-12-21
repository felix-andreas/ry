# Each call passes an unforced argument whose code reads the previous one, so forcing the last
# forces a chain of promises as deep as the calls.
g <- function(n, seed) if (n == 0L) seed else g(n - 1L, (seed * 3L) %% 7L + 1L)
print(g(1500L, 2L))
h <- function(n, x) if (n == 0L) x else h(n - 1L, c(x, n)[1L])
print(h(1500L, 7L))
