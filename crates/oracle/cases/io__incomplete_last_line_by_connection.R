setwd(tempdir())
t <- function(e) withCallingHandlers(tryCatch(print(e), error=function(e) cat("E", deparse(conditionCall(e))[1], conditionMessage(e),"\n")), warning=function(w) {cat("W", deparse(conditionCall(w))[1], conditionMessage(w),"\n"); invokeRestart("muffleWarning")})
s <- "a,b\n1,\"2"; cat(s, file="f"); g <- gzfile("g","w"); cat(s, file=g); close(g); g <- bzfile("b","w"); cat(s, file=g); close(g); g <- xzfile("x","w"); cat(s, file=g); close(g)
h <- function(con) { cat(class(con),"\n"); t(read.csv(con)); try(close(con), silent=TRUE) }
h(file("f")); h(file("f","r")); h(file("f","r",blocking=FALSE)); h(file("g")); h(gzfile("g")); h(gzfile("g","r")); h(bzfile("b")); h(xzfile("x")); h(rawConnection(charToRaw(s))); h(textConnection(s)); h(pipe("cat f")); h(pipe("cat f","r")); h(gzcon(file("g","rb"))); h(file("f","rb")); h(gzcon(rawConnection(readBin("g","raw",100)),text=TRUE)); h(fifo("f","r"))
h <- function(con) { cat(class(con),"\n"); t(readLines(con)); t(isIncomplete(con)); t(readLines(con)); try(close(con), silent=TRUE) }
h(file("f")); h(file("f","r")); h(file("f","r",blocking=FALSE)); h(file("g")); h(gzfile("g")); h(gzfile("g","r")); h(bzfile("b")); h(xzfile("x")); h(rawConnection(charToRaw(s))); h(textConnection(s)); h(pipe("cat f")); h(pipe("cat f","r")); h(gzcon(file("g","rb"))); h(file("f","rb")); h(gzcon(rawConnection(readBin("g","raw",100)),text=TRUE)); 
