s <- function(v) { r <- serialize(v, NULL, xdr=TRUE); cat(deparse(substitute(v))[1], length(r), readBin(r[24:31],"raw",8)|>format(), "\n") }
f <- function(x, c="a") { class(x) <- c; x }
x <- 1:200; y <- x; attr(y,"a") <- 1; s(y); k <- as.character(1:200); s(k); s(f(k)); d <- c(5.5,1:199); s(d); s(f(d)); s(f(1:10)); s(f(1:63))
