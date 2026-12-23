t <- function(e) print(tryCatch(e, error = function(e) conditionMessage(e)))
x <- c(1, 2); x[c("", "")] <- 9; t(x); x <- c(a=1); x[c("", "a", "b", "b", "", NA, NA)] <- 1:7; t(x)
x <- list(1); x[c("", "")] <- 9; str(x); x[c("", "")] <- NULL; str(x)
