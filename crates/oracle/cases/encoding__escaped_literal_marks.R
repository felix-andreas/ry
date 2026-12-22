# Escapes that decide a literal's encoding mark.
Encoding("ä\x41"); Encoding("ä\n"); Encoding("ä\u41"); Encoding("\u41"); Encoding(r"(ä\x41)"); Encoding("\xc3\xa4"); Encoding("\303\244"); Encoding("ä\\")
f <- function() "ä\n"; Encoding(f()); Encoding(names(c(ä=1))); Encoding(names(c("ä\n"=1))); Encoding(names(list(`ä`=1)))
Encoding(as.character(quote(ä)))
Encoding(parse(text="'ä\\n'")[[1]]); Encoding(parse(text="'ä'")[[1]]); x <- "'ä'"; Encoding(x) <- "unknown"; Encoding(parse(text=x)[[1]]); Encoding(parse(text=c(x, "'ä'"))[[1]]);Encoding(parse(text=x, encoding="UTF-8")[[1]])
Encoding(parse(text=sub("ä", "\\\\u00e4", x))[[1]])
Encoding(eval(parse(text=x))); Encoding(names(eval(parse(text=sub("x", x, "c(x=1)")))))
