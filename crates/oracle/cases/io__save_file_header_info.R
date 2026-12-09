# R CMD build reads the serialization version of every .rda and .rds file it ships, through
# loadInfoFromConn2 and serializeInfoFromConn, to decide whether the package needs R >= 3.5.0.
d <- tempfile(); dir.create(d)
x <- 1
save(x, file = file.path(d, "xdr3.rda"))
save(x, file = file.path(d, "xdr2.rda"), version = 2)
save(x, file = file.path(d, "ascii3.rda"), ascii = TRUE)
save(x, file = file.path(d, "plain.rda"), compress = FALSE)
saveRDS(1:10, file.path(d, "three.rds"))
saveRDS(1:10, file.path(d, "two.rds"), version = 2)
writeLines("not a save file", file.path(d, "text.rda"))
invisible(file.create(file.path(d, "empty.rda")))
show <- function(info) if (is.list(info)) str(info[c("version", "min_reader_version", "format")]) else print(info)
for (file in c("xdr3.rda", "xdr2.rda", "ascii3.rda", "plain.rda", "text.rda", "empty.rda", "three.rds")) {
  con <- gzfile(file.path(d, file), "rb")
  show(tryCatch(.Internal(loadInfoFromConn2(con)), error = conditionMessage))
  close(con)
}
con <- gzfile(file.path(d, "xdr3.rda"))
print(.Internal(loadInfoFromConn2(con))$version)
print(isOpen(con))
close(con)
old <- setwd(d)
print(tools:::get_serialization_version(sort(dir())))
invisible(setwd(old))
invisible(NULL)
