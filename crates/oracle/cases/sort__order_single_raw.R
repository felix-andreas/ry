t <- function(e) print(tryCatch(e, error = function(e) conditionMessage(e)))
t(order(as.raw(255))); t(order(as.raw(c(3,1,2)))); t(order(as.raw(c(3,1,2)), decreasing=TRUE)); t(order(as.raw(c(3,1,2)), c(1,1,1))); t(factor(as.raw(c(3,1,3)))); t(sort(as.raw(c(3,1)))); t(order(as.raw(c(3,1,2)), method="radix")); t(order(as.raw(c(3,1,2)), method="shell")); t(rank(as.raw(3:1))); t(sort.list(as.raw(3:1)))
t(order(as.raw(1), 1)); t(order(raw())); t(order(as.raw(1:2), 1:2)); t(order(1:2, as.raw(1:2)));t(order(c(1,1), as.raw(1:2))); t(order(NA, na.last=NA)); t(order(list(1))); t(order(list(1,2)))
