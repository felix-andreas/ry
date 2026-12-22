# A missing name of a dimension or of a slice prints as NA.
a <- array(1:8, c(2,2,2)); dn <- list(c("a","b"), c("c","d"), c("e","f"))
for (n in list(c("x","y",NA), c(NA,"y","z"), c("x",NA,"z"), c("x","y",""), c("","","z"), rep(NA_character_,3))) { names(dn) <- n; dimnames(a) <- dn; print(a); print(a[,,1]) ; print(ftable(a))}
b <- array(list(1), c(1,1,2), list("a","b",c("c",NA))); names(dimnames(b)) <- c("x",NA,NA); print(b)
