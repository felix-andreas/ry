marked <- function(value) { x <- asS4(value); y <- x; y }
kept <- vapply(1:200, function(i) isS4(marked(1)) && isS4(marked(TRUE)) && isS4(marked(2L)), NA)
print(all(kept))
stepped <- function(value) { x <- value; for (i in 1:3) x <- x + 1; x }
print(any(vapply(1:200, function(i) isS4(stepped(asS4(1))), NA)))
