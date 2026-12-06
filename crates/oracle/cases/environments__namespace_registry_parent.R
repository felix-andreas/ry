# The namespace registry's enclosure is NULL, and `parent.env()` returns it as is; only the empty
# environment has no parent.
registry <- .Internal(getNamespaceRegistry())
parent.env(registry)
environmentName(parent.env(registry))
tryCatch(parent.env(emptyenv()), error = conditionMessage)
exists("stats", envir = registry, inherits = FALSE)
environmentName(parent.env(globalenv())) != ""
