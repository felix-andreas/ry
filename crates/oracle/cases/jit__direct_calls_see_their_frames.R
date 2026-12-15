# Compiled code calls a closure that has compiled code, its own body included, on a frame of
# its own. Every frame the callee can reach must be the one the interpreter would give it: its
# call, its function, its caller, the frame count, and the arguments it was called with.

walk <- function(node, depth = 0L) {
  switch(node$kind,
    leaf = list(
      call = sys.call(),
      same = identical(sys.function(), walk),
      parent = identical(parent.frame()$node$kind, "pair"),
      frames = sys.nframe() - base,
      args = nargs(),
      matched = match.call()
    ),
    pair = walk(node$left, depth + 1L)
  )
}
nest <- function(n) if (n == 0L) list(kind = "leaf") else list(kind = "pair", left = nest(n - 1L))
base <- sys.nframe()
tree <- nest(4L)
for (k in 1:60) walk(tree)
print(walk(tree))

total <- function(node) {
  switch(node$kind,
    num = node$value,
    neg = -total(node$inner),
    add = total(node$left) + total(node$right)
  )
}
expr <- list(kind = "add",
  left = list(kind = "neg", inner = list(kind = "num", value = 3)),
  right = list(kind = "add", left = list(kind = "num", value = 4), right = list(kind = "num", value = 5)))
for (k in 1:60) total(expr)
print(total(expr))

exits <- character()
unwind <- function(n) {
  on.exit(exits <<- c(exits, paste0("exit ", n)))
  if (n == 0L) "bottom" else unwind(n - 1L)
}
for (k in 1:60) unwind(2L)
exits <- character()
print(unwind(3L))
print(exits)

fails <- function(n) {
  on.exit(exits <<- c(exits, paste0("left ", n)))
  if (n == 0L) stop("at the bottom") else fails(n - 1L)
}
for (k in 1:60) try(fails(1L), silent = TRUE)
exits <- character()
print(tryCatch(fails(3L), error = function(e) conditionMessage(e)))
print(exits)

warns <- function(n) {
  if (n == 0L) {
    warning("deep")
    "muffled"
  } else {
    warns(n - 1L)
  }
}
seen <- 0L
for (k in 1:60) withCallingHandlers(warns(2L), warning = function(w) invokeRestart("muffleWarning"))
print(withCallingHandlers(warns(4L), warning = function(w) {
  seen <<- seen + 1L
  invokeRestart("muffleWarning")
}))
print(seen)

restarts <- function(n) {
  if (n == 0L) invokeRestart("found", "restarted") else restarts(n - 1L)
}
for (k in 1:60) withRestarts(restarts(2L), found = function(x) x)
print(withRestarts(restarts(5L), found = function(x) paste(x, sys.nframe() > 0L)))

counts <- function(n) {
  if (n == 0L) {
    assign("marker", "set by the callee", envir = parent.frame(2L))
    return(0L)
  }
  marker <- "unset"
  r <- counts(n - 1L)
  if (n == 2L) return(marker)
  r
}
for (k in 1:60) counts(1L)
print(counts(2L))
print(counts(3L))

rebinds <- function(n) {
  if (n == 2L) rebinds <<- function(n) "replaced"
  if (n == 0L) "original" else rebinds(n - 1L)
}
original <- rebinds
for (k in 1:60) {
  rebinds <- original
  rebinds(1L)
}
rebinds <- original
print(rebinds(4L))
print(rebinds(4L))
