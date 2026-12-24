# A call that compiled code expects to reach base's function looks the name up once, whatever it
# finds instead: an active binding, a definition that fails, a missing argument or a local value.
scope <- new.env()
count <- local(function(x) nchar(x), scope)
for (i in 1:20) count("a")

makeActiveBinding("nchar", function() { cat("read\n"); function(x) { cat("run\n"); 1L } }, scope)
count("a")
count("a")
rm("nchar", envir = scope)

delayedAssign("nchar", { cat("defined\n"); function(x) 2L }, assign.env = scope)
count("a")
rm("nchar", envir = scope)

delayedAssign("nchar", { cat("defined\n"); stop("no definition") }, assign.env = scope)
tryCatch(count("a"), error = function(e) cat(conditionMessage(e), "\n"))
rm("nchar", envir = scope)

assign("nchar", 3, envir = scope)
count("abcd")
delayedAssign("nchar", { cat("defined\n"); 3 }, assign.env = scope)
count("abcde")
count("abcde")

in_frame <- function(late) {
  if (late) delayedAssign("nchar", { cat("defined\n"); stop("no definition") })
  nchar("a")
}
for (i in 1:20) in_frame(FALSE)
tryCatch(in_frame(TRUE), error = function(e) cat(conditionMessage(e), "\n"))

enclosing <- function(nchar) {
  inner <- function(x) nchar(x)
  inner("abc")
}
for (i in 1:20) enclosing(base::nchar)
enclosing(4)
enclosing({ cat("forced\n"); function(x) 5L })
tryCatch(enclosing(stop("no argument")), error = function(e) cat(conditionMessage(e), "\n"))
tryCatch(enclosing(), error = function(e) cat(conditionMessage(e), "\n"))
