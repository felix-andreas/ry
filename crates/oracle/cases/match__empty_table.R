# match() with an empty table takes its length from the value as it is, before any conversion.
x <- as.POSIXlt(c("2024-01-01", "2024-01-02"), tz = "UTC")
print(match(x, NULL)); print(match(x, x[0])); print(match(x, x)); print(match(x, character())); print(match(x, list())); print(x %in% NULL)
print(match(factor(c("a", "b")), NULL)); print(match(factor("a"), character())); print(match(as.Date("2024-01-01"), NULL)); print(match(NULL, NULL)); print(match(NULL, 1:2))
print(match(data.frame(a = 1:2, b = 1:2), NULL)); print(match(1:3, NULL, nomatch = 0L)); print(match(list(1, "a"), NULL))
