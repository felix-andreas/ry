# .Last prints as the session ends, after the later passes of a repeated run have begun.
# oracle: runs once
.Last <- function() cat("last\n")
cat("first\n")
