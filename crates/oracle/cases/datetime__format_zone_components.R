# Time zone and weekday components that disagree with the date.
f <- function(x, k="%Z|%z|%j|%a|%s") cat(format.POSIXlt(x, k, usetz=TRUE), "\n")
mk <- function(n, tz, dst=0L) { p <- as.POSIXlt("2024-01-02 03:04:05", tz="Europe/Berlin"); a <- unclass(p)[1:n]; a$isdst <- dst; if (n>9) a$zone <- "zz"; if (n>10) a$gmtoff <- 60L; attr(a,"tzone") <- tz; class(a) <- c("POSIXlt","POSIXt"); a}
for (tz in list(NULL, "Europe/Berlin", c("Europe/Berlin","AA","BB"), "UTC", "")) for (d in c(-1L,0L,1L)) {cat("#", tz, d, "\n"); for (n in 9:11) f(mk(n, tz, d)) }
for (tz in c("UTC","Europe/Berlin")) { p <- as.POSIXlt("2024-01-02 03:04:05", tz=tz)
p$yday <- 100L; p$wday <- 5L; f(p, "%j %a %u %w %A %U %W %V %G %d"); p$min <- 61L;  f(p, "%j %a %u %w %A %U %W %V %G %d %H"); p$min <- 1; p$wday <- 9L; f(p, "%j %a %u %w %d"); p$wday <- NA_integer_; f(p, "%j %a %u %w %d");  p$wday <- 1L; p$yday <- NA_integer_; f(p, "%j %a %u %w %d"); p$yday <- 400L; f(p, "%j %a %u %w %d");p$sec <- 60; p$yday <- 7L; f(p, "%j %a %u %w %d %S") ; p$sec <- 61; p$yday <- 7L; f(p, "%j %a %u %w %d %S"); p$sec<-3; p$mday <- 31L; p$mon <- 1L; f(p, "%j %a %u %w %d %S"); p$mday <- 0L;  f(p, "%j %a %u %w %d %S")}
