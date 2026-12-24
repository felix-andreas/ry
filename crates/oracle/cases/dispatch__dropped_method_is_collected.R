# A method that ran many times is garbage once nothing binds it: what it captured is finalized at
# the next collection, whether it was removed, replaced or left with its namespace.
f <- function(x) UseMethod("f")
thing <- structure(1, class = "foo")
go <- function() for (i in 1:30) f(thing)
method <- function(label) {
  captured <- new.env()
  reg.finalizer(captured, function(e) cat("finalized", label, "\n"))
  function(x) invisible(captured)
}
collect <- function() {
  gc()
  invisible()
}

f.foo <- method("removed")
go()
rm(f.foo)
f.default <- function(x) NULL
collect()

f.foo <- method("assigned over")
go()
f.foo <- function(x) NULL
collect()
go()
rm(f.foo)

registerS3method("f", "foo", method("registered over"), envir = globalenv())
go()
registerS3method("f", "foo", function(x) NULL, envir = globalenv())
collect()
go()

scope <- new.env()
inner <- local(function() for (i in 1:30) f(thing), scope)
assign("f.foo", method("scope removed"), envir = scope)
inner()
rm("f.foo", envir = scope)
collect()

# A generic, its method and their environment, reachable from nowhere else.
isolated <- function() {
  space <- new.env()
  reg.finalizer(space, function(e) cat("finalized scope\n"))
  local({
    g <- function(x) UseMethod("g")
    g.foo <- function(x) NULL
    for (i in 1:30) g(thing)
  }, space)
  NULL
}
invisible(isolated())
collect()

# A namespace that is unloaded.
source_dir <- file.path(tempfile(), "dropme")
dir.create(file.path(source_dir, "R"), recursive = TRUE)
writeLines(c("Package: dropme", "Version: 1.0", "Title: T", "Description: D.", "License: none"),
  file.path(source_dir, "DESCRIPTION"))
writeLines("export(run)", file.path(source_dir, "NAMESPACE"))
writeLines(c(
  "g <- function(x) UseMethod('g')",
  "g.foo <- function(x) NULL",
  "run <- function(x) for (i in 1:30) g(x)"
), file.path(source_dir, "R", "code.R"))
library_dir <- tempfile()
dir.create(library_dir)
install.packages(source_dir, lib = library_dir, repos = NULL, type = "source", quiet = TRUE)
invisible(loadNamespace("dropme", lib.loc = library_dir))
dropme::run(thing)
reg.finalizer(asNamespace("dropme"), function(e) cat("finalized namespace\n"))
invisible(unloadNamespace("dropme"))
collect()
collect()
