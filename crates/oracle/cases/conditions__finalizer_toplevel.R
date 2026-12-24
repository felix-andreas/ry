# A finalizer runs in a top-level context: it sees none of the handlers around the collection
# that ran it, and the traceback of its error starts at the finalizer. A script records
# `.Traceback` only where it goes on after an error.
mk <- function() { e <- new.env(); reg.finalizer(e, function(x) stop("fin fail")); rm(e) }
mk(); r <- tryCatch({ gc(); "no catch" }, error = function(e) "caught"); print(r)
mk(); withCallingHandlers(invisible(gc()), error = function(e) cat("calling handler saw it\n"))
f <- function() {
  e <- new.env()
  reg.finalizer(e, function(x) { print(sys.nframe()); print(sys.calls()[[1]][1]); g() })
  rm(e)
  invisible(gc())
}
g <- function() stop("deep")
f()
print(.traceback())
h <- function() { e <- new.env(); reg.finalizer(e, function(x) warning("fin warn")); rm(e); invisible(gc()) }
h()
id <- addTaskCallback(function(...) callback_fails()); callback_fails <- function() stop("cb fail")
x <- 1
removeTaskCallback(id)
k <- function() g()
options(error = function() cat("error option ran\n"))
k()
print(.traceback())
options(error = NULL)
withRestarts(k(), abort = function() cat("aborted\n"))
print(length(.traceback()))
options(catch.script.errors = TRUE)
k()
print(.traceback())
stop("still going")
cat("end\n")
