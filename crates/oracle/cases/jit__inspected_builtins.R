# `!`, `is.na` and `names` of a value whose type compiled code does not know. Compiled code
# answers a plain logical scalar's `!`, a plain scalar's `is.na` and a plain vector's `names`
# itself, and leaves every other value to the builtin: one with attributes, which `!` and
# `is.na` keep, a longer vector, an object with a method, a one-dimensional array, whose names
# are its dimnames, an environment and `NULL`. Each loop runs long enough to compile, over
# values of mixed types, so the element read stays boxed.

negate_all <- function(items) {
  out <- vector("list", length(items))
  for (i in seq_along(items)) out[[i]] <- !items[[i]]
  out
}
missing_all <- function(items) {
  out <- vector("list", length(items))
  for (i in seq_along(items)) out[[i]] <- is.na(items[[i]])
  out
}
names_all <- function(items) {
  out <- vector("list", length(items))
  for (i in seq_along(items)) out[i] <- list(names(items[[i]]))
  out
}

logicals <- rep(list(TRUE, FALSE, NA, 1L, 2.5, c(TRUE, FALSE)), 500)
for (k in 1:3) negate_all(logicals)
str(negate_all(list(TRUE, FALSE, NA, 0L, 3L, NA_integer_, 0, -1.5, NaN, NA_real_)))
str(negate_all(list(c(a = TRUE), c(TRUE, NA), structure(FALSE, flag = 1), as.raw(5))))
`!.flipped` <- function(x) "negated by a method"
str(negate_all(list(structure(TRUE, class = "flipped"), TRUE)))
print(tryCatch(negate_all(list(TRUE, "a")), error = conditionMessage))

scalars <- rep(list(1L, NA, 2.5, NaN, NA_integer_, "a", NA_character_, NULL), 400)
for (k in 1:3) missing_all(scalars)
str(missing_all(list(NA, TRUE, NA_integer_, 7L, NA_real_, NaN, Inf, 0, 1e300)))
str(missing_all(list(c(x = NA), c(1, NA), structure(NA, note = "kept"), NA_character_,
  "b", NULL, list(1, NA), 3+2i, factor(c("a", NA)))))
is.na.always <- function(x) "missing by a method"
str(missing_all(list(structure(1, class = "always"), 1)))

vectors <- rep(list(c(a = 1, b = 2), 1:3, list(p = 1, q = "x"), letters[1:2], NULL), 400)
for (k in 1:3) names_all(vectors)
str(names_all(list(c(a = 1), c(1, 2), list(u = 1, 2), setNames(TRUE, NA), c(z = "s"),
  structure(1:2, names = c("m", "n"), extra = TRUE), structure(1:2, extra = TRUE, names = c("o", "p")))))
str(names_all(list(array(1:3, 3, list(c("i", "j", "k"))), matrix(1:4, 2), array(1:2, 2),
  NULL, quote(f(a = 1, 2)), pairlist(g = 1), as.environment(list(e = 1)))))
names.labelled <- function(x) "named by a method"
str(names_all(list(structure(1, class = "labelled"), c(w = 1))))
str(names_all(list(data.frame(c1 = 1, c2 = 2), factor("a"), 1:10, c(y = 1)[0])))

# A name list read in compiled code is the vector itself, so changing it copies.
keep <- c(first = 1, second = 2)
held <- names_all(list(keep))[[1]]
held[1] <- "changed"
print(names(keep))
print(held)
