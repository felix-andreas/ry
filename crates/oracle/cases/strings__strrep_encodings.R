# strrep() keeps the bytes and the encoding mark.
t <- function(e) withCallingHandlers(tryCatch(print(e), error=function(e) cat("E", deparse(conditionCall(e))[1], conditionMessage(e),"\n")), warning=function(w) {cat("W", deparse(conditionCall(w))[1], conditionMessage(w),"\n"); invokeRestart("muffleWarning")})
x <- c(iconv("é", "UTF-8", "latin1"), "é", "a", NA)
b <- "\xe9"; Encoding(b) <- "bytes"
y <- strrep(x, 2); print(Encoding(y)); print(lapply(y, charToRaw))
t(Encoding(strrep(b, 3)))
t(charToRaw(strrep(b, 3)))
t(Encoding(strrep("\xe9", 2)))
t(charToRaw(strrep("\xe9", 2)))
t(strrep("ab", 0))
