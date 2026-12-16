# `x$name` in compiled code reads a plain list's element by name and leaves everything else
# (partial matches, objects, environments, atomic vectors, a rebound `$`) to `$`'s semantics.
f <- function(x) x$abc
g <- function(x) {
  a <- x$value
  b <- x$kind
  paste(a, b)
}
l <- list(abcdef = 1, value = 2, kind = "k")
for (i in 1:5) {
  print(f(l))
  print(g(l))
}
print(f(list(abc = 3, abc = 4)))
print(f(list(1, 2)))
print(f(list()))
print(f(NULL))
print(f(list(x = 1, abc = NULL, abc = 2)))
e <- new.env()
e$abc <- "env"
print(f(e))
s <- structure(list(abc = 1), class = "thing")
`$.thing` <- function(x, name) paste("method", name)
print(f(s))
print(f(structure(list(abc = "attributed"), extra = TRUE)))
h <- function(x) {
  `$` <- function(a, b) "local"
  x$abc
}
print(h(list(abc = 2)))
`$` <- function(x, name) "rebound"
print(f(list(abc = 1)))
rm(`$`)
print(f(list(abc = 1)))
print(tryCatch(f(c(abc = 1)), error = conditionMessage))
