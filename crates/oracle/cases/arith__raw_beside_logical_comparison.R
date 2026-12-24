# A raw vector compares with a logical one as logical values.
for (r in list(as.raw(c(0, 1, 2)), raw(), as.raw(7))) for (l in list(c(TRUE, FALSE, NA), logical(), TRUE)) {
  print(r == l)
  print(l != r)
  print(r < l)
  print(l <= r)
  print(r >= l)
}
f <- function(a, b) { n <- 0L; for (i in 1:200) if (a == b) n <- n + 1L; n }
f(as.raw(2), TRUE)
f(as.raw(0), TRUE)
f(FALSE, as.raw(0))
