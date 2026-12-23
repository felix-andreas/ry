# print.default() shows an S4 object through show() only without arguments.
g <- setClass("A1", slots = c(x="numeric"))
print.function(g)
print(g, useSource=FALSE)
print.default(g)
cat(deparse(g), sep="\n")
cat(deparse(g, control="useSource"), sep="\n")
dput(g)
setClass("F", contains="function", representation(a="numeric"))
h <- new("F", function(x) x + 1, a = 2)
print(h)
h
print(h, useSource=FALSE)
print.default(h)

setClass("G", representation(a="numeric")); i <- new("G", a=1); print(i); print.default(i); print(unclass(i))
j <- structure(function(x) x, class="foo", note=1); print(j); j; print.function(j)
k <- asS4(function(x) x); print(k); k
print(i, digits=3); print.default(i, quote=FALSE); print.default(g, digits=3); l <- list(g, i); print(l, digits=3)
setClass("N", contains="numeric"); n <- new("N", c(1.23456,2)); print(n, digits=3); print.default(n, digits=3); print.default(n)
