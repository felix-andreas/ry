# The base environment and namespace are locked: no route adds or removes a binding there, while
# an unlocked binding can change its value.
t <- function(e) print(tryCatch(e, error = conditionMessage, warning = conditionMessage))
t(environmentIsLocked(baseenv())); t(environmentIsLocked(.BaseNamespaceEnv))
t(assign("zz", 1, baseenv())); t(assign("zz", 1, .BaseNamespaceEnv)); t(eval(quote(zz <- 1), baseenv()))
t(eval(quote(zz <- 1), .BaseNamespaceEnv)); t(local(T <<- 1)); t(assign("sum", 1, baseenv()))
t(delayedAssign("zz", 1, assign.env = baseenv()))
t(rm("sum", envir = baseenv())); t(rm("zz", envir = baseenv())); t(rm("sum", envir = .BaseNamespaceEnv))
t(list2env(list(zz = 1), baseenv())); t(.Internal(mkUnbound(as.name("sum"))))
t(with(baseenv(), zz <- 3)); f <- function() 1; t({environment(f) <- baseenv(); f()})
t(eval(quote(for (zz in 1) 1), baseenv())); t(eval(quote(zz[1] <- 1), baseenv())); t(eval(quote(sum[1] <- 1), baseenv()))
t({makeActiveBinding("zz", function() 1, baseenv()); zz}); t(makeActiveBinding("sum", function() 1, baseenv())); t(sys.source(textConnection("a<-1"), baseenv()))
t(bindingIsLocked(".Device", baseenv())); t(.Device);
t(exists("zz")); t({unlockBinding("T", baseenv()); assign("T", 0, baseenv()); T}); t(lockEnvironment(baseenv()))
