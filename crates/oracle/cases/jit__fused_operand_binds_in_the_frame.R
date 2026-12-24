# A chain of vector operations reads its variables in one pass. Forcing one of them binds
# another in the running function's frame, which is the binding the pass must read.
ones <- rep(1, 100)
y <- rep(2, 100)
bind <- function(name, value) {
  # The frame below this one is the function whose argument is being forced.
  assign(name, value, envir = sys.frame(sys.nframe() - 1))
  ones
}
chain <- function(x) x + y * 2
reduced <- function(x) sum(x * y + 1)
local_name <- function(x) {
  z <- ones
  x + z * 2
}
through <- function(f, change) if (change) f(bind("y", rep(20, 100))) else f(ones)
for (round in 1:4) {
  print(c(chain(ones)[1], reduced(ones), local_name(ones)[1], through(chain, FALSE)[1]))
}
for (round in 1:2) {
  print(chain(bind("y", rep(20, 100)))[1])
  print(reduced(bind("y", rep(20, 100))))
  print(local_name(bind("z", rep(20, 100)))[1])
  print(through(chain, TRUE)[1])
  print(through(chain, FALSE)[1])
}
