setwd(tempdir()); options(warn=1)
for (s in c("a,\"it's\",b\n1,2\n", "a,'x\"y\"z',b\n1\n","a,'x\"y',b\n1\n2'\n","'\"',a\nb'\n,c\"\n'\n")) { cat(s,file="f"); print(count.fields("f",sep=",")); print(count.fields("f")) }
b <- function(...) unlist(lapply(list(...), function(x) if (is.character(x)) charToRaw(x) else as.raw(x)))
for (L in list(b("a",0,"b'c",0,"d\nx,y"), b("a",0,"'",0,"'\nx,y"), b("a'",0,",'",0,"\nx,y"), b("a",0,0,0,",'",0,",\n,\nx,y"), b("a'",0,0,0,",',\n,\nx,y"),b("a'",0,"#",0,",'\n,\nx,y"), b(0,",",0,",\n"),b("'",0,"',a\nb"),b("'",0,0,"',a\nb"),b("'",0,0,0,"',a\nb"))) { writeBin(L,"f"); print(count.fields("f",sep=",")); }
