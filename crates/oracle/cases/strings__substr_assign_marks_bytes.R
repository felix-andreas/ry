# Replacing part of a string marked as bytes, and lists of such strings turned into text.
t <- function(e) withCallingHandlers(tryCatch(print(e), error=function(e) cat("E", deparse(conditionCall(e))[1], conditionMessage(e),"\n")), warning=function(w) {cat("W", deparse(conditionCall(w))[1], conditionMessage(w),"\n"); invokeRestart("muffleWarning")})
b <- "a\xfeb"; Encoding(b) <- "bytes"; f <- function(x) {cat(Encoding(x), "\n"); print(charToRaw(x[1]))}
x <- c(b,"\u00e9T"); substr(x,1,1) <- "Z"; f(x); x <- b; substr(x,1,1) <- "Z"; f(x)
x <- list(b,"b"); mode(x) <- "character"; f(x); substr(x,1,1) <- "Z"; f(x)
x <- c(b,TRUE); f(x); x <- b; substr(x,2,3) <- "\u00e9"; f(x); substr(x,2,2) <- b; f(x)
x <- c(a=b); f(substring(x,2)); f(substr(x,2,2)); regmatches(x,1) <- "a"
