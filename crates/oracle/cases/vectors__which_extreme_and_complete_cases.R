# The `xtfrm()` keys of which.max(), and complete.cases() of every type.
t <- function(e) withCallingHandlers(tryCatch(print(e), error=function(e) cat("E", deparse(conditionCall(e))[1], conditionMessage(e),"\n")), warning=function(w) {cat("W", deparse(conditionCall(w))[1], conditionMessage(w),"\n"); invokeRestart("muffleWarning")})
r <- function(...) for (x in as.list(substitute(list(...)))[-1]) { cat("#", deparse(x)[1], "\n"); eval(bquote(t(.(x)))) }
o <- structure(list(3,1),class="dd")
for (v in list(c(1i,2i), as.raw(1:2), c(FALSE,TRUE), NULL, quote(a), c("1","2"), list(2,5), c(b=1L,a=4L), c("2",NA), sum, expression(1,2), factor(c("x","y")), structure(1:2,class="dd"), structure(c("1","2"),class="zzz"))) { xtfrm.dd <- function(x) v; cat(deparse(v)[1], ""); r(which.max(o)) }
x <- structure(1:3, class="dd"); xtfrm.dd <- function(x) c("1","9"); r(which.max(x)); xtfrm.dd <- function(x) list(1,9);  r(which.max(x), which.min(x))
for (v in list(expression(a), sum, quote(a), globalenv(), quote(a+b), as.raw(1), 1i, list(expression(a)), list(quote(a)), list(sum), list(pairlist(1)), list(NULL), list(list(1)))) { cat(deparse(v)[1], ""); r(complete.cases(v), complete.cases(1:3, v), complete.cases(v, 1:3),complete.cases(1:3, 1:2, v)) }
