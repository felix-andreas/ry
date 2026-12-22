# The labels of list elements after an object prints itself.
x <- structure(list(1, b = NULL), class = "tagged")
print(list(p = list(x, 1)))
y <- list(1,2); attr(y, "a") <- 1
print(list(p = list(y, 1)))
print.kk <- function(x, ...) { print(unclass(x)); print(list(1, z = list(2))) }
print(list(p = structure(list(1, q = 2), class = "kk")))
print(structure(list(p = structure(list(1, q = 2), class = "kk"), 3), class = "tagged"))
f <- structure(list(a = factor("a"), b = list(structure(1, class = "u"))), class = "zz")
f
print(list(m = f))
z <- structure(list(1, 2), at = structure(list(3), class = "nn")); z
list(z)
