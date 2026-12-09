# X-spline sampling: GNU R's step sizes, its closed-spline segments and its point-count errors,
# on base graphics and grid, on a vector and a pixel device.
show <- function(p) cat(length(p$x), format(sum(p$x), digits = 12), format(sum(p$y), digits = 12), "\n")
pdf(NULL)
plot(0:10, 0:10, type = "n")
x <- c(1, 3, 6, 8, 5); y <- c(2, 7, 4, 9, 1)
for (open in c(TRUE, FALSE)) for (rep in c(TRUE, FALSE)) for (s in list(-1, 0, 1, 0.5, c(0, -1, 1, -0.5, 0.3))) {
  cat(open, rep, s, ": ")
  show(xspline(x, y, s, open = open, repEnds = rep, draw = FALSE))
}
p <- xspline(x, y, 1, open = FALSE, draw = FALSE)
print(round(head(p$x, 6), 6))
show(xspline(c(1, 9), c(1, 9), 1, draw = FALSE))
show(xspline(c(0, 1e6, 3), c(0, 5, -1e6), 1, open = FALSE, draw = FALSE))
show(xspline(c(1, 1, 1), c(2, 2, 2), 1, open = FALSE, draw = FALSE))
tryCatch(xspline(c(1, 9), c(1, 9), 1, open = FALSE), error = conditionMessage)
tryCatch(xspline(c(1, 9, 3), c(1, 9, 3), 1, repEnds = FALSE), error = conditionMessage)
tryCatch(xspline(1, 1, 1), error = conditionMessage)
dev.off()
library(grid)
png(tempfile(fileext = ".png"), width = 300, height = 200)
for (open in c(TRUE, FALSE)) for (s in list(1, -1, c(0, 1, -1, 0.5))) {
  p <- xsplinePoints(xsplineGrob(c(.1, .3, .7, .9), c(.2, .8, .3, .6), shape = s, open = open))
  cat(open, s, ": ")
  show(lapply(p, as.numeric))
}
invisible(dev.off())
