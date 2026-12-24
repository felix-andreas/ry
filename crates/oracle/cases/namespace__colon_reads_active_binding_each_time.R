# `package::name` for a name the namespace binds actively reads it on every evaluation.
reads <- 0
invisible(makeActiveBinding("counted_name", function() { reads <<- reads + 1; reads }, .BaseNamespaceEnv))
f <- function() base::counted_name
for (i in 1:5) print(f())
