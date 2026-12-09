# The options GNU R's `InitOptions` sets at start-up, as a script sees them.
str(options()[c("quiet", "echo", "max.contour.segments", "warnPartialMatchDollar",
    "warnPartialMatchArgs", "warnPartialMatchAttr", "showWarnCalls", "showErrorCalls",
    "showNCalls", "PCRE_study", "CBoundsCheck")])
grepl("%", getOption("rl_word_breaks"), fixed = TRUE)
