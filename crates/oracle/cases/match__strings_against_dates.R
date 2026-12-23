# match() reads strings as dates when the other operand is a Date.
t <- function(e) withCallingHandlers(tryCatch(print(e), error=function(e) cat("E", deparse(conditionCall(e))[1], conditionMessage(e),"\n")), warning=function(w) {cat("W", deparse(conditionCall(w))[1], conditionMessage(w),"\n"); invokeRestart("muffleWarning")})
d<-as.Date(c("2024-01-01","2024-01-02",NA)); d2<-structure(c(19723L,19724L),class=c("sub","Date")); p<-as.POSIXct(d2)
for (s in list("2024-1-2","2024/01/02","19724","x",NA_character_,"2024-01-02 11:00",c("2024-01-02","x"),c("x","2024-01-02"),character(),"02.01.2024", "NA","","24-01-02"," 2024-01-02",c("2024-01-02","2024/01/02"))) {t(match(s,d)); t(match(d,s)); t(match(s,d2))}
t(match(structure("2024-01-02",class="zz"),d)); t(match(c(a="2024-01-02"),d)); t(match(structure("2024-01-02",class="Date"),"2024-01-02")); t(match("2024-01-02",structure("2024-01-02",class="Date")))
t(match(I("2024-01-02"),d)); t(match("2024-01-02",structure(c(1.5,19724.5),class="Date")))
as.character.Date<-function(x,...){cat("ac\n");"q"}; as.Date.character<-function(x,...){cat("ad\n");1}; as.Date <- function(x,...) {cat("ad0\n");2}
t(match("2024-01-02",d)); t(match(d,"2024-01-02"));t(match("q",d))
