# `mapply` applies FUN through one call, FUN(dots[[1L]][[i]], ...), whose index it writes in
# place, so a call FUN keeps shows the last element's index.
f <- function(a, b) sys.call()
print(Map(f, 1:2, 3:4))
print(mapply(function(a) sys.call(), 1:3))
named <- function(x, y, scale) sys.call()
print(mapply(named, x = 1:2, y = c(p = 5, q = 6), MoreArgs = list(scale = 10), SIMPLIFY = FALSE))
print(mapply(function(x, ...) match.call(), 1:2, MoreArgs = list(k = "a"), SIMPLIFY = FALSE))
# The call is the one of the element being applied while FUN runs.
seen <- character()
invisible(mapply(function(a) seen <<- c(seen, deparse(sys.call()[[2L]])), c(4, 5, 6)))
print(seen)
print(mapply(function(a, b) a + b, 1:4, 1:2))
print(mapply(rep, 1:3, 3:1))
print(Map(`+`, 1:2, 3:4))
r <- tryCatch(mapply(function(a) stop("bad ", a), 1:2), error = function(e) conditionCall(e))
print(r)
