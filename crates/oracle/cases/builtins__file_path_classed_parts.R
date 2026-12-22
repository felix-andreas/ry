t <- function(e) print(tryCatch(e, error = function(e) conditionMessage(e)))
t(file.path(as.Date("2024-01-31"), "x")); t(file.path(factor("q"), "x")); t(file.path(1:2, "x", list("a", 2)))
t(file.path(quote(a), "x"))
t(file.path(structure("a",class="zz"), "b")); as.character.yy <- function(x, ...) c("p","q"); t(file.path(structure("a",class="yy"), "b")); t(file.path(structure(1L,class="yy"), "b", fsep="-"));t(file.path(NULL,"a")); t(file.path("a",NA)); t(file.path(as.Date(NA),"b")); t(file.path(sum,"b")); t(file.path(quote(a+b),"b")); t(file.path(list("x",1:2),"b")); t(file.path("a", fsep=c("x","y"))); t(file.path("a", fsep=1));t(file.path("a","b", fsep=NA_character_)); t(file.path()); as.character.nn <- function(x,...) 3; t(file.path(structure(1L,class="nn"),"b"))
