t <- function(e) print(tryCatch(e, error = function(e) conditionMessage(e)))
w <- function(e) t(withCallingHandlers(e, warning = function(w) { cat("W:", conditionMessage(w), "| ", deparse(conditionCall(w))[1], "\n"); invokeRestart("muffleWarning") }))
w(log2(0i)); w(log10(0i)); w(log1p(-2)); w(log(0i)); w(log2(-1)); w(log(0i, 2)); w(log(-1+0i))
w(log2(c(0i,NA))); w(log10(-1)); f <- function(x) log2(x); w(f(-1)); w(f(0i)); g <- function(x) log(x); w(g(-1)); w(log(-1)); w(log(-1, 2)); w(log(c(1,-1), 3)); w(exp(NaN)); w(sqrt(-1)); w(sqrt(-1+0i)); w(gamma(-1)); w(lgamma(-1)); w(atan2(Inf,NaN)); w(besselJ(1,-1)); w(f(-1L)); w(log2(-1L)); w(sapply(-1, log2)); w(log2(x=-1)); w(sapply(0i, log10))
