# Which operands of match() the conversion to dates and mtfrm() apply to.
t <- function(e) withCallingHandlers(tryCatch(print(e), error=function(e) cat("E", deparse(conditionCall(e))[1], conditionMessage(e),"\n")), warning=function(w) {cat("W", deparse(conditionCall(w))[1], conditionMessage(w),"\n"); invokeRestart("muffleWarning")})
d<-as.Date(c("2024-01-01","2024-01-02",NA)); cd<-structure("2024-01-02",class="Date")
t(match(cd,d)); t(match(d,cd)); t(match(cd,cd)); t(match(structure("2024-01-02",class=c("a","factor")),d)); t(match(list("a"),d))
z<-structure("2024-01-02",class="zz"); mtfrm.zz<-function(x){cat("m\n");"q"}; t(match(z,d)); t(match(d,z))
t(match("2024-02-30",d)); t(match("2024-01-02x",d)); t(match("caf\xe9",d)); b<-"2024-01-02";Encoding(b)<-"bytes"; t(match(b,d))
s<-asS4(d); t(match("2024-01-02",s))
