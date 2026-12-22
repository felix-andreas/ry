t <- function(e) print(tryCatch(e, error = function(e) conditionMessage(e)))
t(file.exists(1)); t(dir.exists(1)); t(file.remove(1)); t(file.create(1)); t(file.exists(NULL)); t(file.exists(factor("a"))); t(file.exists(character()))
