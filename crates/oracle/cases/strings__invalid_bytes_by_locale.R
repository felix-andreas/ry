# A byte that is not valid UTF-8 prints as `\xNN` in a UTF-8 locale and in octal in the C
# locale, in print, deparse, str and encodeString alike. sprintf counts width and precision in
# bytes, so such a byte counts as one and a precision may cut inside a character.
x <- c("caf\xe9", "\x85\xff", "a\001b", "été", "日本x", "ab\xffcd\xfe")
for (f in c("%6s|", "%-6s|", "%.2s|", "%.4s|", "%6.4s|", "%.1s|", "%*s|")) {
  print(if (f == "%*s|") sprintf(f, 7L, x) else sprintf(f, x))
}
print(nchar(sprintf("%.4s", x), "bytes"))
print(charToRaw(sprintf("%.3s", x[6])))
print(sprintf("%5s|", NA_character_))
old <- Sys.getlocale("LC_CTYPE")
for (locale in c("C", old)) {
  invisible(Sys.setlocale("LC_CTYPE", locale))
  print(x[1:3])
  print(encodeString(x[1:3], quote = '"'))
  print(deparse(x[1:2]))
  str(x[1:2])
  print(format(x[1:2]))
  print(noquote(x[1:2]))
}
