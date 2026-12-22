# forceAndCall(), duplicated() and complete.cases() of unusual values, and the variables a method sees.
t <- function(e) withCallingHandlers(tryCatch(print(e), error=function(e) cat("E", deparse(conditionCall(e))[1], conditionMessage(e),"\n")), warning=function(w) {cat("W", deparse(conditionCall(w))[1], conditionMessage(w),"\n"); invokeRestart("muffleWarning")})
w <- 1; f <- 3
t(forceAndCall(1, w)); t(forceAndCall(1, zz)); t(forceAndCall(1, "w")); t(forceAndCall(1, 3)); t(forceAndCall(1, "sum", 1, 2)); t(forceAndCall(1, NULL)); t(forceAndCall(1, w, 2)); t(forceAndCall(1, quote(sum), 2)); t(forceAndCall(1,(w),2)); t(forceAndCall("a", sum, 2)); t(forceAndCall(1, "zz")); t(forceAndCall(1:2, sum, 2)); t(forceAndCall(1, "", 2)); 
t(duplicated(logical(0), list(1,2))); t(unique(logical(0), list(1:2,"a"))); t(duplicated(TRUE, list(1,2:3))); t(anyDuplicated(logical(0), list(1:3))); t(unique(integer(0), sum)); t(duplicated(1:2, sum)); t(duplicated(character(0), quote(a))); t(duplicated(NULL, sum)); t(duplicated(1:2, NULL)); t(duplicated(1:3, TRUE)); t(duplicated(list(), sum))
for (e in list(NULL, sum, quote(a), function(x) 1, quote(a+b), 1:3, expression(a), as.raw(1), 1i)) { t(complete.cases(list(e))); t(complete.cases(e)); t(complete.cases(1:3, e)) }
t(complete.cases()); t(complete.cases(list())); t(complete.cases(data.frame(a=I(list(1,2))))); t(complete.cases(vector("list",3))); t(complete.cases(list(1:3, 1:2)))
g <- function(x, ...) UseMethod("g"); g.default <- function(x, ...) ls(all.names=TRUE); g.a <- function(x, ...) NextMethod(); g.b <- function(x, ...) ls(all.names=TRUE); g.c <- function(x,...) NextMethod("g"); g.e <- function(x,...) NextMethod(object=x)
t(g(1)); t(g(structure(1,class="a"))); t(g(structure(1,class=c("a","b")))); t(g(structure(1,class=c("c","b")))); t(g(structure(1,class=c("a","c")))); t(g(structure(1,class="b"))); t(g.a(structure(1,class=c("a","b"))));t(g(structure(1,class=c("e","b"))))
t.a <- function(x) { r <- ls(all.names=TRUE); r }; t(g(structure(list(), class="a")))
Ops.zz <- function(e1, e2) ls(all.names=TRUE); t(structure(1,class="zz")+1); length.zz <- function(x) { cat(ls(all.names=TRUE),"\n"); 1L }; t(length(structure(1,class="zz"))); Summary.zz <- function(..., na.rm) ls(all.names=TRUE); t(max(structure(1,class="zz")))
print.zz <- function(x, ...) {cat(ls(all.names=TRUE), "\n"); NextMethod()}; print(structure(1, class="zz"))
"[.zz" <- function(x, i) {cat(ls(all.names=TRUE), "\n"); NextMethod()}; t(unclass(structure(1:3, class="zz")[2])); "[.yy" <- function(x, i) {cat(ls(all.names=TRUE), "\n"); 1}; t(structure(1:3, class=c("zz","yy"))[2])
m <- selfStart(data.frame(a=1), list(1), "", template=1); t(ls(environment(m),all.names=TRUE))
m <- selfStart(~a*x, function(mCall, data, LHS, ...) 1, "a"); t(ls(environment(m),all.names=TRUE)); print(environmentName(environment(m)))
