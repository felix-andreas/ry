# balancePOSIXlt() computes on the calendar and leaves zones alone.
t <- function(e) tryCatch({v <- e; cat(deparse(unclass(v)), sep="\n")}, error=function(e) cat("E", deparse(conditionCall(e))[1], conditionMessage(e),"\n"))
p <- as.POSIXlt("2024-01-02 03:04:05", tz="Europe/Berlin"); attr(p,"balanced") <- NULL
q <- p; q$mon <- 6L; t(balancePOSIXlt(q)); q$mon <- 18L;  t(balancePOSIXlt(q)); q$isdst <- -1L; t(balancePOSIXlt(q)); q$isdst <- 1L; t(balancePOSIXlt(q))
q <- p; q$zone <- "zz"; q$gmtoff <- 77L; t(balancePOSIXlt(q)); q$sec <- c(1,99,NA,Inf); t(balancePOSIXlt(q)); q$zone <- c("a","b"); q$gmtoff <- c(NA,4L); t(balancePOSIXlt(q))
q <- as.POSIXlt("2024-03-31 01:30:00", tz="Europe/Berlin"); attr(q,"balanced") <- NULL; q$hour <- 2L; t(balancePOSIXlt(q)); q$hour <- 26L; t(balancePOSIXlt(q)); q$mday<-NA; t(balancePOSIXlt(q))
q <- as.POSIXlt("2024-03-31 01:30:00", tz="Europe/Berlin"); attr(q,"balanced") <- NULL; attr(q, "tzone") <- NULL; q$min <- 99L; t(balancePOSIXlt(q)); q$gmtoff <- NULL; t(balancePOSIXlt(q)); q$zone <- NULL;  t(balancePOSIXlt(q)); q$sec <- c(-3,-Inf, NaN); t(balancePOSIXlt(q))
q$sec <- c(1.5,60,61.25,NA); q$min <- 3:4; attr(q,"foo") <- 1; t(balancePOSIXlt(q)); t(balancePOSIXlt(q, TRUE, FALSE))
