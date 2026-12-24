# Calls whose answer about a function is kept while nothing it looks up is rebound. The name then
# gains a definition in a scope between the caller and the one it was found in.
argument <- function(text) { cat("argument", text, "\n"); 2 }
noisy <- function(label) function(...) { cat(label, "runs\n"); 1L }

make <- function() function(a, b) { length(a); b }
in_frame <- make()
package <- new.env()
in_package <- local(function(a, b) { length(a); b }, package)
for (i in 1:20) { in_frame(1, 2); in_package(1, 2) }
call_both <- function(text) {
  in_frame(1, argument(text))
  in_package(1, argument(text))
}
call_both("base")
invisible(call_both("base"))

assign("length", noisy("enclosing frame"), envir = environment(in_frame))
call_both("frame")
assign("length", noisy("package"), envir = package)
call_both("package")
rm("length", envir = environment(in_frame))
rm("length", envir = package)
call_both("removed")
attach(list(length = noisy("attached")), name = "between")
call_both("attached")
detach("between")
call_both("detached")
length <- noisy("global")
call_both("global")
rm(length)
call_both("base again")

# The same for an inner call's name, two calls away.
helper <- function(x) nchar(x)
outer <- function(a, b) { helper(a); b }
for (i in 1:20) outer("a", 2)
run <- function(text) outer("a", argument(text))
run("base")
environment(helper) <- package
for (i in 1:20) outer("a", 2)
run("package")
delayedAssign("nchar", noisy("promised"), assign.env = package)
run("promised")
rm("nchar", envir = package)
makeActiveBinding("nchar", function() { cat("read\n"); noisy("active") }, package)
run("active")
rm("nchar", envir = package)
run("removed")
invisible(list2env(list(nchar = noisy("list2env")), package))
run("list2env")

# Methods: a dispatch kept for a class, and a nearer method, generic or default defined later.
describe <- function(x, ...) UseMethod("describe")
describe.default <- function(x, ...) "default"
scope <- new.env()
site <- local(function(x) describe(x), scope)
thing <- structure(1, class = c("special", "plain"))
for (i in 1:20) site(thing)
site(thing)
assign("describe.plain", function(x, ...) c("plain", NextMethod()), envir = scope)
site(thing)
assign("describe.special", function(x, ...) c("special", NextMethod()), envir = scope)
for (i in 1:20) site(thing)
site(thing)
rm("describe.special", envir = scope)
site(thing)
rm("describe.plain", envir = scope)
site(thing)
registerS3method("describe", "special", function(x, ...) "registered", envir = globalenv())
site(thing)

# A loop compiled while the name meant base's function, and one that defines it on the way.
total <- function(n) {
  sum <- 0
  for (i in seq_len(n)) sum <- sum + abs(-i)
  sum
}
environment(total) <- package
total(5000)
assign("abs", function(x) 0, envir = package)
total(5000)
rm("abs", envir = package)
halfway <- function(n) {
  sum <- 0
  for (i in seq_len(n)) {
    if (i == 4000) assign("abs", function(x) 1000, envir = package)
    sum <- sum + abs(-i)
  }
  sum
}
environment(halfway) <- package
halfway(4001)
