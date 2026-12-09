# `dim<-` on a shared vector of 64 elements or more returns a wrapper over the
# same data, as `names<-` does, so element writes, BLAS, apply and repeated
# calls must copy the data before writing and leave the original intact.
set.seed(2); x <- runif(200); m <- x; dim(m) <- c(20, 10)
s <- m %*% t(m); print(sum(s)); print(dim(crossprod(m)))
m[1, 1] <- 0; print(x[1] != 0); print(m[1:3, 1:2])
for (i in 1:20) m[i, 2] <- i
print(m[, 2]); print(x[21:23])
print(colSums(m)[1:3]); print(apply(m, 2, max)[1:3]); print(t(m)[1:2, 1:3])
y <- 1:100; z <- y; dim(z) <- c(10, 10); z[5] <- 0L; print(z[1:6]); print(y[5])
l <- as.list(1:80); k <- l; dim(k) <- c(8, 10); k[[2, 2]] <- "a"; print(k[[2, 2]]); print(l[[10]])
f <- function(v) { w <- v; dim(w) <- c(10, length(v) / 10); w[1, ] <- -1; w }
print(sum(f(as.numeric(1:100)))); for (i in 1:50) r <- f(runif(100)); print(dim(r))
q <- matrix(1:100, 10); q2 <- q; dim(q2) <- c(20, 5); q2[1] <- 99L; print(q[1]); print(q2[1:3])
