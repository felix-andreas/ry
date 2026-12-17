# One call site reuses its argument references from call to call, and nothing one call leaves
# on a reference reaches the next.
show <- function(expr) withCallingHandlers(
    tryCatch(expr, error = function(e) paste("error:", conditionMessage(e))),
    warning = function(w) {
        cat("warning:", conditionMessage(w), "\n")
        invokeRestart("muffleWarning")
    }
)

# A handler that jumps out of the restart warning leaves the argument under evaluation.
m <- function(p) {
    show(p)
    tryCatch(p, warning = function(w) "jumped out of the warning")
}
run <- function(v) m(v)
withCallingHandlers({
    for (i in 1:3) {
        print(run(stop("bad")))
        print(run(i))
    }
}, message = function(m) NULL)

# The same with the argument passed on twice and read again after the jump.
m2 <- function(p) {
    first <- show(p)
    second <- tryCatch(p, warning = function(w) "jumped")
    third <- tryCatch(p, error = function(e) conditionMessage(e))
    list(first, second, third)
}
run2 <- function(v) m2(v)
for (i in 1:2) {
    print(run2(stop("bad")))
    print(run2(i * 10))
}

# A caller slot that holds a promise already forced.
pass <- function(x) x + 1
forced_first <- function(a) {
    force(a)
    pass(a)
}
for (i in 1:3) print(forced_first(i))

# A caller frame with an environment, so the argument is read through its binding.
with_env <- function(a) {
    e <- environment()
    assign("a", a * 2, envir = e)
    pass(a)
}
for (i in 1:3) print(with_env(i))

# A caller slot that is missing, passed on as an argument.
maybe <- function(y) if (missing(y)) "missing" else y
relay <- function(x) maybe(x)
for (i in 1:2) {
    print(relay())
    print(relay(i))
}

# A recursive default argument reports its error to the handler around it on every call.
recursive <- function(x = x) tryCatch(x, error = function(e) conditionMessage(e))
for (i in 1:3) print(recursive())
