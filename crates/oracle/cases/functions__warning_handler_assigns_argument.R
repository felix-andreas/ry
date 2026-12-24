# A calling handler for a warning runs while the function that caused it goes on. An argument
# the function reads later sees what the handler assigned, one it has read already does not.
later <- function(x, y) { as.integer(x); y }
before <- function(x, y) { y; as.integer(x); y }
defaulted <- function(x, y, z = y) { as.integer(x); z }
branch <- function(x, y) if (is.na(as.integer(x))) y else -1
several <- function(x, y, z) { y; as.integer(x); z + y }
word <- "not a number"
value <- 1
run <- function(call) {
  answers <- numeric()
  withCallingHandlers(
    for (i in 1:12) {
      value <<- i
      answers <- c(answers, call())
    },
    warning = function(condition) {
      value <<- value + 100
      invokeRestart("muffleWarning")
    }
  )
  range(answers)
}
run(function() later(word, value))
run(function() before(word, value))
run(function() defaulted(word, value))
run(function() branch(word, value))
run(function() several(word, value, value))
run(function() later("3", value))
run(function() forceAndCall(1, later, word, value))

# An error's handler runs before the function is left, so no later read sees what it assigned.
stops <- function(x, y) { x + 1; y }
caught <- vapply(1:12, function(i) {
  value <<- i
  tryCatch(
    withCallingHandlers(stops("text", value), error = function(condition) value <<- -1),
    error = function(condition) value
  )
}, 0)
unique(caught)
