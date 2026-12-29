# An output text connection is incomplete while its last line has no newline.
con <- textConnection("out", "w"); print(isIncomplete(con)); cat("no newline", file = con); print(isIncomplete(con)); print(out)
cat("\n", file = con); print(isIncomplete(con)); cat("a\nb", file = con); print(isIncomplete(con)); close(con); print(out)
con <- textConnection("a\nb"); print(isIncomplete(con)); readLines(con, 1); print(isIncomplete(con)); close(con)
f <- tempfile(); con <- file(f, "w"); cat("x", file = con); print(isIncomplete(con)); close(con)
