# An argument such as `x + 1` or `node$left` computes its value when the callee first reads it,
# from the variables as they are then, whatever path forces it. Each function runs three times,
# so the first call runs uncompiled and the later ones compiled.
twice <- function(f) for (i in 1:3) print(f())

# The callee changes the caller's variable before it reads the argument.
reads_late <- function(a) { assign("x", 10, envir = parent.frame()); a }
twice(function() { x <- 1; reads_late(x + 1) })

# Another argument of the same call assigns the variable first.
second_first <- function(a, b) { b; a }
twice(function() { x <- 1; second_first(x + 1, x <- 5) })

# An argument the callee never reads is never computed.
unused <- function(a) "unused"
twice(function() unused(undefined_variable + 1))

# A builtin forces the argument (`seq_len`, `rep`), as does an arithmetic operator.
lengths_of <- function(n, value) rep(value, n)
twice(function() { k <- 2L; lengths_of(k + 1L, k * 0.5) })

# `substitute` sees the argument's expression, and the value is the same either way.
expression_of <- function(a) list(substitute(a), a)
twice(function() { y <- 4; expression_of(y %% 3 == 1) })

# A list's element by name, a missing name, and a partial name.
field_of <- function(a) a
twice(function() { node <- list(left = 1, right = 2); field_of(node$right) })
twice(function() { node <- list(left = 1); is.null(field_of(node$none)) })
twice(function() { node <- list(value = 7); field_of(node$val) })
twice(function() { node <- structure(list(left = 3), class = "tree"); field_of(node$left) })

# Integer overflow warns from the argument's evaluation.
overflow <- function(a) a
twice(function() { x <- .Machine$integer.max; withCallingHandlers(overflow(x + 1L),
  warning = function(w) { cat("warning:", conditionMessage(w), "\n"); invokeRestart("muffleWarning") }) })

# A classed operand dispatches to its method.
Ops.money <- function(e1, e2) { cat("Ops.money", .Generic, "\n"); structure(unclass(e1) * 100 + unclass(e2), class = "money") }
print.money <- function(x, ...) cat("money", unclass(x), "\n")
pay <- function(a) unclass(a)
twice(function() { m <- structure(1, class = "money"); pay(m + 2) })

# An operator the caller's frame binds, and one the global environment binds.
local_plus <- function(a) a
twice(function() { `+` <- function(e1, e2) e1 * e2; local_plus(3 + 4) })
`-` <- function(e1, e2) base::`-`(e1, e2) * 10
global_minus <- function(a) a
twice(function() global_minus(9 - 2))
rm(`-`)
twice(function() global_minus(9 - 2))

# An error in the argument reports its call, and a missing variable its name.
failing <- function(a) a
twice(function() tryCatch(failing("a" + 1), error = function(e) conditionMessage(e)))
reads_missing <- function(y) failing(y + 1)
twice(function() tryCatch(reads_missing(), error = function(e) conditionMessage(e)))

# A variable that is itself an argument, forced or not yet forced.
passes_on <- function(v) failing(v * 2)
twice(function() passes_on(3))
forces_first <- function(v) { v; failing(v * 2) }
twice(function() forces_first(3))

# NA and NaN, integer and double, and comparisons.
twice(function() { i <- NA_integer_; d <- NaN; list(failing(i + 1L), failing(d * 2), failing(2L < 2.5)) })

# Integer division and remainders of either sign, by zero, and of doubles, which stop the
# argument from being computed directly when its operands change kind.
twice(function() { i <- 7L; j <- -7L; list(failing(i / 2L), failing(i %% 3L), failing(j %% 3L),
  failing(i %% -3L), failing(i %% 0L), failing(i / 0L), failing(NA_integer_ %% 2L)) })
remainder_of <- function(x) failing(x %% 4L)
for (x in list(9L, 9.5, 10L, -1L)) print(remainder_of(x))
twice(function() { i <- NA_integer_; list(failing(i == 1L), failing(i < 2.5), failing(NaN != 1)) })
