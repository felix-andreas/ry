outcome <- function(value) withCallingHandlers(tryCatch(print(value), error = function(e) cat("error:", conditionMessage(e), "\n")), warning = function(w) { cat("warning:", conditionMessage(w), "\n"); invokeRestart("muffleWarning") })
# Assigning `NULL` to no positions changes nothing, so the dimensions remain.
x <- matrix(list(1, "a", TRUE, NULL), 2)
x[integer()] <- NULL
outcome(dim(x))
x[NULL] <- NULL
outcome(dim(x))
x[FALSE] <- NULL
outcome(dim(x))
x[1] <- NULL
outcome(x)
outcome(as.character(structure(c(1.5, 2), class = "factor", levels = "a")))
outcome(as.character(structure("a", class = "factor", levels = "a")))
outcome(as.character(structure(1:2, class = "factor", levels = c("a", "b"))))
