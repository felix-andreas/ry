vals <- list(from=list(M=quote(expr=), a=1, b=5L, c=0, d=2.5, e=NA, f=c(1,2), g="3", h=NULL, i=TRUE, j=structure(3,names="q"), k=Inf,m=numeric(), n=list(2)),
 to=list(M=quote(expr=), a=1, b=5L, c=0, d=7.5, e=NA_real_, f=c(1,2), g="3", h=NULL, i=-4L, k=-Inf),
 by=list(M=quote(expr=), a=1, b=2L, c=0, d=0.5, e=NA, f=c(1,2), g="2", h=NULL, i=-1L, j=-2, k=Inf, l=1e-3),
 length.out=list(M=quote(expr=), a=1, b=5L, c=0, d=2.5, e=NA, f=c(3,2), g="3", h=NULL, i=-0.3, j=-3, k=Inf,l=2L),
 along.with=list(M=quote(expr=), a=1:3, b=NULL, c=list(1)))
show <- function(id, cl) { w <- NULL; r <- withCallingHandlers(tryCatch(eval(cl), error=function(e) paste("E", deparse(conditionCall(e))[1], conditionMessage(e))), warning=function(w_) { w <<- c(w, paste(deparse(conditionCall(w_))[1], conditionMessage(w_))); invokeRestart("muffleWarning")})
 cat(id, paste(substr(deparse(r),1,90)[1]), typeof(r), length(r), if (length(w)) paste("W", w), "\n") }
n <- lengths(vals)
g <- function(ix) { a <- Map(function(v, i) v[[i]], vals, ix); id <- paste0(mapply(function(v,i) names(v)[i], vals, ix), collapse=""); keep <- !vapply(a, identical, NA, quote(expr=)); show(id, as.call(c(quote(seq.int), a[keep]))) }
for (i in c(1, 2, 5, 7)) for (j in c(1, 2, 5, 7, 11)) for (k in c(1, 2, 4, 5, 6, 10, 12)) g(c(i, j, k, 1, 1))
for (i in c(1,2,5,7)) for (j in c(1,5,7)) for (l in seq_len(n[4])) { g(c(i,j,1,l,1)); }
for (i in c(1,5)) for (k in c(1,2,4,6,9,12)) for (l in c(3,4,5)) { g(c(i,1,k,l,1)); g(c(1,i,k,l,1)); g(c(i,3,k,l,1)) }
for (i in 1:n[1]) for (m in 2:4) { g(c(i,1,1,1,m)); g(c(i,3,1,1,m)); g(c(1,1,1,1,m)); g(c(i,1,3,1,m)); g(c(i,1,1,3,m)) }
for (l in 1:n[4]) g(c(1,1,1,l,1)); for (l in 1:n[3]) g(c(1,1,l,1,1)); for (l in 1:n[2]) g(c(1,l,1,1,1))
