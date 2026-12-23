# Arguments the native routines behind stats functions cannot work with are errors that a caller
# can catch, not the end of the session.
message_of <- function(expr) tryCatch({ expr; "no error" }, error = conditionMessage)
x <- c(2.1, 3.4, 1.9, 5.6)
for (algorithm in c("Lloyd", "MacQueen")) {
  for (centers in list(0, 1e-300, numeric(), matrix(numeric(), 0, 1))) {
    print(message_of(suppressWarnings(kmeans(x, centers, algorithm = algorithm))))
  }
}
print(message_of(rwilcox(2, 3, Inf)))
print(message_of(rwilcox(2, 1e10, 4)))
print(message_of(rwilcox(2, 3, .Machine$integer.max)))
set.seed(1)
print(rwilcox(3, 4, 5))
print(rsignrank(2, c(Inf, 1e10)))
print(rsignrank(3, 10))
