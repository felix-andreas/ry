# Strings of other encodings in a list matrix.
l <- list("a\"b\\", "a\nb\t\001", "\u00a0\u200b", NA_character_, structure("b",class="q"), "\\x")
Encoding(b <- "a\xffb"); b2 <- b; Encoding(b2) <- "bytes"; b3 <- "a\xe4"; Encoding(b3) <- "latin1"
t <- tryCatch(print(matrix(list(b2))), error=function(e) print(conditionMessage(e))); l <- c(l,b3); print(matrix(l)); print(array(l, c(4,1,2))); print(matrix(l), quote=FALSE); print(matrix(l), right=TRUE)
l2 <- list(strrep("a\"", 60), strrep("\\", 98), strrep("\\", 99), strrep("\\",101), paste0(strrep("a",97),"\u00e4"),paste0(strrep("a",98),"\u00e4"), 1:3); print(matrix(l2)); print(matrix(l2,1))

