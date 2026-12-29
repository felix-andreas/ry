# iconv() marks what it cannot convert in the style that `sub` names, planes beyond the first included.
print(iconv("a\U0001F604b\u20ac", "UTF-8", "latin1", sub = "Unicode"))
print(iconv("a\U0001F604b\u20ac", "UTF-8", "latin1", sub = "c99"))
print(iconv("a\U0001F604b\u20ac", "UTF-8", "latin1", sub = "byte"))
print(iconv("a\U0010FFFFb\u20ac", "UTF-8", "ASCII", sub = "Unicode"))
