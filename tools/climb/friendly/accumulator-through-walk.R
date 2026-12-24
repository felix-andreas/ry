# expect: type-mismatch
# Outside every function `total <- 0` is one of R's numbers, which a fold over ry's numbers cannot
# take. The finding points at `total <- 0` and says to write `total: F64 <- 0`.
total <- 0
xs <- [1.5, 2.5]
total <- List.walk(xs, total, \(sum, x) sum + x)
print(total)
