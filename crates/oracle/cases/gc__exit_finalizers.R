# oracle: runs once
# As the session ends, the finalizers registered with `onexit = TRUE` run newest first, whether
# their objects are reachable or not. A `gc()` inside one runs no other finalizer, an object it
# drops is finalized later in the same pass, and one registered without `onexit` never is.
tracked <- function(name, onexit = TRUE, body = function(e) NULL) {
  e <- new.env()
  e$name <- name
  force(body)
  reg.finalizer(e, function(e) {
    cat("start", e$name, "\n")
    body(e)
    cat("end", e$name, "\n")
  }, onexit = onexit)
  e
}
collect <- function(e) {
  e$held <- NULL
  invisible(gc())
}
gc_exit <- new.env()
gc_exit$a <- tracked("a", body = collect)
gc_exit$b <- tracked("b", body = collect)
gc_exit$c <- tracked("c", body = collect)
gc_exit$a$held <- tracked("held by a")
gc_exit$b$held <- tracked("held by b, not at exit", onexit = FALSE)
gc_exit$c$held <- tracked("held by c", body = function(e) {
  invisible(gc())
  cat("inner\n")
})
gc_exit$d <- tracked("d", body = function(e) stop("a finalizer fails"))
assign("gc_exit", gc_exit, globalenv())
cat("the script ends\n")
