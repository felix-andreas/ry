# stl() agrees with GNU R to the last bit, with and without robustness iterations.
options(digits = 17)
for (series in list(mdeaths, nottem, log(co2), ldeaths)) for (robust in c(FALSE, TRUE)) for (window in list("periodic", 7, 21)) {
  fit <- stl(series, s.window = window, robust = robust)
  print(apply(fit$time.series, 2, range)); print(sum(fit$weights)); print(fit$time.series[c(1, 17, 40), ])
}
fit <- stl(nottem, s.window = 11, s.degree = 1, t.window = 23, t.degree = 0, l.window = 15, l.degree = 0, s.jump = 3, t.jump = 2, l.jump = 4, inner = 3, outer = 4)
print(colSums(fit$time.series)); print(summary(fit$weights))
