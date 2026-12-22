t <- function(e) print(tryCatch(e, error = function(e) conditionMessage(e)))
t(intToUtf8(factor("a"))); t(intToUtf8(NULL)); t(intToUtf8("a")); t(intToUtf8(TRUE)); t(intToUtf8(65.7))
t(intToUtf8(structure(97L,class="zz"))); t(intToUtf8(factor("a"), multiple=TRUE)); t(intToUtf8(as.Date(97))); t(intToUtf8(quote(a))); t(intToUtf8(sum)); t(intToUtf8(list(97L,98L)));t(intToUtf8(list(97L,98:99)));t(intToUtf8(1i))
