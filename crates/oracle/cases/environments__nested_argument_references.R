# A recursive call passes an expression of its own formal, whose promise is unforced until the
# callee's argument reads it, so the read settles a chain of references up the recursion.
build <- function(depth, seed) {
  if (depth == 0L) return(seed %% 10L + 1L)
  left <- build(depth - 1L, (seed * 7L) %% 1009L + 1L)
  if (seed %% 5L == 0L) return(left)
  left + build(depth - 1L, (seed * 13L) %% 1013L + 3L)
}
for (i in 1:3) print(build(12L, 5L))

# A long chain settles in the one read at its end.
deep <- function(n, x) if (n == 0L) x else deep(n - 1L, x + 1L)
for (i in 1:3) print(deep(200L, 0L))

# A reference whose code warns runs as usual, and the warning comes from the read that forced it.
overflow <- function(n, x) if (n == 0L) x else overflow(n - 1L, x * 2L)
for (i in 1:3) print(withCallingHandlers(overflow(40L, 1L), warning = function(w) {
  print(conditionMessage(w)); invokeRestart("muffleWarning")
}))

# An operand with a class dispatches where the forced argument is read, in the callee.
Ops.money <- function(e1, e2) { cat("Ops", .Generic, "\n"); structure(unclass(e1) + 1, class = "money") }
chain <- function(n, x) if (n == 0L) unclass(x) else chain(n - 1L, x + 1)
for (i in 1:3) print(chain(3L, structure(0, class = "money")))

# A caller whose frame has an environment keeps its references to the general path.
seen <- function(n, x) { e <- environment(); if (n == 0L) x else seen(n - 1L, x + n) }
for (i in 1:3) print(seen(10L, 0L))

# An argument never read leaves its caller's promise unforced.
skip <- function(n, x, y) if (n == 0L) x else skip(n - 1L, x + 1L, { cat("forced y\n"); y })
for (i in 1:3) print(skip(5L, 0L, stop("never")))
