# expect: type-mismatch
# A top-level literal binding settles in its own statement, so `total <- 0` is an `I64` that an
# `F64` fold cannot take. The finding points at `total <- 0` and says to write `0.0` or annotate
# `total: F64 <- 0`.
total <- 0
xs <- [1.5, 2.5]
total <- List.walk(xs, total, \(sum, x) sum + x)
print(total)
