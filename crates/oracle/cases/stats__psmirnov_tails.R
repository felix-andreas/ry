# Both tails of the Smirnov distribution are summed directly, so a small upper tail keeps its
# digits.
print(psmirnov(7/13,sizes=c(26,26),z=NULL),digits=17)
print(psmirnov(7/13,sizes=c(26,26),lower=FALSE),digits=17)
Job <- matrix(c(1,2,1,0, 3,3,6,1, 10,10,14,9, 6,7,12,11), 4, 4)
print(psmirnov(c(.3,.5,.7,1),sizes=c(5,7),lower=FALSE),digits=17)
print(psmirnov(c(.3,.5,.7,1),sizes=c(50,70),lower=FALSE),digits=17)
print(psmirnov(c(.3,.5,.7,1),sizes=c(50,70),lower=TRUE),digits=17)
print(psmirnov(c(.3,.5,.7,1),sizes=c(5,7),z=c(1,1,2,3,4,4,4,5,6,7,8,9),lower=FALSE),digits=17)
print(psmirnov(c(.3,.5,.7,1),sizes=c(5,7),z=c(1,1,2,3,4,4,4,5,6,7,8,9),lower=TRUE),digits=17)
print(psmirnov(c(.3,.5,.7,1),sizes=c(5,7),alternative="less",lower=FALSE),digits=17)
print(psmirnov(c(.3,.5,.7,1),sizes=c(7,5),alternative="greater",lower=TRUE),digits=17)
print(psmirnov(c(-1,0,1e-9),sizes=c(7,5),lower=TRUE),digits=17)
print(psmirnov(c(-1,0,1e-9),sizes=c(7,5),lower=FALSE),digits=17)
