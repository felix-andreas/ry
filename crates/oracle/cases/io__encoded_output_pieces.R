# Text that the connection's encoding cannot hold ends the piece it is printed in.
setwd(tempdir())
v <- data.frame(`größe` = c("a", "\u65e5\u672c\u8a9e"), check.names = FALSE)
write.table(v, "f", fileEncoding="latin1"); print(readBin("f","raw",1000)); print(scan("f","",quiet=TRUE)); 
write.table(v[2:1,,drop=FALSE], "f", fileEncoding="latin1"); print(readBin("f","raw",1000)); 
con <- file("f","w",encoding="latin1"); writeLines(c("a\u65e5b","c"),con); cat("x\u65e5\n","z\n",file=con); close(con);  print(rawToChar(readBin("f","raw",1000)))
con <- file("f","w",encoding="latin1"); try(writeLines(c("a\u65e5b","c"),con,sep="")); cat("x\u65e5\n","z\n",file=con,sep=""); close(con);  print(rawToChar(readBin("f","raw",1000)))
con <- file("f","w",encoding="latin1"); cat("x\u65e5","y", "\u65e5","z",file=con); cat("ab",file=con); close(con);  print(rawToChar(readBin("f","raw",1000)))
