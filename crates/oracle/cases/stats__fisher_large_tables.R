# Fisher's exact test of tables that are wider or taller than the other side, and the error that a
# caller catches to simulate the p-value when the table needs more than its workspace.
set.seed(1)
for (shape in list(c(5, 2, 400), c(2, 5, 400), c(4, 3, 50), c(3, 6, 20), c(6, 2, 200))) {
  counts <- matrix(rmultinom(1, shape[3], rep(1, shape[1] * shape[2])), shape[1], shape[2])
  print(signif(c(fisher.test(counts)$p.value, fisher.test(t(counts))$p.value), 7))
}
wide <- cbind(1:130, (1:130 * 7919) %% 101, 130:1)
print(tryCatch(fisher.test(wide, workspace = 2000)$p.value, error = function(e) substr(conditionMessage(e), 1, 12)))
