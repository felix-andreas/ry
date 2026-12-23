# A NaN imaginary part of a named complex number is printed without padding.
n <- function(x, names = letters[seq_along(x)]) print(setNames(x, names))
n(c(1+100i,1000+2i)); n(c(1.5+100i,1000+2.25i,complex(real=NaN,imaginary=1),NA)); n(c(1e10+1i,1e-10-30.5i)); n(c(complex(real=1,imaginary=NaN),0.349485+0.4808286i,complex(real=NaN,imaginary=2),complex(real=-Inf,imaginary=-Inf),complex(real=1.5,imaginary=Inf),NA))
n(c(NA,1i)); n(c(NA,0i)); n(complex(real=NaN,imaginary=1)); m<-matrix(c(1+100i,1000+2i,NA,Inf),2); print(m); dimnames(m)<-list(c("a","b"),NULL); print(m); a<-array(c(1+100i,1000+2i,3i),3,list(letters[1:3])); print(a)
i<-complex(real=1,imaginary=NaN)
n(c(i,10+1000i),c("abcdefghijkl","b")); n(c(i,10+1000i,i)); n(c(1+1i,i)); n(c(NA,i))
