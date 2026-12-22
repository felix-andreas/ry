# Literals parsed from files, connections and text.
setwd(tempdir()); f <- "g"
writeLines("'\u00e4'", f, useBytes=TRUE)
Encoding(source(f)$value)
Encoding(source(f, local=TRUE)$value)
r <- source(f); Encoding(r$value)
r <- source(f, local = TRUE); Encoding(r$value)
s <- function() { w <- source(f, local = TRUE)$value; print(Encoding(w)) }
s()
con <- file(f, "r"); e <- parse(con, keep.source=FALSE); close(con); Encoding(e[[1]])
con <- file(f, "r"); e <- .Internal(parse(con, n = -1, NULL, "?", "g", "unknown")); close(con); Encoding(e[[1]])
con <- file(f, "r"); e <- .Internal(parse(con, n = -1, NULL, "?", NULL, "unknown")); close(con); Encoding(e[[1]])
con <- file(f, "r"); e <- .Internal(parse(con, n = -1, NULL, "?", srcfilecopy("g", "a"), "unknown")); close(con); Encoding(e[[1]])
Encoding(parse(f)[[1]])
e <- .Internal(parse(stdin(), n = -1, "'\u00e5'", "?", srcfilecopy("g", "a"), "unknown"));Encoding(e[[1]])
Encoding(eval(quote(source(f)$value)))
