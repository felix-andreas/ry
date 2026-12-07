# url(): the object is classed "url" while the connection's own class is "url-libcurl", and a
# file:// URL is a plain file connection.
remote <- "http://127.0.0.1:9/never-opened"
con <- url(remote); print(class(con)); print(summary(con)$class)
print(class(getConnection(as.integer(con)))); close(con)
print(class(file(remote))); closeAllConnections()
print(tryCatch(url(remote, "w"), error = conditionMessage))
con <- url(remote); print(tryCatch(open(con, "w"), error = conditionMessage)); close(con)
path <- tempfile(); writeLines(c("a", "b"), path)
con <- url(paste0("file://", path)); print(class(con)); print(summary(con)$class)
print(identical(summary(con)$description, path)); print(readLines(con)); close(con)
con <- url(paste0("file://", path), "r"); print(isSeekable(con)); print(readLines(con, 1))
invisible(seek(con, 0)); print(readLines(con)); close(con)
con <- url(paste0("file://", path), "a"); writeLines("c", con); close(con); print(readLines(path))
gz <- tempfile(fileext = ".gz"); con <- gzfile(gz, "w"); writeLines("zipped", con); close(con)
print(length(readBin(url(paste0("file://", gz), "rb"), "raw", 100)) > 6)
unlink(c(path, gz))
