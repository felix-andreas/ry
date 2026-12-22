# Class generators at top level and from calls.
g <- setClass("A1", slots = c(x="numeric"))
g
eval(quote(withVisible(g)$value))
withVisible(g)$value
eval(quote(g))
(function() g)()
list(g)[[1]]
identity(g)
f <- function() withVisible(g); f()$value
eval(quote(withVisible(setClass("A2", slots = c(x="numeric")))$value))
print(g)
list(g)
x <- withVisible(g); x$value
