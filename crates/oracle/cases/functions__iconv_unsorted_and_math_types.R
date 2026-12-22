# iconv() of lists, is.unsorted() of objects, and math functions of complex values.
t <- function(e) withCallingHandlers(tryCatch(print(e), error=function(e) cat("E", deparse(conditionCall(e))[1], conditionMessage(e),"\n")), warning=function(w) {cat("W", deparse(conditionCall(w))[1], conditionMessage(w),"\n"); invokeRestart("muffleWarning")})
t(iconv(list(2,4), "UTF-8", "ASCII")); t(iconv(list(NULL,1L), "UTF-8", "ASCII")); t(iconv(list(NULL,charToRaw("a")), "UTF-8", "ASCII")); t(iconv(list(), "UTF-8", "ASCII")); t(iconv(list(list(1)), "UTF-8", "ASCII")); t(iconv(list("a"), "UTF-8", "ASCII"));t(iconv(list(NULL,1L), "UTF-8", "ASCII",toRaw=TRUE));t(iconv(1:3, "UTF-8", "ASCII"));t(iconv(list(2,NULL), "UTF-8", "ASCII"));t(iconv(expression(a), "UTF-8", "ASCII"))
cat("unsorted\n")
t(is.unsorted(c(-1.5i,2+1i,1i))); t(is.unsorted(c(1i,2i))); t(is.unsorted(c(1i,1i),strictly=TRUE)); t(is.unsorted(c(1i,NA))); t(is.unsorted(c(NA,1i,2i),na.rm=TRUE))
t(is.unsorted(rep_len(c(-1.5i, complex(real = Inf, imaginary = -0), -1.5i), 10)))
t(is.unsorted(structure(list(1,2),units="m")));t(is.unsorted(list(1,2)));t(is.unsorted(list(1)));t(is.unsorted(list()));t(is.unsorted(as.raw(2:1)));t(is.unsorted(as.raw(1:2)));t(is.unsorted(NULL));t(is.unsorted(quote(a+b)));t(is.unsorted(globalenv()));t(is.unsorted(sum));t(is.unsorted(expression(a,b)));t(is.unsorted(quote(a)))
d <- data.frame(b = c(1e300, 1), key = c("1","2"), n = numeric(2), stringsAsFactors = TRUE); t(is.unsorted(d)); t(is.unsorted(data.frame(a=1:2)));t(is.unsorted(data.frame(a=2:1)));t(is.unsorted(data.frame(a=1:2,b=0)));t(is.unsorted(data.frame(a=1:2,b=0),strictly=TRUE))
x <- structure(3:1,class="zz"); t(is.unsorted(x)); t(is.unsorted(factor(c("b","a"))));t(is.unsorted(factor(c("a","b"))));t(is.unsorted(factor(c("a","b"),ordered=TRUE)));t(is.unsorted(as.Date(c(2,1))));t(is.unsorted(as.POSIXlt(as.Date(c(2,1)))));
t(is.unsorted(1:3,strictly=NA));t(is.unsorted(c("b","a")));t(is.unsorted(structure(list(3,1),class="q")))
cat("sd\n")
t(sd(c("1","a"))); t(var(c("a","b"))); t(sd(list(1,2)));t(var(array(c("1","b"),c(1,1,2))));t(sd(array(c("1","b"),c(1,1,2))));f<-factor(1:2);t(sd(f))
cat("choose\n")
t(choose(1i,2));t(choose(2,1i));t(beta(1i,2));t(lchoose(1i,2));t(lbeta(1i,1));t(atan2(1i,1));t(atan2("a",1));t(choose("a",1));t(psigamma(1i,1));t(besselJ(1i,1));t(choose(1i,"a"));t(choose("a",1i));t(gamma(1i));t(digamma(1i));t(lgamma(1i));t(log1p(1i));t(expm1(1i));t(dnorm(1i));t(besselI(1i,1,TRUE));t(floor(1i));t(ceiling(1i));t(trunc(1i));t(sign(1i));t(factorial(1i));t(cospi(1i));t(log2(1i));t(besselI(1i,1i));t(atan2(factor(1),1));t(atan2(NULL,1));t(atan2(list(1),1))
