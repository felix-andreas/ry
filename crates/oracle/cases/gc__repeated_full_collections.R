# oracle: requires rlang
# A full collection right after another one, with little changed in between: what died since is
# finalized and cleared by this very call, however old it is and however it was reached.
log <- character()
tracked <- function(name, on_end = function(e) NULL) {
  e <- new.env()
  e$name <- name
  reg.finalizer(e, function(e) {
    log <<- c(log, e$name)
    on_end(e)
  })
  e
}
finalized <- function() {
  invisible(gc())
  names <- log
  log <<- character()
  if (length(names)) cat(names, sep = ", ") else cat("none")
  cat("\n")
}
age <- function() for (i in 1:4) invisible(gc())

cat("-- a binding, an element, an attribute, an enclosure, a captured variable\n")
holder <- new.env()
holder$variable <- tracked("variable")
holder$list <- list(1, list(tracked("nested element")))
holder$attributed <- structure(1:3, extra = list(tracked("attribute")))
holder$child <- new.env(parent = tracked("enclosure"))
holder$counter <- local({ state <- tracked("captured"); function() state })
age()
finalized()
holder$variable <- NULL
finalized()
holder$list[[2]][[1]] <- 0
finalized()
attr(holder$attributed, "extra") <- NULL
finalized()
parent.env(holder$child) <- globalenv()
finalized()
environment(holder$counter)$state <- NULL
finalized()
finalized()

cat("-- a cycle of old objects\n")
first <- tracked("first")
second <- tracked("second")
first$other <- second
second$other <- first
age()
rm(first)
finalized()
rm(second)
finalized()

cat("-- an old object moved to another owner lives on\n")
moved <- list(tracked("moved"))
age()
holder$kept <- moved[[1]]
rm(moved)
finalized()
rm("kept", envir = holder)
finalized()

cat("-- a removed variable takes everything below it\n")
tree <- lapply(1:3, function(i) list(tracked(paste("leaf", i))))
age()
rm(tree)
finalized()

cat("-- a finalizer that drops the last reference to another finalized object\n")
registry <- new.env()
registry$inner <- tracked("inner")
registry$outer <- tracked("outer", function(e) {
  registry$inner <- NULL
  invisible(gc())
  log <<- c(log, "after the nested gc")
})
age()
registry$outer <- NULL
finalized()
finalized()

cat("-- finalizers registered on objects that are old\n")
old <- new.env()
age()
reg.finalizer(old, function(e) log <<- c(log, "registered late"))
finalized()
rm(old)
finalized()

cat("-- weak references\n")
key <- new.env()
value <- tracked("weak value")
weak <- rlang::new_weakref(key, value)
rm(value)
age()
finalized()
print(is.null(rlang::wref_key(weak)))
rm(key)
finalized()
print(is.null(rlang::wref_key(weak)))
print(is.null(rlang::wref_value(weak)))
finalized()

cat("-- the matrix counts what died\n")
big <- lapply(1:2000, function(i) numeric(1000))
age()
with <- gc()
again <- gc()
rm(big)
without <- gc()
print(dimnames(without))
print(abs(again["Vcells", 1] - with["Vcells", 1]) < 1e4)
print(round((again["Vcells", 1] - without["Vcells", 1]) / 1e5))
