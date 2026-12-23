# match.call() evaluated in another frame, and lists that hold objects.
x <- structure(list(1, "a", b = NULL), class = "tagged")
print(list(p = list(x, 1)))
print(list(first = list(value = list(value = list(x, 1)))))
y <- structure(list(1, b = 2, b = as.raw(2)), class = "tagged")
list(first = list(value = list(value = list(y, 1))))
z <- rep_len(c(" 2 ", NA), 3); class(z) <- "tagged"; z[c("b","b")] <- list(as.raw(255), NULL)
str(unclass(z))
print(list(first = list(value = list(value = list(z, 1)))))
z
z <- rep_len(c(" 2 ", NA), 3); class(z) <- "tagged"; z[c("b","c")] <- list(as.raw(255), 1)
print(list(first = list(value = list(value = list(z, 1)))))
f_2 <- function(a, b, ...) { x <- a
 print(tryCatch(eval(quote(match.call()), envir = environment()), error = conditionMessage))
 print(tryCatch(eval(quote(match.call())), error = conditionMessage))
 print(tryCatch(eval(quote(match.call()), parent.frame()), error = conditionMessage))
 print(tryCatch(evalq(match.call(), environment()), error = conditionMessage))
 print(tryCatch(match.call(), error = conditionMessage))
 1}
(function(...) f_2(...))(c(1, 2))
f_2(1)
(function(...) f_2(...))(1, 2, 3)
g <- function(...) f_2(...)
g(1,2)
tr <- function(th) { v <- withCallingHandlers(tryCatch(withVisible(th()), error = function(e) conditionMessage(e))); v }
tr(function() (function(...) f_2(...))(c(1, 2)))
