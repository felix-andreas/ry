# Which subscripts of `x[i] <- NULL` stretch the list first.
s<-function(x,i) {r<-tryCatch({x[i]<-NULL;length(x)},error=function(e) conditionMessage(e)); cat(deparse(i),length(x),":",format(r),"\n")}
for (n in 0:3) for (i in list(FALSE,TRUE,logical(),NA,c(FALSE,FALSE),c(TRUE,FALSE),c(FALSE,FALSE,FALSE),c(F,F,F,T),0,-1,1,5,integer(),c(F,F,F,F,F),"a",c(F,F,F,T,F),c(0,5),c(0,0),NA_integer_)) s(as.list(seq_len(n)),i)
