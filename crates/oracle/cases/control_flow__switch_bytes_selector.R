# A string selector declared as bytes cannot be compared with an alternative's name unless it is
# ASCII, so it is an error whenever the call has a named alternative, in tier 0 and compiled
# code. With no named alternative nothing is compared and the default runs.
s <- "\xe9"
Encoding(s) <- "bytes"
plain <- "a"
Encoding(plain) <- "bytes"
f <- function(x) switch(x, a = 1, 2)
g <- function(x) switch(x, 2)
h <- function(x) switch(x, a = , b = 3, 4)
for (i in 1:3) {
  print(tryCatch(f(s), error = function(e) c(deparse(conditionCall(e)), conditionMessage(e))))
  print(g(s))
  print(tryCatch(h(s), error = function(e) conditionMessage(e)))
  print(f(plain))
  print(h(plain))
}
