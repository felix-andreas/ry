# GNU R stops padding a number at 999 columns.
r <- function(...) for (x in as.list(substitute(list(...)))[-1]) { cat(deparse(x)[1], ":", nchar(capture.output(print(eval(x)))), "\n") }
n <- strrep("a", 1500); p <- c("p","b")
r(matrix(c("a","b"),2, dimnames=list(p,n)), matrix(c("a","b"),2, dimnames=list(NULL,n)), matrix(1:2,2, dimnames=list(p,n)), matrix(c("a","b"),2, dimnames=list(c(n,"b"),NULL)), matrix(1:2,2, dimnames=list(c(n,"b"),NULL)),
 matrix(c(TRUE,NA),2, dimnames=list(p,n)), matrix(as.raw(1:2),2, dimnames=list(p,n)), matrix(list(1,"b"),2, dimnames=list(p,n)), matrix(list(n,"b"),2), matrix(c(1.5,2),2, dimnames=list(p,n)), table(c(n,"b")), data.frame(a=c(n,"b")), noquote(matrix(c("a","b"),2, dimnames=list(p,n))), matrix(c("a",NA),2, dimnames=list(p,n)))
r2 <- function(...) for (x in as.list(substitute(list(...)))[-1]) { cat(deparse(x)[1], ":", nchar(capture.output(print(eval(x), right=TRUE))), "\n") }
r2(matrix(c("a","b"),2, dimnames=list(p,n)), matrix(c(n,"b"),2), matrix(c("a",NA),2, dimnames=list(p,n)))
m <- matrix(1:4,2,dimnames=list(p,c(n,"z"))); r(m, m+0.5, m>2); 
