# Arguments of the form `node$left` to a direct call from compiled code, with subjects that a
# native field read must get right or decline: duplicate names, a classed list, an environment, a
# partial name.
`$.boxed` <- function(x, name) if (name == "kind") "num" else 100
env <- new.env(); assign("kind", "add", envir = env); assign("left", list(kind = "num", value = 7), envir = env); assign("right", list(kind = "num", value = 8), envir = env)
boxed <- list(kind = "num", value = 5); class(boxed) <- "boxed"
leaf <- function(v) list(kind = "num", value = v)
trees <- list(
  list(kind = "add", left = leaf(1), right = leaf(2)),
  list(kind = "add", left = leaf(10), left = leaf(20), right = leaf(3)),
  list(kind = "add", left = boxed, right = env),
  list(kind = "neg", inner = list(kind = "add", left_side = leaf(4), right = leaf(5))),
  list(kind = "add", left = list(kind = "neg", inner = leaf(2)), right = leaf(4)))
evaluate <- function(node) {
  switch(node$kind,
    num = node$value,
    neg = -evaluate(node$inner),
    add = evaluate(node$left) + evaluate(node$right))
}
first <- function(a, b) a
pair <- list(left = 1, right = 2)
lazy <- function(node) first(node$left, node$right)
loud <- list(left = 1, right = 2); class(loud) <- "loud"
`$.loud` <- function(x, name) { cat("read", name, "\n"); 1 }
caller <- function(n) {
  s <- 0; i <- 0L
  while (i < n) { i <- i + 1L; s <- s + evaluate(trees[[i %% 5L + 1L]]) + lazy(pair) }
  s
}
for (k in 1:30) r <- caller(10L)
print(r)
print(sapply(trees, evaluate))
print(lazy(loud))
