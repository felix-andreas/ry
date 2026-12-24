# An argument whose code only reads the caller's variables may be computed without running it as
# a promise. Each case below checks that nothing shows the difference.

depth_of <- function(node) {
  switch(node$kind,
    leaf = 1L,
    pair = max(depth_of(node$left), depth_of(node$right)) + 1L
  )
}
leaf <- list(kind = "leaf")
tree <- list(kind = "pair", left = leaf, right = list(kind = "pair", left = leaf, right = leaf))
for (i in 1:3) print(depth_of(tree))

sum_to <- function(n, total) if (n == 0L) total else sum_to(n - 1L, total + n)
for (i in 1:3) print(sum_to(10L, 0L))

# A callee can read its argument's expression.
shown <- function(x) deparse(substitute(x))
caller <- function(node) shown(node$left)
for (i in 1:3) print(caller(tree))

# A sibling argument that assigns makes the site lazy.
second <- function(a, b) {
  a
  b
}
assigns <- function() {
  x <- 1
  second(x <- 2, x + 1)
}
for (i in 1:3) print(assigns())

# A missing field, a classed list, an environment and an atomic vector all go through `$`.
field_of <- function(node) node$value
reader <- function(node) field_of(node)
for (i in 1:3) {
  print(reader(list(other = 1)))
  print(reader(structure(list(value = 2), class = "thing")))
  print(reader(local({
    value <- 3
    environment()
  })))
}
`$.thing` <- function(x, name) "method"
for (i in 1:3) print(reader(structure(list(value = 2), class = "thing")))
print(tryCatch(reader(1:3), error = function(e) conditionMessage(e)))

# An argument the callee never forces is never an error.
ignores <- function(x) 1L
skips <- function(node) ignores(node$left + 1L)
for (i in 1:3) print(skips(list(left = "a")))

# An element of a list passed on is copied before the callee changes it.
bump <- function(v) {
  v[1] <- 99
  v
}
keeps <- function(node) {
  out <- bump(node$items)
  c(out[1], node$items[1])
}
for (i in 1:3) print(keeps(list(items = c(1, 2, 3))))
