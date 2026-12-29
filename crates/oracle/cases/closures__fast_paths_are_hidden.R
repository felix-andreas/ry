# A native fast path shows in nothing a program can read: a base function has GNU R's body, its
# saved copy holds no name of ry's, and a function that was edited or moved runs its own code.
for (package in c("base", "compiler", "graphics", "grDevices", "grid", "methods", "parallel", "splines", "stats", "stats4", "tools", "utils")) {
  space <- asNamespace(package); found <- character()
  for (name in ls(space, all.names = TRUE)) {
    value <- get(name, space)
    if (is.function(value) && !is.primitive(value) && any(grepl("^ry[A-Z]", all.names(body(value))))) found <- c(found, name)
  }
  cat(package, found, "\n")
}
body(`%in%`); body(isTRUE); body(isFALSE); body(ifelse)[[1L]]; body(match.arg)[[2L]]; stopifnot |> body() |> length(); args(setdiff); body(setdiff)
deparse(isTRUE); identical(body(isTRUE), quote(is.logical(x) && length(x) == 1L && !is.na(x) && x))
holds_own_name <- function(value) any(grepl("ry[A-Z]", rawToChar(serialize(value, NULL, ascii = TRUE))))
sapply(list(isTRUE, ifelse, match.arg, stopifnot, structure, Reduce, setdiff, `%in%`, tryCatch, lapply), holds_own_name)
for (i in 1:5) { isTRUE(TRUE); 1 %in% 2 }
file <- tempfile(); saveRDS(list(isTRUE, `%in%`), file); copies <- readRDS(file)
body(copies[[1L]]); copies[[1L]](TRUE); copies[[2L]](1:2, 2L); identical(copies[[1L]], isTRUE)
# An edited copy runs what it says.
edited <- isTRUE; body(edited)[[3L]] <- quote(stop("edited")); try(edited(TRUE)); isTRUE(TRUE)
renamed <- isTRUE; formals(renamed) <- alist(x = , y = 1); renamed(TRUE); renamed(1)
moved <- isTRUE; environment(moved) <- list2env(list(is.logical = function(x) stop("moved")), parent = baseenv()); try(moved(TRUE))
same <- `%in%`; body(same) <- body(`%in%`); same(1, 1:3); body(same) <- quote(nomatch(x)); try(same(1, 1:3))
compiled <- compiler::cmpfun(isTRUE); compiled(TRUE); body(compiled)
unlockBinding("isTRUE", baseenv()); kept <- isTRUE; assign("isTRUE", function(x) "mine", baseenv()); isTRUE(TRUE); base::isTRUE(1)
assign("isTRUE", kept, baseenv()); isTRUE(TRUE)
trace_target <- setdiff; debugged <- isTRUE; isdebugged(debugged)
as.list(isTRUE); all.equal(isTRUE, kept); object.size(1) > 0
capture.output(isTRUE)[1:2]; capture.output(`%in%`)[1:2]
# So does a copy moved below its own namespace, where a caller can put other helpers in its way.
helpers <- new.env(parent = .BaseNamespaceEnv)
helpers$is.logical <- function(x) stop("mine"); helpers$match <- function(...) stop("mine too"); helpers$tryCatchList <- function(...) "list"; helpers$sys.call <- function(...) stop("call")
move <- function(f) { environment(f) <- helpers; f }
try(move(isTRUE)(TRUE)); try(move(`%in%`)(1, 2)); try(move(setdiff)(1:3, 2)); move(tryCatch)(stop("x"), error = function(e) 1)
try(eval(call("function", formals(isTRUE), body(isTRUE)), helpers)(TRUE)); try(move(withRestarts)(invokeRestart("k", 3), k = function(v) v))
withRestarts(invokeRestart("k", 3), k = function(v) v); tryCatch(stop("x"), error = function(e) "caught")
