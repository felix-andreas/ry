# Compiled argument code that a callee forces, under a calling handler so that every argument
# stays lazy, and in functions so that the caller runs on its slots.
kid <- function(a) a
twice <- function(a) a + a
pair <- function(a, b) c(a, b)
show_call <- function(a) a
retry <- function(a) {
  first <- tryCatch(a, error = function(e) conditionMessage(e))
  list(first, tryCatch(a, error = function(e) conditionMessage(e)))
}
self_force <- function(a) { here <<- environment(); a }
outer <- function(p) kid(p + 1L)
cleanup <- function(a) { on.exit(cat("exit ran\n")); a }
run <- function() {
  i <- 1L
  print(kid(i + 1L))
  print(twice(i * 3L))
  print(outer(i * 10L))
  print(kid(kid(kid(i + 2L))))
  x <- 1
  print(kid(x <- x + 1))
  print(x)
  v <- c(1, 2)
  print(pair(v, { v[1] <- 100; 0 }))
  print(v)
  print(show_call(sys.call()))
  print(identical(kid(environment()), environment()))
  print(tryCatch(kid(stop("boom")), error = function(e) conditionMessage(e)))
  print(tryCatch(kid(stop("boom")), error = function(e) deparse(conditionCall(e))))
  print(withCallingHandlers(retry(stop("again")), warning = function(w) {
    cat("warning:", conditionMessage(w), "\n")
    invokeRestart("muffleWarning")
  }))
  print(tryCatch(self_force(get("a", envir = here)), error = function(e) conditionMessage(e)))
  print(tryCatch(cleanup(stop("inside")), error = function(e) conditionMessage(e)))
  print(withVisible(kid(invisible(5))))
  visible <- function(a) .Internal(withVisible(a))$visible
  print(c(visible(i + 1L), visible(y <- 2.5), visible(if (i > 0L) y <- 3 else i)))
  seen <- integer()
  for (k in 1:4) {
    kid(if (k == 3L) break else seen <- c(seen, k))
  }
  print(seen)
  total <- 0L
  for (k in 1:4) {
    kid(if (k %% 2L == 0L) next else total <- total + k)
  }
  print(total)
  print(kid(vapply(1:3, function(j) j + i, 1L)))
  invisible()
}
withCallingHandlers(run(), message = function(m) NULL)
