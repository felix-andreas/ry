# max() and min() of numbers and strings compare the numbers seen before a string as numbers.
print(max(1/3, "0")); print(min(1/3, "a")); print(range(1/3,"a")); print(max("0", 1/3)); print(max("0", 2^60, 1L)); print(min("z",1e5)); print(max(c(1/3,1/7), "0")); print(min("z",TRUE,3L))
print(max(c(9,10),"1")); print(max(9,10,"1")); print(max("1",9,10)); print(max("1",c(9,10))); print(min(c(9,10),"a")); print(min("a",9,10))
print(max(NA_real_,"a",na.rm=TRUE)); print(max(NaN,"a",na.rm=TRUE)); print(max(numeric(),"a")); print(max("a",numeric())); print(max(TRUE,"0")); print(max(TRUE,2.5,"0")); print(max(NULL,"b")); print(max("b",NULL))
print(max(NA_character_,na.rm=TRUE)); print(max(character())); print(max(NA,"b",na.rm=TRUE)); print(max(NaN, 3, "A")); print(max(factor("a",levels="a",ordered=TRUE)))
print(pmax("0",1/3)); print(max(1:3,"2")); print(max("A","a","B")); print(try(max("a",1i)))
