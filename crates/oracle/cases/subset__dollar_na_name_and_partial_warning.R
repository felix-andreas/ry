# `$` matches names as text, so `NA` spells "NA" and the first such name wins, in every tier.
f <- function(l) l$`NA`
l <- setNames(list(1, 2), c(NA, "NA"))
for (i in 1:30) r <- f(l)
print(r)
print(l$`NA`)
print(l[["NA"]])

# A unique partial match warns under `warnPartialMatchDollar`; an exact one never does.
options(warnPartialMatchDollar = TRUE)
g <- function(l) l$ab
m <- list(abc = 1, ab_ = 2, xyz = 3)
print(g(list(abc = 1)))
print(m$ab)
print(m$xy)
print(m$xyz)
options(warnPartialMatchDollar = FALSE)
print(g(list(abc = 1)))
