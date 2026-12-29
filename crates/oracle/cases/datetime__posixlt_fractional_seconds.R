# Fractional seconds of a POSIXlt keep every bit through normalization and conversion to text.
options(digits=17)
x <- as.POSIXlt("2006-08-07 19:33:02", tz = "UTC"); x$sec <- pi
print(x$sec)
y <- balancePOSIXlt(x); print(y$sec); print(unclass(y)$sec)
print(round(pi, 14L)); print(round(pi, 13)); print(as.character(round(pi,14)))
print(round(c(pi, exp(1), 1/3, 2/3, 1e10/3), 14)); s <- y$sec
print(sprintf("%s", s)); print(round(y$sec[TRUE], 14L))
print(paste0("", as.character(s)))
o<-options(scipen=15); print(as.character(round(s,14))); print(as.character(pi)); print(as.character(1/3));print(as.character(c(pi,exp(1),1e-5/3,1e5/3)))
print(paste(pi)); print(pi)
x <- as.POSIXlt("2006-08-07 19:33:02", tz = "UTC")
for (s in c(-1e-9, 59.9999999999, 60.25, 61.5, 75.123456, -3.25, 1e5+.5, 0.999999, NA, Inf)) { x$sec <- s; y <- balancePOSIXlt(x); print(c(y$sec, y$min, y$hour, y$mday)); print(c(format(x, "%M:%OS6"), format(x), as.character(x), format(as.Date(x)))) }
x <- as.POSIXlt(c("2024-01-31 23:59:59.123456","2024-02-29"), tz="UTC"); print(as.character(x)); x$mday <- x$mday + 31L; print(as.character(x)); print(balancePOSIXlt(x, classed=FALSE)$sec)
