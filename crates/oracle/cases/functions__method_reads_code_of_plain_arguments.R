# A method dispatched on an object can look into the frame of the function that used it. It
# sees the code of each argument, however the function was called and however often.
Ops.peek <- function(e1, e2) eval(quote(deparse(substitute(x))), parent.frame())
item <- structure(1, class = "peek")
held <- list(item)
other <- item
element <- function(x) x[[1]] + 1
free <- function(x) other + x
direct <- function(x) x + 1
second <- function(x, y) y + 1
named <- function(y, x, z = 3) y + z
rest <- function(x, ...) other + x
all <- function(...) other + 1
nested <- function(value) element(value)
repeated <- function(call) unique(vapply(1:12, function(i) call(i), ""))

repeated(function(i) element(held))
repeated(function(i) element((held)))
repeated(function(i) nested(held))
repeated(function(i) free(i))
repeated(function(i) free(7))
repeated(function(i) free("text"))
repeated(function(i) direct(item))
repeated(function(i) second(i, item))
repeated(function(i) named(x = i, item))
repeated(function(i) named(z = i, x = held, y = item))
repeated(function(i) rest(i, held))
repeated(function(i) forceAndCall(1, element, held))
repeated(function(i) forceAndCall(1, free, i))
unique(unlist(lapply(rep(list(held), 12), element)))
unique(unlist(lapply(1:12, free)))
unique(sapply(1:12, free))
mapply(element, rep(list(held), 12))
mapply(free, 1:4)
mapply(function(y, x) other + y, 1:4, 5:8)
mapply(function(y, x) other + y, x = 1:4, 5:8)
unlist(Map(free, 1:12))

# What the frame binds is the argument until the function assigns the formal.
before <- function(x) { result <- other + x; x <- 2; result }
after <- function(x) { x <- x + 1; other + x }
repeated(function(i) before(i))
repeated(function(i) after(i))

# The whole frame, and `...`.
Ops.peek <- function(e1, e2) {
    frame <- parent.frame()
    paste(c(deparse(eval(quote(substitute(list(...))), frame)), ls(frame)), collapse = " ")
}
repeated(function(i) all(i, item, held))
repeated(function(i) rest(i, i, held))
mapply(all, 1:3, 4:6)
Ops.peek <- function(e1, e2) {
    frame <- parent.frame()
    values <- mget(ls(frame), frame)
    code <- eval(quote(deparse(substitute(x))), frame)
    paste(c(names(values), lengths(values), code, eval(quote(missing(x)), frame)), collapse = " ")
}
repeated(function(i) named(x = held, item))
repeated(function(i) free(held))

# A function that keeps the frame reads the code after the call.
frames <- list()
Ops.peek <- function(e1, e2) { frames[[length(frames) + 1L]] <<- parent.frame(); 1 }
for (i in 1:12) free(i)
unique(vapply(frames, function(frame) deparse(eval(quote(substitute(x)), frame)), ""))
vapply(frames, function(frame) frame$x, 1L)
forwarded <- character()
for (i in 1:12) forwarded[i] <- nested(held)
unique(forwarded)
