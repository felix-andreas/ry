# A formal subscript whose promise locks, removes, replaces, or turns the target binding into an
# active binding must observe GNU R's order: target read first, subscript forced second, updated
# value bound last. Each function runs three times so both the AST evaluator and compiled
# bytecode (slot frame and heap frame) are covered.
report <- function(expr) {
  tryCatch(expr, error = function(condition) conditionMessage(condition))
}

# 1. lockBinding in a vector subscript (slot frame and heap frame, `[<-` and `[[<-`).
f_lock_slot <- function(i = { lockBinding("x", environment()); 2 }) {
  x <- c(1, 2, 3)
  x[i] <- 0
  x
}
f_lock_heap <- function(i = { lockBinding("x", environment()); 2 }) {
  e <- environment()
  x <- c(1, 2, 3)
  x[i] <- 0
  x
}
f_lock_double <- function(i = { lockBinding("x", environment()); 2L }) {
  x <- c(1, 2, 3)
  x[[i]] <- 0
  x
}
for (k in 1:3) {
  cat("lock slot:", report(f_lock_slot()), "\n")
  cat("lock heap:", report(f_lock_heap()), "\n")
  cat("lock [[:", report(f_lock_double()), "\n")
}

# 2. lockBinding in matrix row and column subscripts (slot frame and heap frame).
f_mat_row_slot <- function(i = { lockBinding("m", environment()); 1 }, j = 2) {
  m <- matrix(1:4, 2, 2)
  m[i, j] <- 0L
  m
}
f_mat_col_slot <- function(i = 1, j = { lockBinding("m", environment()); 2 }) {
  m <- matrix(1:4, 2, 2)
  m[i, j] <- 0L
  m
}
f_mat_row_heap <- function(i = { lockBinding("m", environment()); 1 }, j = 2) {
  e <- environment()
  m <- matrix(1:4, 2, 2)
  m[i, j] <- 0L
  m
}
f_mat_col_heap <- function(i = 1, j = { lockBinding("m", environment()); 2 }) {
  e <- environment()
  m <- matrix(1:4, 2, 2)
  m[i, j] <- 0L
  m
}
for (k in 1:3) {
  cat("mat lock row slot:", report(f_mat_row_slot()), "\n")
  cat("mat lock col slot:", report(f_mat_col_slot()), "\n")
  cat("mat lock row heap:", report(f_mat_row_heap()), "\n")
  cat("mat lock col heap:", report(f_mat_col_heap()), "\n")
}

# 3. makeActiveBinding in a vector or matrix subscript.
active_log <- NULL
f_active_vec <- function(i = {
  e <- environment()
  rm("x", envir = e)
  val <- c(10, 20, 30)
  makeActiveBinding("x", function(v) {
    if (!missing(v)) {
      active_log <<- v
      val <<- v
    }
    val
  }, e)
  2
}) {
  e <- environment()
  x <- c(1, 2, 3)
  x[i] <- 99
  x
}
f_active_mat <- function(i = 1, j = {
  e <- environment()
  rm("m", envir = e)
  val <- matrix(10:13, 2, 2)
  makeActiveBinding("m", function(v) {
    if (!missing(v)) {
      active_log <<- v
      val <<- v
    }
    val
  }, e)
  2
}) {
  e <- environment()
  m <- matrix(1:4, 2, 2)
  m[i, j] <- 99L
  m
}
for (k in 1:3) {
  active_log <- NULL
  res <- f_active_vec()
  cat("active vec:", paste(res, collapse = ","), "log:", paste(active_log, collapse = ","), "\n")
  active_log <- NULL
  res <- f_active_mat()
  cat("active mat:", paste(res, collapse = ","), "log:", paste(active_log, collapse = ","), "\n")
}

# 4. rm(x) and rebinding x in a subscript: target value is read before the subscript runs.
f_rm_vec <- function(i = { rm("x", envir = environment()); 2 }) {
  x <- c(1, 2, 3)
  x[i] <- 0
  x
}
f_rm_mat <- function(i = 1, j = { rm("m", envir = environment()); 2 }) {
  m <- matrix(1:4, 2, 2)
  m[i, j] <- 99L
  m
}
f_mutate_target <- function(x, i = { x[1] <- 100; 2 }) {
  x[i] <- 0
  x
}
for (k in 1:3) {
  cat("rm vec:", paste(f_rm_vec(), collapse = ","), "\n")
  cat("rm mat:", paste(f_rm_mat(), collapse = ","), "\n")
  cat("mutate target:", paste(f_mutate_target(c(1, 2, 3)), collapse = ","), "\n")
}

# 5. Error order: target is evaluated before the subscript.
f_both_err <- function(x, i) {
  x[i] <- 0
  x
}
f_missing_target <- function(i) {
  no_such_target[i] <- 0
}
for (k in 1:3) {
  cat("both err:", report(f_both_err(stop("x boom"), stop("i boom"))), "\n")
  cat("missing target:", report(f_missing_target(stop("i boom"))), "\n")
}
