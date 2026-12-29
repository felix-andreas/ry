# The generators and distribution functions at infinite, zero, negative and missing parameters.
v <- c(Inf, 0, -1, NaN)
g <- list(rexp=1, rchisq=1, rgeom=1, rpois=1, rt=1, rsignrank=1, rnorm=2, runif=2, rgamma=2, rbeta=2, rbinom=2, rnbinom=2, rcauchy=2, rlogis=2, rlnorm=2, rweibull=2, rf=2, rwilcox=2)
sh <- function(lab, e) { w <- NULL; r <- tryCatch(withCallingHandlers(e, warning=function(c) {w <<- c(w, conditionMessage(c)); invokeRestart("muffleWarning")}), error=function(c) paste("E", conditionMessage(c))); cat(lab, ":", format(r, digits=12), "|", w, "| ", runif(1), "\n") }
for (n in names(g)) { f <- get(n); if (g[[n]]==1) for (a in v) { set.seed(1); sh(paste(n,a), f(3,a)) } else for (a in v) for (b in v) { if (n %in% c("rnbinom") ) {set.seed(1); sh(paste(n,a,"mu",b), f(3,a,mu=b))}; set.seed(1); sh(paste(n,a,b), f(3,a,b)) } }
for (a in v) for (b in v) { set.seed(1); sh(paste("rchisq ncp",a,b), rchisq(3,a,ncp=b)); set.seed(1); sh(paste("rt ncp",a,b), rt(3,a,ncp=b)); set.seed(1); sh(paste("rhyper",a,b), rhyper(3,a,b,2)); set.seed(1); sh(paste("rbeta ncp",a,b), rbeta(3,a,2,ncp=b)); set.seed(1); sh(paste("rf ncp",a,b), rf(3,a,2,ncp=b));  set.seed(1); sh(paste("rmultinom",a,b), as.vector(rmultinom(2,3,c(a,b)))) }
q <- c(-1, 0, 0.3, 1, 2, Inf, NA)
two <- c("norm", "unif", "gamma", "beta", "binom", "nbinom", "cauchy", "logis", "lnorm", "weibull", "f", "wilcox")
for (n in two) for (p in c("d", "p", "q")) for (a in c(Inf, 2.5)) for (b in c(Inf, 0, 1)) sh(paste(p, n, a, b), get(paste0(p, n))(q, a, b))
for (b in c(Inf, 0, -1)) sh(paste("qchisq ncp", b), qchisq(q, 0, b))
for (b in c(0, -1)) sh(paste("qbeta ncp", b), qbeta(q, 1, 2, b))
for (b in c(Inf, 0, -1, 2)) sh(paste("pbeta ncp", b), pbeta(q, Inf, 2, b))
for (call in expression(dwilcox(1, 3e9, 3), dwilcox(1, 3, 3e9), pwilcox(1, 3e9, 3), qwilcox(0.5, 3, 3e9), dwilcox(1:3, Inf, 2), rwilcox(1, 3e9, 3))) print(tryCatch(eval(call), error = conditionMessage, warning = conditionMessage))
