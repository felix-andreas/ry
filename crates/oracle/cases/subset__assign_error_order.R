# A subscript that cannot be used is reported before a value that cannot be stored.
t <- function(e) withCallingHandlers(tryCatch(print(e), error=function(e) cat("E", deparse(conditionCall(e))[1], conditionMessage(e),"\n")), warning=function(w) {cat("W", deparse(conditionCall(w))[1], conditionMessage(w),"\n"); invokeRestart("muffleWarning")})
x <- 1:4; t({x[1e10] <- c(FALSE,NA); 1}); t({x[c(-1,2)] <- quote(a); 1}); t({x[["a","b"]] <- 1}); t({x[c(-1,2)] <- as.name("a")}); l <- list(1); t({l[c(-1,2)] <- NULL}); t({x[c(-1,NA)] <- 1L}); t({x["a"] <- quote(a)}); t({x[quote(a)] <- quote(b)}); t({x[5e9] <- quote(b)})
x <- 1:4; t({x[quote(a)] <- 1L; x}); t({x[quote(a)] <- quote(b)}); t({x[quote(a)] <- quote(b+1)});t({x[sum] <- sum}); t({x[list(1)] <- quote(b)}); t({x[[quote(a)]] <- quote(b)}); t(x[quote(a)])
l <- list(1,2); t({l[quote(a)] <- 1L}); t({l[quote(a)] <- sum}); t({l[quote(a)] <- quote(a+b)}); t({l[quote(a)] <- NULL});t({l[sum] <- list()})
