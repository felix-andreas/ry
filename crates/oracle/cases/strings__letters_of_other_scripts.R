# Digits of other scripts are letters; superscripts, fractions and circled numbers are not.
cp <- c(0xb2,0xbd,0x660,0x3258,0x2074,0xe9,0x2009,0x2028,0x1c5,0x300); x <- intToUtf8(cp, multiple=TRUE)
for (k in c("alnum","alpha","blank","cntrl","digit","graph","lower","print","punct","space","upper","xdigit")) print(utils:::charClass(cp,k))
try(utils:::charClass("a","word")); try(utils:::charClass("a","foo"))
g <- function(t) tryCatch(deparse(parse(text=t)[[1]]), error=function(e) "ERR"); print(sapply(x, function(z) g(paste0("a",z,"<-",z,"1"))))
for (z in c(0x1680, 0x2003, 0x2009, 0x3000, 0xa0, 0x202f, 0x200b)) print(g(paste0("f(1,", intToUtf8(z), "2)")))
print(make.names(paste0("a", x)))
