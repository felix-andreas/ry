# A classed element of a list matrix that formats as NA prints as NA.
ch <- outer(0:2, 0:2, \(U,w) paste("2026", U,w))
lt  <- strptime(ch, "%Y %U %w")
a <- array(lt, dim(ch)); typeof(a); attributes(a); a[1:3]
a
matrix(list(as.POSIXlt("2026-01-04"),as.Date(NA)),1)
m <- matrix(list(as.Date(NA), as.POSIXct(NA), factor(NA), as.Date("2020-01-01"), factor("a"), as.POSIXlt(NA), structure(NA,class="zz"), structure(NA_character_,class="noquote"), as.difftime(NA_real_,units="secs"), numeric_version("1.2")),2)
m
list(as.Date(NA), factor(NA))
d <- data.frame(x=1:2); d$l <- list(as.Date(NA), as.Date("2020-01-01")); d
