# The smallest limits of `max` when printing.
t <- function(e) withCallingHandlers(tryCatch(print(e), error=function(e) cat("E", deparse(conditionCall(e))[1], conditionMessage(e),"\n")), warning=function(w) {cat("W", deparse(conditionCall(w))[1], conditionMessage(w),"\n"); invokeRestart("muffleWarning")})
t(print(letters, max=1)); t(print(factor(letters), max=0)); t(print(matrix(1:4,2), max=1)); t(print(array(1:8,c(2,2,2)), max=0)); t(print(data.frame(a=1:3,b="x"), max=1)); t(print(1:10,max=-1)); t(print(1:10,max=NA)); options(max.print=100)
