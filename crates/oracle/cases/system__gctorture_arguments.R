t <- function(l,e) cat(l, ": ", tryCatch({r <- e; paste(deparse(r),collapse="")}, error = function(e) paste("E", deparse(conditionCall(e))[1], conditionMessage(e))), "\n")
for (a in list(NULL, NA, "x", 1:2, sum, "TRUE", quote(a))) { t("a", gctorture(a)); gctorture(FALSE); t("b", gctorture2(a)); gctorture(FALSE); t("c", gctorture2(0,a)); t("d", gctorture2(0,1,a)) }
for (a in list(NULL, NA, "x", 1:2, "2020-01-01")) t("st", Sys.setFileTime("nope", a))
