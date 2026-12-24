# Assigning a value of length zero through every kind of subscript, on vectors of every type.
f <- function(e) tryCatch(print(e), error=function(e) cat("E:",conditionMessage(e),"|",deparse(conditionCall(e))[1],"\n"))
for (x in list(as.raw(1:2), 1:2, c(1,2), c("a","b"), c(TRUE,NA), 1i*1:2, list(1,2), quote(f(x)), expression(a,b), NULL, as.raw(1), raw(0),1,integer(0)))
 for (i in list(NA, NULL, 1, TRUE, FALSE, 0, NA_integer_, NA_character_, "a", 5, -1, c(NA,1)))
  for (v in list(NULL, integer(0), list(), raw(0))) { cat(typeof(x),length(x),deparse(i),typeof(v),": "); local({ y <- x; f({y[i] <- v; y}) }) }
