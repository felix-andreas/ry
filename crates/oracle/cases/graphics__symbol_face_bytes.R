# The symbol face (font 5) reads a string's bytes as Adobe Symbol codes, whatever its encoding.
pdf(NULL)
plot.new()
for (s in c("\256", "ab", "\xe5", "α", "\xd6\xd7")) {
  print(c(strwidth(s, font = 5, units = "inches"), strheight(s, font = 5, units = "inches")))
}
print(strwidth(expression(symbol("\256")), units = "inches"))
print(strwidth(expression(symbol("\xe5")), units = "inches"))
print(strwidth(expression(symbol("ab")), units = "inches"))
library(grid)
print(convertWidth(grobWidth(textGrob("\256", gp = gpar(fontface = 5))), "inches", valueOnly = TRUE))
print(convertWidth(grobWidth(textGrob("\xe5\xd6", gp = gpar(fontface = 5))), "inches", valueOnly = TRUE))
invisible(dev.off())
