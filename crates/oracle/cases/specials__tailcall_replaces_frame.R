# `Tailcall` and `Exec` replace the frame that calls them, so recursion runs in constant
# depth and the new call's caller is the replaced frame's caller.
sum_to <- function(n, acc = 0) {
  force(acc)
  if (n == 0) acc else Tailcall(sum_to, n - 1, acc + n)
}
sum_to(1e5)
depth <- function(n) if (n == 0) sys.nframe() else Tailcall(depth, n - 1)
depth(10)
is_even <- function(n) if (n == 0) TRUE else Exec(call("is_odd", n - 1))
is_odd <- function(n) if (n == 0) FALSE else Exec(call("is_even", n - 1))
is_even(10001)
# `sys.function()` is evaluated before the frame goes, so it names this frame's function.
self_call <- function(n) if (n > 0) Tailcall(sys.function(), n - 1) else sys.function()
identical(self_call(3), self_call)
shown <- function(n) if (n > 0) Tailcall(shown, n - 1) else sys.call()
shown(2)
# The new call's caller is the replaced frame, where its arguments were promised.
parent_n <- function(n) if (n > 0) Tailcall(parent_n, n - 1) else get("n", parent.frame())
parent_n(3)
# Only a call in tail position (through `{` and `if`) replaces the frame.
returned <- function(n) if (n == 0) sys.nframe() else return(Tailcall(returned, n - 1))
returned(3)
# Pending `on.exit` code keeps the frame, so the call is evaluated inside it.
exits <- 0
with_exit <- function(n) {
  on.exit(exits <<- exits + 1)
  if (n > 0) Tailcall(with_exit, n - 1) else c(n, exits, sys.nframe())
}
with_exit(3)
exits
# A function that is not a closure is called with the arguments as written.
Tailcall_sum <- function(x) Tailcall(sum, x, 2)
Tailcall_sum(1)
# `...` is expanded from the replaced frame.
dots <- function(...) if (...length() > 1) Tailcall(dots, ...elt(2)) else list(...)
dots(1, 2)
# `Exec` evaluates in `envir` and still replaces the calling frame.
in_env <- function() {
  e <- new.env()
  e$g <- function() "from e"
  Exec(quote(g()), e)
}
in_env()
# An error in the new call names it.
fails <- function(n) if (n > 0) Tailcall(fails, n - 1) else stop("at the bottom")
tryCatch(fails(2), error = function(e) conditionCall(e))
# A `Tailcall` forced inside another function's frame is evaluated there.
outer_frame <- function() identity(Tailcall(function() sys.nframe()))
outer_frame()
