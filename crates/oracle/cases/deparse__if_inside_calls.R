# `if` inside a call breaks over lines within braces only, whatever function is called.
options(keep.source=FALSE)
f <- function(x) {
  stop(if (a) b else c)
  c(if (a) b else c)
  x[if (a) b else c]
  x[[if (a) b else c, 2]]
  x$y(if (a) b else c)
  (function(z) z)(if (a) b else c)
  names(x)[if (a) b else c] <- if (a) b else c
  names(x) <- if (a) b
  `names<-`(x, if (a) b else c)
  `[<-`(x, if (a) b else c)
  `my f`(if (a) b else c)
  pkg::f(if (a) b else c)
  .Internal(f(if (a) b else c))
  .Call(f, if (a) b else c)
  return(if (a) b else c)
  switch(x, a = if (a) b else c)
  repeat if (a) b else c
  while (if (a) b else c) if (a) b
  for (i in if (a) b else c) if (a) b else c
  y ~ if (a) b else c
  !if (a) b else c
  a %in% if (a) b else c
  (if (a) b else c) + 1
  function(x = if (a) b else c) if (a) b else c
  if (if (a) b else c) d
  if (a) { b } else if (c) d else e
  stop(if (a) { b } else c)
  stop(if (a) c(if (d) e else f) else c)
  lapply(x, function(i) if (a) b else c)
  c(x, function(i) { if (a) b else c })
  quote(f(if (a) b else c))
  UseMethod("f", if (a) b else c)
  round(if (a) b else c); log(if (a) b); rep(if (a) b); call(if (a) b); browser(if (a) b)
  is.na(if (a) b); standardGeneric(if (a) b); seq_len(if (a) b); environment(if (a) b); environment(x) <- if (a) b
  substitute(if (a) b); on.exit(if (a) b); missing(if (a) b); expression(if (a) b); .C(x, if (a) b); .External(x, if (a) b)
  Recall(if (a) b); invisible(if (a) b); interactive(if (a) b); attr(if (a) b, "x"); "if"(a, b, c, d); "+"(if (a) b, 1, 2)
  list(if (a) b)$x; stop(if (a) b)$x; (stop(if (a) b))
}
print(f); cat(deparse(f, 80), sep="\n"); cat(deparse(body(f)[[2]]), sep="\n")
for (i in 1:3) print(body(f)[[i+1]])
f <- function(x, y, ...) NULL; deparse(f); deparse(quote(x[,1])); deparse(quote(x[1,])); deparse(quote(f(,)));deparse(quote(expr=)); deparse(alist(a=,b=1)); deparse(formals(f)); print(formals(f)); deparse(quote(f(a=)))
