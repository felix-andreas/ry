# A selector of `switch` that assigns a local nothing else in the function binds, with the
# alternatives passed on in dots.
kind <- function(value, ...) {
  switch({
    type <- typeof(value)
    if (type %in% c("symbol", "language", "NULL")) type else "literal"
  }, ...)
}
describe <- function(value) {
  kind(value, language = if (length(value) > 2) "long call" else "call", symbol = "name", "other")
}
for (round in 1:3) {
  print(vapply(list(quote(a + b), quote(f()), quote(a), 1, NULL), describe, ""))
}

# The assignment is the frame's: later code and the alternatives' own frame see it.
after <- function(value, ...) {
  answer <- switch({ type <- typeof(value); type }, ...)
  c(answer, type, get("type"))
}
print(after(1L, integer = "whole", double = "real"))
print(after(1, integer = "whole", double = "real"))
print(tryCatch(after("a", integer = 1, stop("no ", "match")), error = conditionMessage))
