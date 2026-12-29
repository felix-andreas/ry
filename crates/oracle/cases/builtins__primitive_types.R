# The type, mode, class and printed form of GNU R's base primitives, and how two of them are saved.
names <- c("(", "{", "if", "for", "while", "repeat", "break", "next", "function", "return", "switch", "&&", "||", "<-", "<<-", "=", "[", "[[", "$", "@",
  "[<-", "[[<-", "$<-", "@<-", "quote", "substitute", "missing", "on.exit", "UseMethod", "expression", "call", "browser", "log", "round", "signif", "rep",
  "forceAndCall", ".Internal", "c", "list", "+", "sum", "max", "seq_len", "seq_along", "names<-", "is.function", "is.na", "invisible", "interactive",
  "environment<-", ".C", ".Call", ".External", ".Primitive", "standardGeneric", "as.call", "as.environment", "lazyLoadDBfetch", "xtfrm", "exp", "cumsum", "%*%", ":", "~", "::"[0])
for (n in names) { x <- get(n, baseenv()); cat(n, typeof(x), mode(x), class(x), ""); print(x) }
print(serialize(list(log, `(`, rep, call), NULL, version = 2)); str(log); str(`(`)
identical(unserialize(serialize(log, NULL)), log)
# Closures of base are no primitives.
for (n in c("stop", "warning", "identity", "is.primitive", "dyn.load", "foo")) print(inherits(try(.Primitive(n), silent = TRUE), "try-error"))
for (n in c("log", "(", "sum", "if", "rep")) { x <- get(n); print(tryCatch({ attr(x, "a") <- 1; "set" }, error = conditionMessage)); cat(substring(sub("^@[^ ]* ", "", capture.output(.Internal(inspect(x)))[1L]), 1, 13), "\n") }
