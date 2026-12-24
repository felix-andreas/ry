# POSIXlt values whose `tzone` attribute is missing, empty, too long or of another type.
t <- function(e) tryCatch(print(e), error=function(e) cat("E:", conditionMessage(e), "\n"))
x <- as.POSIXlt("2020-01-02", tz="UTC"); y <- x; attr(y,"tzone") <- TRUE; z <- x; attr(z, "tzone") <- NULL; w<-x; attr(w,"tzone") <- character(); v<-x;attr(v,"tzone")<-c("UTC","a")
u <- x; attr(u,"tzone") <- c("a","b","c","d"); q<-x; attr(q,"tzone")<-factor("UTC")
for (k in list(y,z,w,v,u,q)) { cat("--\n"); t(as.POSIXct(k,tz="UTC")); t(format.POSIXlt(k)); t(as.Date(k)); t(attributes(balancePOSIXlt(k))$tzone) }
