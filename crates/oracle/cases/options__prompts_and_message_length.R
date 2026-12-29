# The prompts hold a value's text as it prints, and warning.length keeps the value it was given.
set <- function(name, value) { old <- options(); on.exit(options(old[name])); print(tryCatch({ do.call(options, setNames(list(value), name)); getOption(name) }, error = conditionMessage)) }
for (name in c("prompt", "continue")) for (value in list("a", c("a", "b"), "", character(), NA_character_, NA, TRUE, NA_integer_, 2L, NA_real_, 1/3, 1e5, 1i, as.raw(1), as.name("x"), factor("u"), list("a"), expression(a), sum)) set(name, value)
for (value in list(100.5, "100", 100L, 99, 8170, 8171, NA, c(200, 1), 200+0i, list(200), TRUE)) set("warning.length", value)
