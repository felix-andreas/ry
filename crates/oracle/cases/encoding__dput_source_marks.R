# The encoding marks of strings that come back through a file.
setwd(tempdir()); f <- "g"
s <- function(v, ...) { dput(v, f, ...); w <- source(f, local = TRUE)$value; print(Encoding(w)); print(Encoding(names(w))); print(Encoding(dget(f))); print(Encoding(eval(parse(f)[[1]]))); print(Encoding(eval(parse(text=readLines(f))))) }
s(c(a = "\u00df", b = ""), control = NULL)
s(c("\u00df", ""), control = NULL)
s(c("\u00df", ""))
s(c("\u00df", "\u65e5"))
s(c("\u00df", "\u65e5", a="b"))
s(c("\u00fc" = "\u00df", "\u65e5", a="b"))
s(c("\u00fc" = "a", a="b"))
s(structure(c("\u65e5\u672c\u8a9e", ""), names = c("a", "b")))
v <- structure(c("\u65e5\u672c\u8a9e", ""), names = c("a", "b"))
dump("v", f); Encoding(source(f, local=TRUE)$value)
writeLines(capture.output(print(strrep("a", 70000))), f)
tryCatch(dget(f), error = function(e) cat(substr(conditionMessage(e), 1, 80), "\n"))
writeLines('[1] "a"', f)
tryCatch(dget(f), error = function(e) cat(substr(conditionMessage(e), 1, 80), "\n"))
v <- c(strrep("a", 65535), strrep("\u00e4", 4096), "\u65e5", "end")
writeLines(capture.output(print(v)), f); substr(readLines(f),1,20)
tryCatch(dget(f), error = function(e) cat(substr(conditionMessage(e), 1, 80), "\n"))
sub("[[:upper:]]", "X", c("", "a\tb\nc", "a\u00a0b"), useBytes = TRUE)
for (cl in c("upper","lower","alpha","space","punct","alnum","blank","cntrl","digit","graph","print","xdigit")) { p <- paste0("[[:",cl,":]]"); cat(cl, length(which(sapply(128:255, function(i) grepl(p, rawToChar(as.raw(i)), useBytes=TRUE)))), length(which(sapply(128:255, function(i) grepl(p, rawToChar(as.raw(i)), useBytes=TRUE,perl=TRUE)))),"\n") }
grepl("\\w", "\xe4", useBytes=TRUE); grepl("^.$", "\xe4", useBytes=TRUE); grepl("\xC4", "\xe4", useBytes=TRUE, ignore.case=TRUE)
