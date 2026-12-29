# list.files() and list.dirs() refuse a missing pattern, path or flag.
t <- function(e) print(tryCatch(e, error = conditionMessage, warning = conditionMessage))
h <- tempfile(); dir.create(h); file.create(file.path(h, c("abc", "ldpaths", ".dot"))); dir.create(file.path(h, "sub"))
t(list.files(h, pattern = NA_character_)); t(list.files(h, NA)); t(list.files(h, pattern = 1)); t(list.files(h, pattern = character()))
t(list.files(h, pattern = c("ldp", "b"))); t(list.files(h, pattern = "")); t(list.files(NA_character_)); t(list.files(1)); t(list.files(character()))
t(list.files(h, all.files = NA)); t(list.files(h, full.names = NA)); t(list.files(h, recursive = NA)); t(list.files(h, ignore.case = NA))
t(list.files(h, recursive = TRUE, include.dirs = NA)); t(list.files(h, no.. = NA)); t(list.dirs(NA_character_)); t(list.dirs(1))
t(list.dirs(h, full.names = NA)); t(list.dirs(h, recursive = NA)); t(dir(h, pattern = NA_character_))
# The directory is shown as it was written, and one that does not exist has no entries.
old <- setwd(h); file.create("sub/x.R")
for (d in c("sub", "sub/", "./sub//")) { t(list.files(d, full.names = TRUE)); t(list.files(d, full.names = TRUE, all.files = TRUE)); t(list.files(d)); t(list.dirs(d)) }
t(list.files("./", full.names = TRUE, recursive = TRUE)); t(list.dirs("./")); t(list.files("none", all.files = TRUE)); setwd(old); invisible(NULL)
