# expect: ok
# Outside every function a string is R's, so the annotation makes `name` a ry string.
name: Str <- "ry"
greet <- function(who: Str) -> Str Str.concat("hello ", who)
print(greet(name))
#> [1] "hello ry"
