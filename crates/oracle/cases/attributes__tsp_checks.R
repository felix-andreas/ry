# The checks on a `tsp` attribute.
t <- function(e) withCallingHandlers(tryCatch(print(e), error=function(e) cat("E", deparse(conditionCall(e))[1], conditionMessage(e),"\n")), warning=function(w) {cat("W", deparse(conditionCall(w))[1], conditionMessage(w),"\n"); invokeRestart("muffleWarning")})
x <- 1:3; t(tsp(x) <- c(1,3,1)); t(tsp(x) <- c(1,4,1)); t(tsp(x) <- 1:2);t(tsp(x) <- c(1,3,NA)); t(tsp(x) <- c(1,3,-1)); t(tsp(x) <- "a"); t(tsp(x) <- c("1","3","1"))
t(tsp(x) <- 1:3); t(tsp(x) <- c(1L,3L,1L)); t(typeof(tsp(x))); t(tsp(x) <- c(1,3,0)); t(tsp(x) <- c(NA,3,1)); t(tsp(x) <- c(1,3+1e-6,1)); t(tsp(x) <- c(1,3+1e-4,1)); t(tsp(x) <- c(1,2,2)); t(tsp(x) <- c(3,1,1)); t(tsp(x) <- list(1,3,1)); t(tsp(x) <- TRUE); t(tsp(x) <- numeric(0)); t(tsp(x) <- as.raw(c(1,3,1)))
t(tsp(x) <- factor(1:3)); t(tsp(x) <- structure(c(a=1,b=3,c=1))); x
t(attr(x, "tsp") <- c(1,4,1)); t(attributes(x) <- list(tsp=c(1,4,1))); t(structure(1:3, tsp=c(1,4,1))); t(structure(1:3, tsp=c(1,3,1), class="ts"))
z <- list(1,2,3); t(tsp(z) <- c(1,3,1)); z; m <- matrix(1:6,3); t(tsp(m) <- c(1,3,1)); t(tsp(m) <- c(1,6,1)); str(m)
d <- data.frame(b=1:30); t(tsp(d) <- c(1,30,1)); t(tsp(d) <- c(1,1,1)); str(d)
n <- NULL; t(tsp(n) <- c(1,3,1)); t(tsp(n) <- c(1,0,1)); i <- integer(0); t(tsp(i) <- c(1,0,1)); t(tsp(i) <- c(1,1,1))
f <- function(x) x; t(tsp(f) <- c(1,1,1)); t(attr(f,"tsp") <- c(1,2,1)); e <- new.env(); t(attr(e,"tsp") <- c(1,1,1)); q <- quote(a+b); t(attr(q,"tsp") <- c(1,3,1)); t(attr(q,"tsp") <- c(1,2,1))
x <- 1:3;  t(tsp(x) <- c(1,Inf,1)); t(tsp(x) <- c(1,3,Inf)); t(tsp(x) <- c(1,1,1e9)); t(tsp(x) <- c(1,3,NaN))
t(ts(sum)); t(ts(function(x) x, 1:17)); t(ts(quote(a))); t(ts(NULL)); t(ts(globalenv())); t(ts(list(1,2), names="a"))
t(na.contiguous(d)); t(na.contiguous(data.frame(val=c(TRUE,NA,FALSE))))
t(ts(d, 1, 30)); t(ts(data.frame(val=TRUE))); x[5] <- 1L
y <- ts(1:4); y[7] <- 1L; attributes(y); y <- ts(1:4); length(y) <- 6; attributes(y); y <- ts(1:4); y[[6]] <- 1; attributes(y); dim(y) <- c(2,3); attributes(y)
