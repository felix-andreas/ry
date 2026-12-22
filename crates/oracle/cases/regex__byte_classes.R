# Character classes in byte mode follow Latin-1.
x <- vapply(128:255, function(i) rawToChar(as.raw(i)), "")
for (p in c("[[:upper:]]","[[:lower:]]","[[:alpha:]]","[[:space:]]","[[:punct:]]","[[:alnum:]]","[[:blank:]]","[[:cntrl:]]","[[:digit:]]","[[:graph:]]","[[:print:]]","[[:xdigit:]]","\\w","\\s","\\W",".","[^a]","\\d", "[[:upper:]a]", "[^[:upper:]]"))
  for (perl in c(FALSE,TRUE)) { r <- tryCatch(grepl(p, x, useBytes=TRUE, perl=perl), error=function(e) conditionMessage(e)); cat(p, perl, if (is.logical(r)) (128:255)[r], "\n") }
