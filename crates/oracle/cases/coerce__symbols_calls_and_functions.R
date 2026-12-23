t <- function(e) print(tryCatch(e, error = function(e) conditionMessage(e)))
t(as.vector(quote(a+b))); t(as.vector(pairlist(a=1,2))); t(typeof(as.vector(pairlist(a=1)))); t(as.vector(quote(f(x=1)))); t(as.vector(structure(quote(a+b),z=1)));t(as.vector(structure(quote(a+b),class="zz")))
t(as.vector(~a)); t(matrix(~a)); t(unlist(quote(a+b))); t(as.vector(quote(a+b),"list")); t(names(as.vector(quote(f(x=1)),"list")))
t(as.vector(formals(function(x,y=2) 1)))
t(attributes(as.vector(structure(pairlist(1),z=1))))
t(as.integer(expression(1,2))); t(as.vector(expression(1),"double")); t(as.numeric(expression(1,"a"))); t(as.character(expression(1,a)));t(sum(expression(1)))
t(as.integer(expression())); t(as.integer(list(1,"a",expression(2))));t(as.logical(expression(TRUE)))
for (v in list(quote(a), quote(a + b), sum, globalenv(), function(x) x)) for (m in c("any", "integer", "character", "list", "pairlist", "symbol", "raw")) { r <- tryCatch(as.vector(v, m), error = conditionMessage); cat(m, typeof(r), if (is.character(r)) r, "\n") }
t(as.integer(quote(a))); t(as.list(quote(a))); t(as.logical(globalenv())); t(as.numeric(sum)); t(as.vector(getClass("numeric")))
