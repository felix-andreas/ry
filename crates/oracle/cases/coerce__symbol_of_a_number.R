# A number that becomes a symbol keeps 15 significant digits, or as many as `options(digits)` says.
print(as.symbol(1.123456789012345)); print(as.name(1e15)); print(as.symbol(1e5)); print(as.symbol(0.1+0.2)); as.symbol(100000); as.symbol(123456789); as.name(TRUE); as.name(3L); as.name(1/3+2i)
x <- c(1.123456789012345, 1e15, 1e5, 123456, 1234567.8, 1e-20, 0.1+0.2, 1/3, NaN, NA, Inf, 100000, 1e-5, 123456789.123, 2^31, 2^60,1e22, .Machine$double.eps, 5e-324)
for (v in x) print(as.character(as.symbol(v)))
m <- 1:2; dimnames(m) <- NULL; f <- as.formula("y~x"); 
as.pairlist(1/3); as.vector(1/3,"list"); as.vector(quote(f(1/3)), "character"); l <- list(1); names(l) <- 1/3; l; attr(l, "x") <- 1; levels(factor(1/3)); 
z <- c(a=1); names(z) <- pi*1e5; z; assign(as.character(1/3), 1); switch(as.character(1/3), "0.333333333333333"="y", "n")
as.symbol(TRUE); as.symbol(NA); as.symbol(3L);as.symbol(as.raw(10)); try(as.symbol(numeric())); as.symbol(c(1/3,1))
