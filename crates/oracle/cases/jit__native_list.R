# `list()` with its arguments written out, which compiled code allocates itself: unboxed numbers
# are boxed into the list, the call's tags name it (an untagged argument gets ""), and a value
# held by a variable is shared with the list, so changing either copies.
plain <- function(a, b) list(a + 1L, b * 2)
named <- function(a, b) list(sum = a + b, flag = a > b, a)
nested <- function(depth) {
  if (depth == 0L) return(list(kind = "leaf", value = depth + 0.5))
  inner <- nested(depth - 1L)
  list(kind = "node", inner = inner, depth = depth)
}
shared <- function(x) {
  kept <- list(x = x)
  x[1] <- 99
  kept$x[2] <- -1
  list(kept, x)
}
empty <- function() list()
mixed <- function(n) {
  total <- 0
  for (i in seq_len(n)) total <- total + if (i %% 2L == 0L) i else i / 2
  list(total = total, missing = NA, text = NULL)
}
for (round in 1:3) {
  str(plain(1L, 2.5))
  str(named(3, 1))
  str(named(NA_real_, 1))
  str(nested(2L))
  str(shared(c(1, 2, 3)))
  str(empty())
  str(mixed(5L))
  result <- named(1, 2)
  names(result)[3] <- "third"
  str(result)
  str(named(1, 2))
}
