# A url() connection reads its body as it arrives, and download.file() writes it as it arrives.
# The session's own help server answers the requests, since both GNU R's transfer loop and ry's
# serve it while they wait.
options(help.ports = 31871:31890)
invisible(tools::startDynamicHelp(TRUE))
port <- tools:::httpdPort()
address <- function(path) sprintf("http://127.0.0.1:%d/custom/stream/%s", port, path)
handlers <- tools:::.httpd.handlers.env
handlers[["stream"]] <- function(path, query, body, headers) {
  if (grepl("lines", path)) return(list(paste0("line ", 1:300000, "\n", collapse = ""), "text/plain"))
  if (grepl("bytes", path)) return(list(as.raw(rep(0:255, 4000)), "application/octet-stream"))
  list("missing", "text/plain", NULL, 404L)
}
con <- url(address("lines")); open(con)
readLines(con, 2)
readLines(con, 1)
close(con)
x <- readLines(address("lines")); length(x); x[length(x)]
con <- url(address("bytes"), "rb")
head(readBin(con, "raw", 5))
length(readBin(con, "raw", 2e6))
close(con)
f <- tempfile()
download.file(address("bytes"), f, quiet = TRUE)
file.size(f)
r <- tryCatch(download.file(address("nothing"), f, quiet = TRUE), warning = function(w) gsub(port, "PORT", conditionMessage(w)))
r
file.exists(f)
r <- tryCatch(download.file(address("bytes"), file.path(tempdir(), "absent", "f"), quiet = TRUE), warning = function(w) gsub(tempdir(), "TMP", gsub(port, "PORT", conditionMessage(w)), fixed = TRUE))
r
tools::startDynamicHelp(FALSE)
