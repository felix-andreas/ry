# Which components of a POSIXlt each conversion checks.
t <- function(e) suppressWarnings(tryCatch({v <- e; cat(deparse(unclass(v)), "\n")}, error=function(e) cat("E", deparse(conditionCall(e))[1], conditionMessage(e),"\n")))
p <- as.POSIXlt("2024-01-02 03:04:05", tz="UTC"); attr(p,"balanced") <- NULL
u <- p; class(u) <- NULL
s <- function(i, v, cl=TRUE) { x <- u; x[[i]] <- v; if (cl) class(x) <- c("POSIXlt","POSIXt"); x }
xs <- list(); for (i in 1:11) xs[[paste0("chr",i)]] <- s(i, "a"); xs$log9 <- s(9, FALSE); xs$num10 <- s(10, 3); xs$log2 <- s(2, TRUE); xs$real4 <- s(4,3.9); xs$list6 <- s(6,list(1)); xs$chr4nc <- s(4,"a",FALSE); xs$nc <- s(1,2,FALSE); y <- u[1:9]; class(y) <- "POSIXlt"; xs$nine <- y; y <- u[1:10]; class(y) <- "POSIXlt"; xs$ten <- y
y <- u; names(y)[10] <- "q"; class(y) <- "POSIXlt"; xs$q10 <- y;  y <- u; names(y)[7] <- "q"; class(y) <- "POSIXlt"; xs$q7 <- y; y <- u; names(y)[9] <- "q"; class(y) <- "POSIXlt"; xs$q9 <- y;y <- u; names(y)[5] <- NA; class(y) <- "POSIXlt"; xs$na5 <- y
xs$null11 <- s(11, integer()); xs$one <- 1; xs$lst <- structure(list(1), class="POSIXlt"); xs$null <- NULL; xs$r11 <- s(11, 3.5); xs$raw3 <- s(3, as.raw(1))
xs$emp <- structure(list(), class="POSIXlt"); xs$dbl <- s(3, c(1.2,NA,Inf))
for (n in names(xs)) { x <- xs[[n]]; cat("##", n, "\n"); t(.Internal(balancePOSIXlt(x, FALSE, FALSE))); t(.Internal(as.POSIXct(x, "UTC"))); t(.Internal(format.POSIXlt(x, "%Y %d %H", FALSE, 3L))); t(.Internal(format.POSIXlt(x, "%Y %d %Z %j", TRUE, NULL))); t(.Internal(POSIXlt2Date(x))); t(.Internal(balancePOSIXlt(x, TRUE, FALSE))) }
t(as.POSIXct.POSIXlt(u, 3)); t(format.POSIXlt(xs$chr4, 3));  t(.Internal(format.POSIXlt(xs$chr4, 3, FALSE,0L))); t(.Internal(format.POSIXlt(p, "%Y", NA,0L))); t(.Internal(format.POSIXlt(p, NA_character_, NA,0L)));t(.Internal(format.POSIXlt(p, "%OS", FALSE,NA))); t(.Internal(format.POSIXlt(p, "%OS", FALSE,7L))); t(.Internal(format.POSIXlt(p, "%OS", FALSE,"a"))); t(.Internal(format.POSIXlt(p, character(), FALSE,NULL)))
t(.Internal(balancePOSIXlt(p, NA, FALSE))); t(.Internal(balancePOSIXlt(xs$one, FALSE, NA))); t(.Internal(balancePOSIXlt(xs$one, 1:2, FALSE)));t(.Internal(balancePOSIXlt(p, 1, "TRUE")));t(.Internal(balancePOSIXlt(p, "a", "TRUE")));t(.Internal(balancePOSIXlt(p, NULL, "TRUE")))
t(balancePOSIXlt(u)); t(unCfillPOSIXlt(u)); t(unCfillPOSIXlt(xs$chr3)); t(unCfillPOSIXlt(xs$one)); t(unCfillPOSIXlt(list(1)))
