# identical(ignore.bytecode = FALSE) tells a compiled closure from an uncompiled one.
f <- function(x) x + 1
g <- function(x) x + 1
options(keep.source=FALSE)
p <- function(...) print(c(...))
a <- eval(quote(function(x) x + 1)); b <- eval(quote(function(x) x + 1))
p(identical(a, b), identical(a, b, ignore.bytecode=FALSE))
p(identical(a, a, ignore.bytecode=FALSE))
ca <- compiler::cmpfun(a)
p(identical(a, ca), identical(a, ca, ignore.bytecode=FALSE), identical(ca, ca, ignore.bytecode=FALSE))
cb <- compiler::cmpfun(b)
p(identical(ca, cb), identical(ca, cb, ignore.bytecode=FALSE))
c2 <- ca
p(identical(ca, c2, ignore.bytecode=FALSE))
c3 <- ca; attr(c3,"k") <- 1; attr(c3,"k") <- NULL
p(identical(ca, c3, ignore.bytecode=FALSE))
p(identical(list(a), list(ca), ignore.bytecode=FALSE))
p(identical(sd, sd, ignore.bytecode=FALSE))
s2 <- sd; environment(s2) <- globalenv(); s3 <- sd; environment(s3) <- globalenv()
p(identical(s2, s3, ignore.bytecode=FALSE), identical(s2, s3))
h <- eval(quote(function(x) x + 1)); for (i in 1:5) h(1)
k <- eval(quote(function(x) x + 1))
p(identical(h, k), identical(h, k, ignore.bytecode=FALSE))
p(identical(body(a), body(ca), ignore.bytecode=FALSE))
