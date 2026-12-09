# Packages such as utf8 switch LC_CTYPE to C and then read the locale back to decide whether
# to print UTF-8 or escapes.
old <- Sys.getlocale("LC_CTYPE")
invisible(Sys.setlocale("LC_CTYPE", "C"))
Sys.getlocale("LC_CTYPE") == "C"
str(l10n_info())
invisible(Sys.setlocale("LC_CTYPE", old))
str(l10n_info()[c("MBCS", "UTF-8", "Latin-1")])
