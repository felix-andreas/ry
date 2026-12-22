# match() and its callers on classed objects against strings, numbers and lists, in both orders.
t <- function(e) tryCatch(e, error = function(c) cat("Error:", conditionMessage(c), "\n"), warning = function(c) cat("Warning:", conditionMessage(c), "\n"))
tz <- Sys.setenv(TZ = "UTC")
mtfrm.box <- function(x) vapply(unclass(x), function(e) toupper(e), "")
as.character.crate <- function(x, ...) paste0("crate-", unclass(x))
`[.crate` <- function(x, i) structure(unclass(x)[i], class = "crate")
d <- as.Date(c("2024-01-31", "2024-02-01", NA, "2024-01-31"))
objects <- list(
  Date = list(d, c("2024-01-31", "2024-02-01")),
  POSIXct = list(as.POSIXct(d) + c(0, 3600, 0, 0), c("2024-01-31", "2024-02-01 01:00:00", "2024-02-01")),
  midnights = list(as.POSIXct(d), c("2024-01-31", "2024-02-01")),
  POSIXlt = list(as.POSIXlt(d), c("2024-01-31", "2024-02-01")),
  factor = list(factor(c("b", "a", NA, "b")), c("a", "b")),
  difftime = list(as.difftime(c(1, 2.5, NA, 1), units = "hours"), c("1", "2.5", "1 hours")),
  box = list(structure(list("a", "b", "c", "a"), class = "box"), c("A", "B", "a")),
  crate = list(structure(c(1, 2, NA, 1), class = "crate"), c("crate-1", "crate-2", "1")),
  numeric_version = list(numeric_version(c("1.2", "1.10", "2", "1.2")), c("1.2", "1.10")))
for (name in names(objects)) {
  x <- objects[[name]][[1]]
  s <- objects[[name]][[2]]
  cat("==", name, "\n")
  cat("strings in object\n"); t(print(match(s, x))); t(print(s %in% x))
  cat("object in strings\n"); t(print(match(x, s))); t(print(x %in% s))
  cat("object in object\n"); t(print(match(x, x)))
  cat("list tables\n"); t(print(match(s, as.list(x)))); t(print(match(as.list(x), s)))
  cat("numbers\n"); t(print(match(x, c(1, 19753, 1706659200)))); t(print(match(c(1, 19753, 1706659200), x)))
  cat("factor\n"); t(print(factor(x))); t(print(factor(x, levels = s))); t(print(factor(s, levels = unique(x))))
  cat("sets\n")
  t(print(union(x, s))); t(print(intersect(x, s))); t(print(setdiff(x, s)))
  t(print(union(s, x))); t(print(intersect(s, x))); t(print(setdiff(s, x)))
  t(print(is.element(s, x))); t(print(setequal(x, s)))
  cat("unique\n"); t(print(unique(x))); t(print(duplicated(x))); t(print(anyDuplicated(x)))
  cat("groups\n"); t(print(tapply(1:4, x, sum))); t(print(split(1:4, x))); t(print(table(x)))
  cat("merge\n")
  t({left <- data.frame(n = 1:4); left$k <- x; right <- data.frame(k = s, m = seq_along(s))
    print(merge(left, right)); print(merge(right, left)); print(merge(left, right, all = TRUE))})
  t(print(merge(left, left, by = "k")))
}
