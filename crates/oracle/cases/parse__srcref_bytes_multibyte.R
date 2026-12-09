# GNU R's lexer counts the bytes of a multibyte character inside a string literal or a
# backquoted name twice in a srcref's byte columns, up to the end of the line; columns count
# characters, and getParseData is unaffected.
show <- function(text) {
  parsed <- parse(text = text, keep.source = TRUE)
  refs <- vapply(attr(parsed, "srcref"), function(ref) paste(as.integer(ref), collapse = " "), "")
  data <- getParseData(parsed)
  cat(encodeString(text), refs, paste(data$col1, data$col2, collapse = ","), sep = "\n  ")
  cat("\n")
}
show("x <- \"été\"; y <- 1")
show("r\"(éé)\"; 1")
show("x <- \"é\néé\"; 1")
show("x <- '\U1F600'; 1")
show("x <- '日'; 1")
show("é <- 1; é")
show("# éé\nx; y")
show("x$`é`; 1")
show("'\\u00e9'; 1")
show("{\n  'xé'\n  y\n}")
f <- eval(parse(text = "function(a = 'éé') a", keep.source = TRUE)[[1]])
print(as.integer(attr(f, "srcref")))

# Unmarked lines, such as a file's from readLines, are not known to be UTF-8, so columns count
# bytes: a token's first column is its first byte's, its last its last byte's. Marked lines or
# `encoding = "UTF-8"` count characters.
path <- tempfile(fileext = ".R")
writeLines(c("é <- 1; éé", "\tx <- 'é'; `é`", "y <- 1 # é"), path, useBytes = TRUE)
lines <- readLines(path)
print(Encoding(lines))
for (parsed in list(
  parse(text = lines, keep.source = TRUE),
  parse(text = enc2utf8(lines), keep.source = TRUE),
  parse(path, keep.source = TRUE),
  parse(path, keep.source = TRUE, encoding = "UTF-8")
)) {
  for (ref in attr(parsed, "srcref")) cat(as.integer(ref), "\n")
  data <- getParseData(parsed)
  cat(paste(data$line1, data$col1, data$col2, collapse = ","), "\n")
}
unlink(path)
