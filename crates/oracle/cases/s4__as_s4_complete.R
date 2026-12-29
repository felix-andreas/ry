# asS4(complete =) says what becomes of an object that loses its S4 bit: 2 leaves it alone when
# the data part cannot stand for it.
p <- function(e) print(tryCatch(e, error = conditionMessage, warning = conditionMessage))
f <- getClass("MethodDefinition")
p(isS4(asS4(f, FALSE, 2)))
p(isS4(asS4(f, FALSE, 1)))
p(isS4(asS4(f, FALSE, TRUE)))
p(isS4(asS4(f, FALSE, FALSE)))
setClass("num", contains="numeric"); n <- new("num", 1:3+0)
for (k in 0:3) {r <- asS4(n, FALSE, k); p(isS4(r)); p(attributes(r)); p(isS4(n))}
setClass("E", contains="environment"); e <- new("E")
for (k in 1:2) {r <- asS4(e, FALSE, k); p(isS4(r)); p(typeof(r))}
setClass("L", contains="list", representation(a="numeric")); l <- new("L", list(1), a=2)
for (k in 1:2) {r <- asS4(l, FALSE, k); p(isS4(r)); print(r)}
setClass("P", representation(a="numeric")); q<-new("P", a=1); for (k in 1:2) {r <- p(asS4(q, FALSE, k)); p(isS4(r)); p(class(r))}
s <- asS3(n); p(s); p(isS4(asS4(1))); p(asS4(1,TRUE,2))
p(asS4(1,NA)); p(asS4(1,c(TRUE,FALSE))); p(asS4(1,TRUE,NA)); p(asS4(1, "a"))
