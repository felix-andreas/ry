# A script's top-level expression keeps its srcref against the text GNU R's console reads for
# it: from just after the previous `;` or newline through the one that ends it.
options(keep.source = TRUE)
show <- function(f) {
  s <- attr(f, "srcref")
  print(as.integer(s))
  sf <- attr(s, "srcfile")
  print(class(sf))
  print(ls(sf))
  print(sf$lines)
}
f <- function(x) {
  x + 1  # one
}; g <- function() 2
show(f); show(g)
print(identical(attr(attr(f, "srcref"), "srcfile"), attr(attr(g, "srcref"), "srcfile")))
print(attr(g, "srcref"))
f
print(attr(attr(f, "srcref"), "srcfile")$fixedNewlines)
# lead

  a <- function() 1 ; b <- function()  "x;y"   # c; d
	k <- function(x) {

  x}
show(a); show(b); show(k)
k
h <- function() stop("x")
show(h)
z <- function() 3; show(z)
