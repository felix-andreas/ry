# Calls the optimizing tier inlines although they pass or collect `...`. A callee that collects
# arguments in its `...` runs without a frame until a rare branch reads `...`, and the frame it
# gets then holds exactly the arguments tier 0 would have bound, with their names, as forced or
# unforced promises. A body that passes its own `...` on is inlined for the names its callers
# passed so far, and a call with other names or another count gets a frame. Each callee runs on
# its own first, so that it has tier-0 code to inline.

# A callee that collects arguments it never reads, and reads them on a rare branch.
scale <- function(x, ...) {
  y <- x * 2
  if (y > 1e9) return(list(n = nargs(), count = ...length(), dots = list(...)))
  y
}
scale(1, 2)
run_scale <- function(n) {
  total <- 0
  for (i in seq_len(n)) total <- total + scale(i, i + 1, by = 3)
  total
}
for (k in 1:3) print(run_scale(3000))
take <- function(x) scale(x, "a", by = x, 7L)
take(1)
for (k in 1:3000) take(k)
str(take(1e10))

# A body that passes its own `...` on to a closure, with the names of its first calls and then
# with others, fewer, more and an empty argument.
pair <- function(a, b = 10) a + b
pair(1, 2)
pass <- function(n, ...) {
  total <- 0
  for (i in seq_len(n)) total <- total + pair(...)
  total
}
for (k in 1:3) print(pass(3000, 1, 2))
print(pass(5, b = 1, 2))
print(pass(5, 4))
print(tryCatch(pass(5, 1, 2, 3), error = conditionMessage))
print(tryCatch(pass(5, , 2), error = conditionMessage))
print(pass(3000, 1, 2))

# `...` passed on through two inlined calls, the innermost reading its arguments.
inner <- function(p, q) p * q
inner(2, 3)
middle <- function(x, ...) x + inner(...)
middle(1, 2, 3)
outer <- function(n, ...) {
  total <- 0
  for (i in seq_len(n)) total <- total + middle(i, ...)
  total
}
for (k in 1:3) print(outer(3000, 2, 5))
print(outer(4, q = 2, 5))
nested <- function(n) {
  total <- 0
  for (i in seq_len(n)) total <- total + middle(i, i, 2)
  total
}
for (k in 1:3) print(nested(3000))

# An argument in the compiled body's `...` that is still a promise is forced once, by the
# frame the callee gets where it reads `...`.
show <- function(x, ...) {
  if (x > 2999) return(length(list(...)))
  x
}
show(1, 2)
lazy <- function(n, ...) {
  total <- 0
  for (i in seq_len(n)) total <- total + show(i, ...)
  total
}
for (k in 1:3) print(lazy(2999, 1))
print(lazy(3000, {
  cat("forced\n")
  1
}, 2))

# The callee's speculation on an argument in `...` fails inside the inlined call.
add <- function(x, ...) x + inner(...)
add(1, 2, 3)
mixed <- function(n, v) {
  total <- 0
  for (i in seq_len(n)) total <- total + add(i, v, 2L)
  total
}
for (k in 1:3) print(mixed(3000, 2L))
print(mixed(5, 2.5))
print(tryCatch(mixed(5, "a"), error = conditionMessage))

# The call stack and the call seen from inside a frame that was inlined with `...`.
where <- function(x, ...) {
  if (x > 2999) return(list(sys.call(), match.call(), names(list(...))))
  x
}
where(1, 2)
calls <- function(n) {
  total <- 0
  for (i in seq_len(n)) total <- total + where(i, i, named = 2)
  total
}
for (k in 1:3) print(calls(2999))
str(where(3000, 1, named = 2))
print(tryCatch(calls(3000), error = conditionMessage))

# An element of the compiled body's `...` that an inlined caller passes on by name to a nested
# inlined call, which leaves compiled code through an error, through `sys.call()`, or with the
# element collected in its own `...` and read there by a call it passes `...` to.
check <- function(v) { if (v < 0) stop("negative"); v * 2 }
check(1)
wrap <- function(x) check(x)
wrap(1)
total <- function(n, ...) { t <- 0; for (i in seq_len(n)) t <- t + wrap(...); t }
for (k in 1:6) print(total(20000, 5))
neg <- -1
print(tryCatch(total(3, neg), error = conditionMessage))
called <- function(v) { if (v < 0) return(sys.call()); v * 2 }
called(1)
wrap_called <- function(x) called(x)
wrap_called(1)
total_called <- function(n, ...) { t <- list(); for (i in seq_len(n)) t <- wrap_called(...); t }
for (k in 1:6) print(total_called(20000, 5))
print(total_called(3, neg))
positive <- function(p) { if (p < 0) stop("negative element"); p }
positive(1)
gather <- function(a, ...) a + positive(...)
gather(1, 2)
wrap_gather <- function(x) gather(x, x)
wrap_gather(1)
total_gather <- function(n, ...) { t <- 0; for (i in seq_len(n)) t <- t + wrap_gather(...); t }
for (k in 1:6) print(total_gather(20000, 5))
print(tryCatch(total_gather(3, neg), error = conditionMessage))
