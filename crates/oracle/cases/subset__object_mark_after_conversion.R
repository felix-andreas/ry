# Each way that an assignment turns an object into a list.
z <- structure(1:3, class = "tagged", u = 1, names = c("p","q","r")); z[2] <- list(1); dput(z); str(attributes(z)); is.object(z); inherits(z, "tagged"); 
z <- structure(1:3, class = "tagged", u = 1); z["a"] <- list(1); dput(z); is.object(z)
z <- structure(1:3, class = "tagged", u = 1); z[["a"]] <- list(1); dput(z); is.object(z)
z <- structure(1:3, class = "tagged", u = 1); z[[2]] <- list(1); dput(z); is.object(z)
z <- structure(1:4, class = "tagged", u = 1, dim=c(2L,2L)); z[1,2] <- list(1); dput(z); is.object(z); unclass(z)
z <- structure(1:4, class = "tagged", u = 1, dim=c(2L,2L)); z[[1,2]] <- list(1); dput(z); is.object(z)
z <- structure(1:4, class = "tagged", u = 1); y <- as.list(z);  is.object(y); y <- as.vector(z, "list"); is.object(y); y <- .Internal(as.vector(z, "list")); is.object(y)
z <- structure(1:4, class = "tagged", u = 1); storage.mode(z) <- "list"; is.object(z)
z <- structure(1:4, class = "tagged", u = 1); z[2] <- expression(a); is.object(z); dput(z)
z <- structure(1:4, class = "tagged", u = 1); z$a <- 2; is.object(z); dput(z)
z <- factor("a"); z <- unclass(z); class(z) <- "tagged"; z[2] <- list(1); is.object(z)
print.tagged <- function(x, ...) cat("TAGGED\n"); z <- structure(1:3, class = "tagged"); z[2] <- list(1); z; print(z); length.tagged <- function(x) 99L; length(z)

