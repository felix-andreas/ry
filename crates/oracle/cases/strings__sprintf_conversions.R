t <- function(e) print(tryCatch(e, error = function(e) conditionMessage(e)))
w <- function(e) t(withCallingHandlers(e, warning = function(w) { cat("W:", conditionMessage(w), "| ", deparse(conditionCall(w))[1], "\n"); invokeRestart("muffleWarning") }))
w(sprintf("%g", 1+2i)); w(sprintf("%s", 1+2i)); w(sprintf("%d", 1+2i)); w(sprintf("%f", 1+0i)); w(sprintf("%d", 1+0i)); w(sprintf("%s", as.raw(1))); w(sprintf("%d", as.raw(1))); w(sprintf("%x", 3+0i))
w(sprintf("%f", as.raw(1))); w(sprintf("%f", list(1,2))); w(sprintf("%f", list(1,2:3))); w(sprintf("%f", factor(c("a","b"))))
as.double.kk <- function(x, ...) 42; w(sprintf("%f", structure(1L,class="kk"))); w(sprintf("%f", structure(1,class="kk")));w(sprintf("%s", structure(1L,class="kk")))
w(sprintf("%d", list(1,2))); w(sprintf("%f %s", 1L, sum)); w(sprintf("%f", sum)); w(sprintf("%g", NULL)); w(sprintf("%1$f %1$s", 2L)); w(sprintf("%1$f %1$s", 1+0i)); w(sprintf("%1$s %1$f", 1+0i)); w(sprintf("%1$f %1$d", 3L)); w(sprintf(c("%f","%s"), 3L)); w(sprintf(c("%s","%f","%d"), 3L)); w(sprintf("%1$f %1$f", 1+2i)); w(sprintf("%f", c(1+2i, NA, 3)));w(sprintf(c("%f","%g"), c(1+2i, NA, 3,1i)))
w(sprintf("%*d", 5L, 3L)); w(sprintf("%*d", 5, 3L)); w(sprintf("%*f", 5, 3+0i)); w(sprintf("%f", expression(1,2))); w(sprintf("%s", list(1,"a"))); w(sprintf("%f", TRUE))
for (v in list(3L, 3, 3.5, TRUE, "a", 1+0i, as.raw(3), list(3), factor("u"), c(3L,NA), c(3,NA), c(TRUE,NA), as.Date("2024-01-01"),structure(list(3),class="q")))
 { cat("==", deparse(v), "\n"); for (a in c("%d","%f","%s")) for (b in c("%d","%f","%s")) { cat(a, b, ""); t(sprintf(c(a,b), v)); cat(a, b, ""); t(sprintf(paste0("%1$",substr(a,2,2)," %1$",substr(b,2,2)), v)) }}
