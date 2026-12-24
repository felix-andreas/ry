# `charClass` on codes that are no character.
utils:::charClass(c(NA,-1L,0xD800L,0x110000L,65L),"print")
bw <- function(...) cat(conditionMessage(tryCatch(bw.SJ(...), error=identity)), "\n")
bw(c(1,1,1))
bw(1)
bw("a")
