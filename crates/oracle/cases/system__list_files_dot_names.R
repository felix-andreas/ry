# `.` and `..` keep their names whatever the directory is called, and are never listed as "".
h <- tempfile(); dir.create(h); old <- setwd(h)
dir.create("d/.hidden/deep", recursive = TRUE); dir.create("d/sub"); file.create(c("d/a", "d/.dot", "d/sub/b", "d/.hidden/c"))
setwd("d/sub")
flags <- c(FALSE, TRUE)
for (directory in c(".", "./", "..", "../", "../sub", "../sub/", "../.hidden", "../../d", "../../d/")) {
  for (full in flags) {
    cat("==", directory, full, "\n")
    for (recursive in flags) for (include in flags) for (no in flags) {
      print(list.files(directory, all.files = TRUE, full.names = full, recursive = recursive, include.dirs = include, no.. = no))
    }
    print(list.files(directory, full.names = full))
    print(list.files(directory, "^[.]+$", all.files = TRUE, full.names = full))
    for (recursive in flags) print(list.dirs(directory, full.names = full, recursive = recursive))
  }
}
print(setdiff(list.files(all.files = TRUE), c(".", "..")))
print(list.files(c(".", ".."), all.files = TRUE))
setwd(old); invisible(NULL)
