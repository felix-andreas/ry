t <- function(e) print(tryCatch(e, error = function(e) conditionMessage(e)))
t(dim(nchar(matrix(list(1, 2), 1)))); t(nchar(matrix(1:2, 1))); t(nchar(list(a=1,b="xx"))); t(nchar(c(a=1)));t(nchar(array(c("a","b"),2)))
t(nchar(structure(list(1,2), dim=1:2, dimnames=list("a",c("x","y"))))); t(nchar(structure(expression(1,b), names=c("u","v")))); t(nchar(structure(list(1,2), names=c("a","b"), dim=2L))); t(nzchar(matrix(list(1,2),1))); t(nzchar(list(a=1,b=2))); t(nchar(quote(a))); t(nzchar(quote(a)));t(nzchar(matrix(1:2,1)))
