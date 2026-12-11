# Complex `%*%`, `crossprod` and `tcrossprod` with `NA`, `NaN`, `Inf` and `-Inf` entries under
# both `matprod = "default"` and `matprod = "internal"`. C99 Annex G recovers infinite products
# where Fortran's plain formula yields NaN, and a single `NA` operand keeps its `NA` payload
# distinct from `NaN`.
fmt <- function(m) {
  f <- function(v) ifelse(is.nan(v), "NaN", ifelse(is.na(v), "NA", format(v)))
  paste(sprintf("(%s,%s)", f(Re(m)), f(Im(m))), collapse = " ")
}

vals <- list(
  na_cplx = NA_complex_,
  na_1i = complex(real = NA_real_, imaginary = 1),
  one_na = complex(real = 1, imaginary = NA_real_),
  nan_0 = complex(real = NaN, imaginary = 0),
  nan_1i = complex(real = NaN, imaginary = 1),
  one_nan = complex(real = 1, imaginary = NaN),
  inf_0 = complex(real = Inf, imaginary = 0),
  ninf_0 = complex(real = -Inf, imaginary = 0),
  inf_inf = complex(real = Inf, imaginary = Inf),
  nan_inf = complex(real = NaN, imaginary = Inf),
  zero = 0 + 0i,
  one_i = 1 + 1i,
  i = 0 + 1i
)

for (mode in c("default", "internal")) {
  options(matprod = mode)
  cat("=== mode:", mode, "===\n")
  for (nm in c("na_cplx", "na_1i", "one_na", "nan_0", "nan_1i", "one_nan", "inf_0", "ninf_0", "inf_inf", "nan_inf")) {
    for (fin in c("zero", "one_i", "i")) {
      a <- matrix(vals[[nm]], 1, 1)
      b <- matrix(vals[[fin]], 1, 1)
      cat(sprintf("L %s x %s | mm=%s cr=%s tc=%s\n", nm, fin, fmt(a %*% b), fmt(crossprod(a, b)), fmt(tcrossprod(a, b))))
      cat(sprintf("R %s x %s | mm=%s cr=%s tc=%s\n", fin, nm, fmt(b %*% a), fmt(crossprod(b, a)), fmt(tcrossprod(b, a))))
    }
  }
  # Both operands non-finite (excluding NA-vs-NaN payload ties that depend on C compiler operand order).
  for (pair in list(
    c("na_cplx", "na_1i"), c("na_cplx", "inf_0"), c("na_cplx", "inf_inf"),
    c("na_1i", "na_1i"), c("na_1i", "inf_0"), c("na_1i", "inf_inf"),
    c("one_na", "na_1i"), c("one_na", "inf_0"), c("one_na", "inf_inf"),
    c("nan_0", "nan_0"), c("nan_0", "nan_1i"), c("nan_0", "inf_0"), c("nan_0", "inf_inf"),
    c("nan_1i", "nan_0"), c("nan_1i", "nan_1i"), c("nan_1i", "inf_0"), c("nan_1i", "inf_inf"),
    c("inf_0", "na_1i"), c("inf_0", "nan_0"), c("inf_0", "nan_1i"), c("inf_0", "inf_0"), c("inf_0", "inf_inf"),
    c("inf_inf", "na_1i"), c("inf_inf", "nan_0"), c("inf_inf", "nan_1i"), c("inf_inf", "inf_0"), c("inf_inf", "inf_inf")
  )) {
    a <- matrix(vals[[pair[1]]], 1, 1)
    b <- matrix(vals[[pair[2]]], 1, 1)
    cat(sprintf("B %s x %s | mm=%s cr=%s tc=%s\n", pair[1], pair[2], fmt(a %*% b), fmt(crossprod(a, b)), fmt(tcrossprod(a, b))))
  }
  # Multi-element 2x2 matrices combining finite, NA, NaN, and Inf terms.
  m1 <- matrix(c(1 + 2i, NA_complex_, complex(real = NaN, imaginary = 1), Inf + 0i), 2, 2)
  m2 <- matrix(c(0 + 1i, 2 - 1i, 0 + 0i, 1 + 1i), 2, 2)
  cat("M2 mm:", fmt(m1 %*% m2), "\n")
  cat("M2 cr:", fmt(crossprod(m1, m2)), "\n")
  cat("M2 tc:", fmt(tcrossprod(m1, m2)), "\n")
}
options(matprod = "default")
