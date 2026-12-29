# options(check.bounds = TRUE) warns about an assignment that extends its target, in compiled and
# interpreted code.
t <- function(e) withCallingHandlers(tryCatch(e, error = function(e) print(e)), warning = function(w) { print(w); invokeRestart("muffleWarning") })
# Compiled first, because GNU R's compiler extends lists of its own.
g1 <- compiler::cmpfun(function(n) { x <- integer(); for (i in 1:n) x[i] <- i; x })
g2 <- compiler::cmpfun(function(n) { x <- integer(); for (i in 1:n) x[[i]] <- i; x })
g3 <- compiler::cmpfun(function(n) { x <- list(); for (i in 1:n) x[[i]] <- i; x })
g4 <- compiler::cmpfun(function(n) { x <- list(); for (i in 1:n) x[[length(x) + 1L]] <- i; x })
g5 <- compiler::cmpfun(function(n) { x <- c(); for (i in 1:n) x[length(x) + 1L] <- i; x })
options(check.bounds = TRUE)
f <- function() { x <- 1:3; t(x[5] <- 1L); t(x[[7]] <- 1L); t(x[8] <- 1L); x }; print(f())
x <- 1:3; t(x[5] <- 1L); x <- list(1); t(x[[3]] <- 1); t(x[4] <- list(1)); t(x["a"] <- 1); t(x[["b"]] <- 1); t(x$c <- 1); print(length(x))
x <- c(a = 1); t(x["b"] <- 2); t(x[["c"]] <- 2); t(x[c(TRUE, TRUE, TRUE, TRUE, TRUE)] <- 2); print(x)
t(print(length(g1(3)))); 
t(print(length(g2(3))))
t(print(length(g3(3))))
t(print(length(g4(3))))
t(print(length(g5(3))))
x <- NULL; t(x[2] <- 1); x <- NULL; t(x[["a"]] <- 1); x <- NULL; t(x$a <- 1); x <- quote(f(x)); t(x[[4]] <- 1); t(x[5] <- list(1)); x <- expression(a); t(x[[3]] <- 1); t(x[4] <- expression(b))
x <- 1:3; t(length(x) <- 5); t(append(1:3, 4)); d <- data.frame(a = 1:2); t(d$b <- 1); t(d[3, 1] <- 1L); t(d[["z"]] <- 2); m <- matrix(1:4, 2); t(m[3, 1] <- 1L); t(m[7] <- 1L); x <- 1:3; t(x[-5]<-1L); x <- 1:3; t(x[5] <- 2.5); x <- 1:3; t(x[5]<-"a"); t(x[7:9]); x<-pairlist(a=1); t(x[[3]]<-1); t(x$b <- 2); t(x[5]<-list(1)); x <- factor("a"); t(x[3] <- "a"); names(x)
options(check.bounds = NA); x <- 1:3; t(x[5] <- 1L); t(options(check.bounds = 1L)); t(x[7] <- 1L); t(options(check.bounds = "a")); print(getOption("check.bounds"));t(options(check.bounds=c(TRUE,TRUE))); t(options(check.bounds = NULL)); print(getOption("check.bounds"));t(x[9] <- 1L)
options(check.bounds = NA); x <- 1:3; t(x[5] <- 1L);t(options(check.bounds = "a")); print(getOption("check.bounds"));t(options(check.bounds=c(TRUE,TRUE)));t(options(check.bounds = NULL)); print(getOption("check.bounds"));t(x[9] <- 1L)
options(check.bounds=FALSE); x[12] <- 1L
l <- list(a = 1); options(check.bounds = TRUE); t(l$b <- 2); l$c$d <- 3; t(l[c("x", "y")] <- 1:2); f <- function(l) { l$z <- 1; l[["q"]] <- 1; l }; t(names(f(l)))
t(attr(l, "k") <- 1); t(levels(l)[2] <- "a")
invisible(compiler::enableJIT(0))
x <- 1:3; t(x[5] <- 1L); f <- function(x) { x[[9]] <- 1L; length(x) }; t(print(f(1:3)))
