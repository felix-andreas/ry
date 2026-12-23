# `substr` refuses a string that is not valid UTF-8 only where it has to walk its characters.
x <- c("ab","\xfa\xb4\xbf\xbf\x9f"); Encoding(x) <- "UTF-8"
try(substr(x,1,1)); try(substr(x,1,2)); try(substr(x,2,2)); try(nchar(x)); try(substring(x,1,1));
x <- "\xe9a"; Encoding(x) <- "UTF-8"; try(substr(x,1,1)); try(substr("\xe9a",1,1)); try(substr("a\xe9a",1,1));try(substr("a\xe9a",1,2))
