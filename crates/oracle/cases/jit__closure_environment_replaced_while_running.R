# A running activation keeps its frame's enclosure alive, so a hot loop compiled for a closure
# keeps running after the closure's environment is replaced and the old one is collected.
mk <- function() {
  k <- 2
  function(n) {
    s <- 0
    for (i in seq_len(n)) {
      s <- s + i * k
      if (i == 300000L) {
        environment(h) <<- globalenv()
        invisible(gc(full = TRUE))
        x <- lapply(1:20000, function(j) c(j, j))
        invisible(gc(full = TRUE))
      }
    }
    s
  }
}
h <- mk()
print(h(600000))
print(tryCatch(h(10), error = conditionMessage))
