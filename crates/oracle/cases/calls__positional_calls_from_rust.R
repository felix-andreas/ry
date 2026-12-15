# Calls that Rust code makes (lapply, vapply, Map, S3 methods, do.call) bind their arguments
# by position straight into the callee's slots when no argument is named and the closure has
# no `...`. Defaults, missing arguments, promise expressions and changed formals must look the
# same as on the general path. Each function runs many times so its body compiles first.

# Defaults: a literal, code over an earlier formal, and code that is never forced.
f <- function(x, y = 2, z = x * 10, w = stop("never forced")) c(x, y, z, missing(y), missing(z))
for (i in 1:3) r <- lapply(1:4, f)
str(r)
str(vapply(1:3, f, numeric(5)))
str(Map(f, 1:3, 4:6))

# The argument is a promise of `X[[i]]` that `substitute` and `sys.call` see.
g <- function(v) list(substitute(v), sys.call(), v)
for (i in 1:3) r <- lapply(c(a = 5L, b = 6L), g)
str(r)

# An empty element reaches the callee as a promise, so its argument is not missing.
str(lapply(as.list(quote(h(a, ))), function(e) missing(e)))

# More arguments than formals, and a formal without a default left out.
k <- function() 1
print(tryCatch(lapply(1:2, k), error = conditionMessage))
two <- function(a, b) if (missing(b)) "no b" else b
print(lapply(1:2, two))
three <- function(a, b) b
print(tryCatch(lapply(1:2, three), error = conditionMessage))

# A closure whose formals change while its compiled body stays.
m <- function(a, b = 1) a + b
for (i in 1:20) r1 <- lapply(1:3, m)
m2 <- m
formals(m2) <- alist(a = , b = a * 100)
for (i in 1:20) r2 <- lapply(1:3, m2)
for (i in 1:20) r3 <- lapply(1:3, m)
formals(m) <- alist(a = , b = 7)
for (i in 1:20) r4 <- lapply(1:3, m)
str(list(r1, r2, r3, r4))

# S3 methods dispatched from Rust, with defaults, `missing()` and `NextMethod()`.
sz <- function(x, extra) UseMethod("sz")
sz.foo <- function(x, extra = "dflt") list(class(x), extra, missing(extra), NextMethod())
sz.default <- function(x, extra) if (missing(extra)) "default, no extra" else extra
o <- structure(1, class = "foo")
for (i in 1:10) r <- list(sz(o), sz(o, "given"))
str(r)

# do.call by position, with a missing argument, too many, and names.
d <- function(p, q = p + 1) c(p, q, missing(q))
for (i in 1:10) r <- list(do.call(d, list(1)), do.call(d, list(1, 5)), do.call(d, list(q = 2, p = 3)))
str(r)
print(tryCatch(do.call(d, list(1, 2, 3)), error = conditionMessage))
dm <- function(p, q = 1) c(missing(p), q)
for (i in 1:10) r <- do.call(dm, list(quote(expr = ), 4))
str(r)

# Frames: `sys.function`, `parent.frame` and `on.exit` in a callee entered by position.
n <- function(v) {
  on.exit(assign("exited", v, envir = globalenv()))
  c(identical(sys.function(), n), identical(parent.frame(), environment(lapply)), v)
}
str(lapply(1:2, n))
print(exited)

# A deep recursion through lapply reaches the same limit check.
deep <- function(level) if (level == 0) 0 else lapply(level - 1, deep)[[1]] + 1
print(deep(50))
