# `substr`, `substr<-`, `strtrim` and `chartr` on a string with an invalid byte, unmarked and
# marked UTF-8 or Latin-1.
f <- function(e) withCallingHandlers(tryCatch(print(e), error=function(e) cat("E:",conditionMessage(e),"|",deparse(conditionCall(e))[1],"\n")), warning=function(w){cat("W:",conditionMessage(w),"|",deparse(conditionCall(w))[1],"\n");invokeRestart("muffleWarning")})
i <- "ab\xfcc"; u <- `Encoding<-`("ab\xfcc","UTF-8"); l <- `Encoding<-`("ab\xfcc","latin1")
for (s in list(i,u,l)) { cat("--\n"); for (r in list(c(1,2),c(1,3),c(1,4),c(3,2),c(4,3),c(5,9),c(4,4),c(2,0),c(9,9))) {f(charToRaw(substr(s,r[1],r[2]))); f({y<-s; substr(y,r[1],r[2]) <- "xyzwq"; charToRaw(y)});}; f(charToRaw(strtrim(s,2))); f(charToRaw(strtrim(s,3)));f(charToRaw(strtrim(s,0))); f(charToRaw(chartr("a","b",s))); f(chartr(s,"wxyz","ab")); f(chartr("a",s,"ab")); f(chartr("abcdefgh",s,"ab")); f(chartr("a","b",c("a",NA,s))) }
