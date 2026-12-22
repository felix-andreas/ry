# The checks of `qr.influence()`.
t <- function(e) withCallingHandlers(tryCatch(print(e), error=function(e) cat("E", deparse(conditionCall(e))[1], conditionMessage(e),"\n")), warning=function(w) {cat("W", deparse(conditionCall(w))[1], conditionMessage(w),"\n"); invokeRestart("muffleWarning")})
q <- qr(matrix(c(1,2,3,4,5,7),3))
t(qr.influence(q, c(1,2,3.5))); t(qr.influence(q, c(1,2,NA))); t(qr.influence(q, matrix(1:6/2,3)))
t(qr.influence(q, c(1,2,3), tol="a")); t(qr.influence(q, c(1,2,3), tol=NA)); t(qr.influence(q, c(1,2,3), tol=list(1))); t(qr.influence(q, c(1,2,3), tol=1L)); t(qr.influence(q, c(1,2,3), tol=NULL))
t(qr.influence(sum,1)); t(qr.influence(1:3,2)); t(qr.influence(list(qr=matrix(1),qraux=1,rank=1), 1)); t(qr.influence(list(qr=matrix(1),qraux=1), 1))
