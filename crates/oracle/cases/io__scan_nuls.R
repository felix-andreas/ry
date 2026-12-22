setwd(tempdir())
t <- function(e) withCallingHandlers(tryCatch(print(e), error=function(e) cat("E", deparse(conditionCall(e))[1], conditionMessage(e),"\n")), warning=function(w) {cat("W", deparse(conditionCall(w))[1], conditionMessage(w),"\n"); invokeRestart("muffleWarning")})
w <- function(x) writeBin(if (is.raw(x)) x else charToRaw(x), "f")
for (s in c('"5" "\n', '"5" "', '"5" "a\n\n', 'a "b', '"\n', '"x" "\\', "'a\n b")) { w(s); t(scan("f", "", quiet=TRUE)); t(scan("f", "", quiet=TRUE, sep=" ")); t(readLines("f")); t(read.table("f", header=FALSE)) }
# nul bytes
n <- as.raw(0)
for (s in list(c(charToRaw("a b\nc"), n, charToRaw(" d\n")), c(charToRaw("X\n"), n, n, charToRaw("\nfoo\n")), c(charToRaw("a"),n,charToRaw("b\n"),n,charToRaw("q z\n1 2 3")), c(n), c(n, n, charToRaw("\n"), n))) { w(s); t(scan("f", "", quiet=TRUE)); t(scan("f", "", quiet=TRUE, sep=",")); t(readLines("f")); t(readLines("f", skipNul=TRUE)); t(scan("f","",quiet=TRUE,skipNul=TRUE)); t(read.table("f")); t(read.table("f", header=TRUE)); t(count.fields("f")); t(read.csv("f", skipNul=TRUE)); t(read.table("f",fill=TRUE)) }
