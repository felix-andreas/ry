# `$` on an environment reads an active binding, which runs R code before `x` is first read,
# so `x` must see the count that code left.
f <- function(e, x) e$v + x
e <- new.env()
count <- 0
makeActiveBinding("v", function() { count <<- count + 1; 0 }, e)
for (i in 1:30) r <- f(e, count)
print(r)

# `[[` on an environment and `get`-free reads behave the same way.
g <- function(e, x) e[["v"]] + x
count <- 0
for (i in 1:30) r <- g(e, count)
print(r)

# An argument read before the subject's binding runs sees the earlier value.
h <- function(e, x) x + e$v
count <- 0
for (i in 1:30) r <- h(e, count)
print(r)
