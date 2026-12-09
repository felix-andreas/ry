# agrep, agrepl and adist with regular expressions run on TRE's approximate
# matcher: `max.distance` bounds pass deletions and insertions in TRE's order,
# an NA pattern gives an integer NA even from agrepl, and adist without
# `partial = FALSE` warns that it is ignored, then fails as GNU R does.
x <- c("abcd", "abd", "abxcd", "xxabcdxx", "ab", "", "ABCD", NA)
print(agrep("abcd", x, max.distance = list(all = 1, del = 0, ins = 1)))
print(agrep("abcd", x, max.distance = list(all = 1, del = 1, ins = 0)))
print(agrepl("abcd", x, max.distance = 1, ignore.case = TRUE))
print(agrep("a[bx]+d", x, max.distance = 1, fixed = FALSE, value = TRUE))
print(agrep("^ab", x, max.distance = 0, fixed = FALSE))
print(agrep("a.c", x, max.distance = 1))
print(agrepl(NA, x))
print(agrep(NA, x))
print(tryCatch(agrep("a(b", x, fixed = FALSE), error = conditionMessage))
print(tryCatch(agrep("abc", x, costs = c(1, 2)), error = conditionMessage))

m <- adist("a[bc]+", c("cbb", "caabcbaac", "zzz", NA), fixed = FALSE, partial = TRUE, counts = TRUE)
print(m)
print(attr(m, "counts"))
print(attr(m, "offsets"))
print(adist("ab", c("xaby", "b"), partial = TRUE, costs = c(ins = 2, del = 3, sub = 5), counts = TRUE))
print(tryCatch(adist("ab", "xaby", fixed = FALSE, partial = FALSE), warning = conditionMessage))
print(tryCatch(suppressWarnings(adist("ab", "xaby", fixed = FALSE, partial = FALSE)), error = conditionMessage))

print(tryCatch(regexpr("(", "a"), error = conditionMessage, warning = conditionMessage))
