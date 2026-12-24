# A plain object of type `object` and the same object with the S4 bit, through the type, coercion,
# subset and printing builtins.
oo <- asS3(getClass("S4")@prototype, complete=FALSE); x4 <- asS4(oo); o2 <- oo; attr(o2,"name") <- "Obi"
for (o in list(oo,x4,o2)) { print(c(typeof(o),mode(o),storage.mode(o),class(o),is.object(o),isS4(o),length(o)))
print(inherits(o,"object")); print(inherits(o,"S4")); print(is(o,"S4")); print(oldClass(o))
for (e in expression(o[1],o[[1]],o$a,o@name,o[1]<-1,o[[1]]<-1,o$a<-1,o+1,-o,sum(o),as.character(o),as.numeric(o),as.list(o),names(o),rep(o,2),is.na(o),nchar(o),format(o),cat(o),if(o)1,unlist(list(o)),c(o,o),as.vector(o),paste(o),dput(o),deparse(o),str(o),print(o),attributes(o),for(i in o) 1,match(o,1),order(o),lapply(o,c),o(), switch(o,1), as.environment(o), mode(unserialize(serialize(o,NULL))),exists("o",mode="object"),exists("o",mode="S4"),vector("object",1),vector("S4",1),as.vector(1,"object"),as.vector(o,"list"),is.vector(o),is.list(o),is.recursive(o),is.atomic(o), list(o), data.frame(o), as.logical(o), xtfrm(o), levels(o), dim(o), unclass(o), structure(o,class="kk"), format(structure(o,class="kk")), summary(o))) {
 cat("--", deparse(e), "\n"); tryCatch(print(eval(e)), error=function(e) print(conditionMessage(e)), warning=function(e) print(conditionMessage(e))) } }
