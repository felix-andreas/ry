//! Linear algebra: the matrix products, base R's LAPACK internals (`La_solve`, `La_svd`,
//! `La_rs`, ...), `backsolve`, and the LINPACK routines base registers for `.Fortran`
//! (`dqrdc2` and the `dqrsl` family, `dtrco`).
//!
//! Results must match GNU R bit for bit. The matrix products are ry's own kernels, which sum in
//! reference BLAS's order and so match GNU R on its reference BLAS on every machine. The rest of
//! the numerical work runs in the same libraries GNU R links: its BLAS and LAPACK, found at runtime (the workspace builds without them; see
//! `library_candidates`), called with the same arguments, the same workspace queries, buffers at
//! the same addresses modulo 16 (see `Placed`) and the same Fortran calling convention (every argument by reference, a hidden length after the
//! arguments for each character argument). `dqrdc2` is R's own variant of LINPACK's QR, which no system library
//! ships, so it is written here from its description: Householder QR whose column pivoting only
//! moves a column to the end once its remaining norm falls below `tol` times its original norm.

use {
    crate::{
        arith,
        builtins::{Arg, BuiltinDef, Call, Generic, builtin, internal},
        coerce::coerce_vector,
        conditions,
        format::format_g,
        long_double::{self, LongDouble},
        makeconf::{expand_make, make_assignments},
        platform,
        unwind::{R, error},
        values::{
            self, alloc, complexes, complexes_mut, dims, get_attr, ints, ints_mut, length, nil,
            reals, reals_mut, symbols,
        },
    },
    heap::object::{Rcomplex, Sexp, SexpType, gp},
    std::{
        cell::Cell,
        ffi::{CStr, c_char, c_int, c_void},
        ops::{Deref, DerefMut},
        path::Path,
        sync::OnceLock,
    },
};

pub const BUILTINS: &[BuiltinDef] = &[
    builtin("%*%", 2, matprod).generic(Generic::MatrixOps),
    // R 4.4 made `crossprod` and `tcrossprod` primitives in the `matrixOps` group; before that
    // base R defined them as closures over the internals. Both exist so that either base loads.
    builtin("crossprod", -1, crossprod).generic(Generic::MatrixOps),
    builtin("tcrossprod", -1, tcrossprod).generic(Generic::MatrixOps),
    internal("crossprod", 2, crossprod),
    internal("tcrossprod", 2, tcrossprod),
    internal("La_solve", 3, la_solve::<f64>),
    internal("La_solve_cmplx", 3, la_solve::<Rcomplex>),
    internal("La_chol", 3, la_chol),
    internal("La_chol2inv", 2, la_chol2inv),
    internal("La_qr", 1, la_qr::<f64>),
    internal("La_qr_cmplx", 1, la_qr::<Rcomplex>),
    internal("qr_coef_real", 2, qr_coef::<f64>),
    internal("qr_coef_cmplx", 2, qr_coef::<Rcomplex>),
    internal("qr_qy_real", 3, qr_qy::<f64>),
    internal("qr_qy_cmplx", 3, qr_qy::<Rcomplex>),
    internal("La_svd", 5, la_svd::<f64>),
    internal("La_svd_cmplx", 5, la_svd::<Rcomplex>),
    internal("La_rs", 2, la_rs::<f64>),
    internal("La_rs_cmplx", 2, la_rs::<Rcomplex>),
    internal("La_rg", 2, la_rg::<f64>),
    internal("La_rg_cmplx", 2, la_rg::<Rcomplex>),
    internal("det_ge_real", 2, det_ge_real),
    internal("La_dgecon", 2, la_gecon::<f64>),
    internal("La_dtrcon", 2, la_trcon::<f64, false>),
    // R 4.4's `rcond(triangular = TRUE, uplo = "L")` and `.kappa_tri(uplo =)`.
    internal("La_dtrcon3", 3, la_trcon::<f64, true>),
    internal("La_zgecon", 2, la_gecon::<Rcomplex>),
    internal("La_ztrcon", 2, la_trcon::<Rcomplex, false>),
    internal("La_ztrcon3", 3, la_trcon::<Rcomplex, true>),
    internal("La_dlange", 2, la_lange::<f64>),
    // R 4.4's `norm()` of a complex matrix.
    internal("La_zlange", 2, la_lange::<Rcomplex>),
    internal("backsolve", 5, backsolve),
    internal("La_version", 0, la_version),
    internal("La_library", 0, la_library),
];

// The matrix products.

#[derive(Clone, Copy, PartialEq, Eq)]
enum Product {
    /// `x %*% y`
    Matrix,
    /// `crossprod(x, y)`: `t(x) %*% y`
    Cross,
    /// `tcrossprod(x, y)`: `x %*% t(y)`
    TransposedCross,
}

unsafe fn matprod(call: &Call<'_>) -> R<Sexp> {
    // R 4.3's `%*%` dispatches S4 methods, positionally, when either operand is an S4 object, and
    // never S3 ones.
    if call
        .args
        .iter()
        .take(2)
        .any(|arg| arg.value.has_gp(gp::S4_OBJECT))
    {
        let positional: Vec<Arg> = call
            .args
            .iter()
            .map(|arg| Arg {
                tag: nil(),
                value: arg.value,
            })
            .collect();
        if let Some(value) =
            crate::dispatch::s4_dispatch(call.op, call.call, &positional, call.env()?)?
        {
            return Ok(value);
        }
    }
    matrix_product(call, Product::Matrix)
}

unsafe fn crossprod(call: &Call<'_>) -> R<Sexp> {
    matrix_product(call, Product::Cross)
}

unsafe fn tcrossprod(call: &Call<'_>) -> R<Sexp> {
    matrix_product(call, Product::TransposedCross)
}

/// `%*%`, `crossprod` and `tcrossprod`, as GNU R computes them for `options(matprod=)`. The
/// modes `"default"`, `"blas"` and `"default.simd"` all give what GNU R's reference BLAS gives
/// (its NaN screen only chooses between loops that sum in the same order), and `"internal"`
/// accumulates in long double. They run in ry's own kernels rather than the installed BLAS, so
/// they need no library and give the same bits on every machine.
unsafe fn matrix_product(call: &Call<'_>, product: Product) -> R<Sexp> {
    let internal = crate::interp()
        .builtin(call.op.primitive_index())
        .is_some_and(|definition| definition.is_internal());
    let report = |message: &str| {
        if !internal {
            call.error(message)
        } else {
            error(message)
        }
    };
    if !internal && call.len() > 2 {
        crate::conditions::warning_call(
            call.call,
            format!(
                "more than 2 arguments passed to default method of '{}'",
                call.name()
            ),
        )?;
    }
    let x = values::materialize(call.arg(0))?;
    let symmetric = product != Product::Matrix && call.arg(1) == nil();
    let y = if symmetric {
        x
    } else {
        values::materialize(call.arg(1))?
    };
    if !is_numeric_or_complex(x) || !is_numeric_or_complex(y) {
        return Err(report("requires numeric/complex matrix/vector arguments"));
    }
    let x_dims = matrix_dims(x);
    let y_dims = matrix_dims(y);
    let (x_length, y_length) = (length(x), length(y));
    let ((x_rows, x_cols), (y_rows, y_cols)) = match (x_dims, y_dims) {
        (Some(x_shape), Some(y_shape)) => (x_shape, y_shape),
        // A scalar `x` multiplies a row vector `y`; otherwise two vectors make an inner product
        // (or, for `tcrossprod`, an outer one).
        (None, None) => match product {
            Product::Matrix if x_length == 1 => ((1, 1), (1, y_length)),
            Product::Matrix => ((1, x_length), (y_length, 1)),
            Product::Cross if x_length == 1 => ((1, 1), (1, y_length)),
            _ => ((x_length, 1), (y_length, 1)),
        },
        (None, Some((y_rows, y_cols))) => {
            let x_shape = match product {
                Product::Matrix if x_length == y_rows => (1, y_rows),
                Product::Matrix if y_rows == 1 => (x_length, 1),
                Product::Cross if x_length == y_rows => (y_rows, 1),
                Product::TransposedCross if x_length == y_cols => (1, y_cols),
                Product::TransposedCross if y_cols == 1 => (x_length, 1),
                _ => (0, 0),
            };
            (x_shape, (y_rows, y_cols))
        }
        (Some((x_rows, x_cols)), None) => {
            let y_shape = match product {
                Product::Matrix if y_length == x_cols => (x_cols, 1),
                Product::Matrix if x_cols == 1 => (1, y_length),
                Product::Cross if y_length == x_rows => (x_rows, 1),
                Product::Cross if x_rows == 1 => (1, y_length),
                Product::TransposedCross if x_rows == 1 => (1, y_length),
                Product::TransposedCross => (y_length, 1),
                _ => (0, 0),
            };
            ((x_rows, x_cols), y_shape)
        }
    };
    let conformable = match product {
        Product::Matrix => x_cols == y_rows,
        Product::Cross => x_rows == y_rows,
        Product::TransposedCross => x_cols == y_cols,
    };
    if !conformable {
        return Err(report("non-conformable arguments"));
    }
    let mode = if x.kind() == SexpType::Complex || y.kind() == SexpType::Complex {
        SexpType::Complex
    } else {
        SexpType::Real
    };
    let x_values = coerce_vector(x, mode)?;
    let y_values = if symmetric {
        x_values
    } else {
        coerce_vector(y, mode)?
    };
    let shape = Shape {
        x_rows,
        x_cols,
        y_rows,
        y_cols,
    };
    let (result_rows, result_cols) = match product {
        Product::Matrix => (x_rows, y_cols),
        Product::Cross => (x_cols, y_cols),
        Product::TransposedCross => (x_rows, y_rows),
    };
    let result = alloc_matrix(mode, result_rows, result_cols)?;
    let options = crate::interp().product_options;
    let internal = options.matprod == Matprod::Internal;
    let mut done = false;
    if !internal && host_blas_requested(options.host_blas) {
        let screen = match options.matprod {
            Matprod::Blas => Screen::None,
            Matprod::DefaultSimd => Screen::Sum,
            Matprod::Default | Matprod::Internal => Screen::Pairs,
        };
        done = if mode == SexpType::Complex {
            host_complex_product(
                product,
                screen,
                &shape,
                complexes(x_values),
                complexes(y_values),
                complexes_mut(result),
            )?
        } else {
            host_real_product(
                product,
                screen,
                symmetric,
                &shape,
                reals(x_values),
                reals(y_values),
                reals_mut(result),
            )?
        };
    }
    if !done {
        if mode == SexpType::Complex {
            complex_product(
                product,
                internal,
                &shape,
                complexes(x_values),
                complexes(y_values),
                complexes_mut(result),
            );
        } else {
            real_product(
                product,
                internal,
                symmetric,
                &shape,
                reals(x_values),
                reals(y_values),
                reals_mut(result),
            );
        }
    }
    product_dimnames(
        product,
        x,
        y,
        x_dims.is_some(),
        y_dims.is_some(),
        &shape,
        result,
    )?;
    Ok(result)
}

struct Shape {
    x_rows: usize,
    x_cols: usize,
    y_rows: usize,
    y_cols: usize,
}

impl Shape {
    fn dimensions(&self, product: Product) -> (usize, usize, usize) {
        match product {
            Product::Matrix => (self.x_rows, self.y_cols, self.x_cols),
            Product::Cross => (self.x_cols, self.y_cols, self.x_rows),
            Product::TransposedCross => (self.x_rows, self.y_rows, self.x_cols),
        }
    }
}

/// The real products, summing each entry's terms in the order reference BLAS does (`dgemm`,
/// `dgemv`, `dsyrk`), which is also the order of the plain loops GNU R falls back to for NaN and
/// infinity. So the result is GNU R's on its bundled reference BLAS, bit for bit, whatever BLAS
/// is installed and whatever the CPU: an optimized BLAS (OpenBLAS, MKL, Accelerate) blocks the
/// sums and picks FMA and SIMD kernels by the host CPU, which moves the last bit. Every term
/// keeps `x` on the left, as GNU R's loops do, because the left NaN's payload is the one that
/// survives, and that keeps `NA` apart from `NaN`.
fn real_product(
    product: Product,
    extended: bool,
    symmetric: bool,
    shape: &Shape,
    x: &[f64],
    y: &[f64],
    z: &mut [f64],
) {
    let Shape {
        x_rows,
        x_cols,
        y_rows,
        y_cols,
    } = *shape;
    if x_rows == 0 || x_cols == 0 || y_rows == 0 || y_cols == 0 {
        z.fill(0.0);
        return;
    }
    if extended {
        let terms = shape.dimensions(product).2;
        long_double_product(
            product,
            shape,
            x,
            y,
            z,
            vec![0.0; terms],
            |products, term, left, right| products[term] = left * right,
            |products| long_double::add_all(LongDouble::ZERO, products).to_f64(),
        );
        return;
    }
    match product {
        // A single row makes each entry one dot product, summed in the order `dgemm` uses.
        Product::Matrix if x_rows == 1 => {
            for (col, entry) in z.iter_mut().enumerate() {
                let y_col = &y[col * y_rows..][..y_rows];
                let mut sum = 0.0;
                for (&value, &scale) in x.iter().zip(y_col) {
                    sum += value * scale;
                }
                *entry = sum;
            }
        }
        // `dgemm("N", "N")` adds whole columns, `z[, col] += x[, inner] * y[inner, col]`, which
        // keeps each entry's order and lets the inner loop vectorize. Four result columns share
        // each pass over `x`, so a large `x` streams from memory a quarter as often; every entry
        // still sums over `inner` in ascending order, as `dgemm` does.
        Product::Matrix => {
            let done = z.len() / (4 * x_rows) * 4;
            let mut blocks = z.chunks_exact_mut(4 * x_rows);
            for (block, z_block) in (&mut blocks).enumerate() {
                z_block.fill(0.0);
                let (z0, rest) = z_block.split_at_mut(x_rows);
                let (z1, rest) = rest.split_at_mut(x_rows);
                let (z2, z3) = rest.split_at_mut(x_rows);
                let (z0, z1, z2, z3) = (
                    &mut z0[..x_rows],
                    &mut z1[..x_rows],
                    &mut z2[..x_rows],
                    &mut z3[..x_rows],
                );
                let col = 4 * block;
                for (inner, x_col) in x.chunks_exact(x_rows).enumerate() {
                    let x_col = &x_col[..x_rows];
                    let s0 = y[inner + col * y_rows];
                    let s1 = y[inner + (col + 1) * y_rows];
                    let s2 = y[inner + (col + 2) * y_rows];
                    let s3 = y[inner + (col + 3) * y_rows];
                    for row in 0..x_rows {
                        let value = x_col[row];
                        z0[row] += value * s0;
                        z1[row] += value * s1;
                        z2[row] += value * s2;
                        z3[row] += value * s3;
                    }
                }
            }
            for (offset, z_col) in blocks.into_remainder().chunks_exact_mut(x_rows).enumerate() {
                z_col.fill(0.0);
                let col = done + offset;
                for (inner, x_col) in x.chunks_exact(x_rows).enumerate() {
                    let scale = y[inner + col * y_rows];
                    for (entry, &value) in z_col.iter_mut().zip(x_col) {
                        *entry += value * scale;
                    }
                }
            }
        }
        // `dgemm("T", "N")` and `dsyrk("U", "T")` take a dot product per entry; `dsyrk` fills
        // the upper triangle, mirrored below.
        Product::Cross => {
            for col in 0..y_cols {
                let y_col = &y[col * y_rows..][..y_rows];
                let rows = if symmetric { col + 1 } else { x_cols };
                for row in 0..rows {
                    let x_col = &x[row * x_rows..][..x_rows];
                    let mut sum = 0.0;
                    for (&left, &right) in x_col.iter().zip(y_col) {
                        sum += left * right;
                    }
                    z[row + col * x_cols] = sum;
                }
            }
            if symmetric {
                mirror_upper(z, x_cols);
            }
        }
        // `dgemm("N", "T")` and `dsyrk("U", "N")` add whole columns,
        // `z[, col] += x[, inner] * y[col, inner]`.
        Product::TransposedCross => {
            for (col, z_col) in z.chunks_exact_mut(x_rows).enumerate() {
                let rows = if symmetric { col + 1 } else { x_rows };
                let z_col = &mut z_col[..rows];
                z_col.fill(0.0);
                for (inner, x_col) in x.chunks_exact(x_rows).enumerate() {
                    let scale = y[col + inner * y_rows];
                    for (entry, &value) in z_col.iter_mut().zip(x_col) {
                        *entry += value * scale;
                    }
                }
            }
            if symmetric {
                mirror_upper(z, x_rows);
            }
        }
    }
}

/// GNU R's `internal` loops: every entry is a long double total of the double (or C99 complex)
/// products of its terms, in index order, rounded once to double. Each product is rounded to
/// double first, as the SSE multiplication GNU R compiles to does.
#[allow(clippy::too_many_arguments)]
fn long_double_product<T: Copy, S>(
    product: Product,
    shape: &Shape,
    x: &[T],
    y: &[T],
    z: &mut [T],
    mut scratch: S,
    mut store: impl FnMut(&mut S, usize, T, T),
    mut finish: impl FnMut(&S) -> T,
) {
    let (rows, cols, terms) = shape.dimensions(product);
    for col in 0..cols {
        for row in 0..rows {
            let (x_start, x_step, y_start, y_step) = match product {
                Product::Matrix => (row, shape.x_rows, col * shape.y_rows, 1),
                Product::Cross => (row * shape.x_rows, 1, col * shape.y_rows, 1),
                Product::TransposedCross => (row, shape.x_rows, col, shape.y_rows),
            };
            for term in 0..terms {
                store(
                    &mut scratch,
                    term,
                    x[x_start + term * x_step],
                    y[y_start + term * y_step],
                );
            }
            z[row + col * rows] = finish(&scratch);
        }
    }
}

/// The host BLAS, opted into with `options(ry.blas = "host")` or `RY_BLAS=host`: the products
/// then call the installed `dgemm`, `dgemv`, `dsyrk` and `zgemm` exactly as GNU R's `matprod`,
/// `crossprod` and `tcrossprod` do, so the bits are those of whatever BLAS GNU R links on this
/// machine (OpenBLAS differs from the reference BLAS in the last bit). The option wins over the
/// variable.
fn host_blas_requested(option: Option<bool>) -> bool {
    static FROM_ENVIRONMENT: OnceLock<bool> = OnceLock::new();
    match option {
        Some(host) => host,
        None => *FROM_ENVIRONMENT
            .get_or_init(|| std::env::var("RY_BLAS").is_ok_and(|choice| choice == "host")),
    }
}

/// The product settings from `options(matprod =)` and `options(ry.blas =)`. A `ry.blas` that
/// is not set leaves the choice to the `RY_BLAS` variable.
#[derive(Clone, Copy, Default)]
pub struct ProductOptions {
    matprod: Matprod,
    host_blas: Option<bool>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Matprod {
    #[default]
    Default,
    Internal,
    Blas,
    DefaultSimd,
}

/// Records a new value of option `name` (`matprod` or `ry.blas`), which `options()` has
/// already validated; `NULL` restores the default.
pub(crate) fn set_product_option(options: &mut ProductOptions, name: &[u8], choice: Option<&str>) {
    if name == b"matprod" {
        options.matprod = match choice {
            Some("internal") => Matprod::Internal,
            Some("blas") => Matprod::Blas,
            Some("default.simd") => Matprod::DefaultSimd,
            _ => Matprod::Default,
        };
    } else {
        options.host_blas = choice.map(|choice| choice == "host");
    }
}

/// How GNU R decides, per `options(matprod =)`, whether an operand may hold a NaN or an infinity
/// and so must not reach the BLAS (PR#4582): `default` tests pairs of entries, `default.simd`
/// tests their sum, and `blas` does not test.
#[derive(Clone, Copy)]
enum Screen {
    None,
    Pairs,
    Sum,
}

/// `mayHaveNaNOrInf`, `mayHaveNaNOrInf_simd`, and their complex counterparts, including the
/// false alarm when two finite entries sum to infinity.
fn may_have_non_finite<T: Element>(screen: Screen, values: &[T]) -> bool {
    match screen {
        Screen::None => false,
        Screen::Pairs => {
            let (head, pairs) = values.split_at(values.len() & 1);
            head.iter().any(|&value| !value.is_finite())
                || pairs
                    .chunks_exact(2)
                    .any(|pair| !pair[0].pair_sum_finite(pair[1]))
        }
        Screen::Sum => !values
            .iter()
            .fold(0.0, |sum, &value| value.add_to_sum(sum))
            .is_finite(),
    }
}

/// The real products through the host BLAS, with GNU R's choice of routine. Returns `false`
/// when the operands fail the NaN screen, which GNU R answers with its plain loops, and those
/// are the reference kernels.
fn host_real_product(
    product: Product,
    screen: Screen,
    symmetric: bool,
    shape: &Shape,
    x: &[f64],
    y: &[f64],
    z: &mut [f64],
) -> R<bool> {
    let Shape {
        x_rows,
        x_cols,
        y_rows,
        y_cols,
    } = *shape;
    if x_rows == 0 || x_cols == 0 || y_rows == 0 || y_cols == 0 {
        z.fill(0.0);
        return Ok(true);
    }
    if may_have_non_finite(screen, x) || (!symmetric && may_have_non_finite(screen, y)) {
        return Ok(false);
    }
    let blas = blas()?;
    let (one, zero, unit) = (1.0, 0.0, 1);
    let (x_rows, x_cols, y_rows, y_cols) =
        (x_rows as i32, x_cols as i32, y_rows as i32, y_cols as i32);
    let (none, transposed, upper) = (c"N".as_ptr(), c"T".as_ptr(), c"U".as_ptr());
    let (x_placed, y_placed) = (PlacedInput::vector(x), PlacedInput::vector(y));
    let mut result = Placed::vector(&mut *z);
    let (x, y, z_pointer) = (x_placed.as_ptr(), y_placed.as_ptr(), result.as_mut_ptr());
    // SAFETY: every call reads the operands and writes the result within the extents GNU R
    // passes for the same product, and the result has that many entries.
    unsafe {
        match product {
            Product::Matrix if y_cols == 1 => (blas.dgemv)(
                none, &x_rows, &x_cols, &one, x, &x_rows, y, &unit, &zero, z_pointer, &unit, 1,
            ),
            Product::Matrix if x_rows == 1 => (blas.dgemv)(
                transposed, &y_rows, &y_cols, &one, y, &y_rows, x, &unit, &zero, z_pointer, &unit,
                1,
            ),
            Product::Matrix => (blas.dgemm)(
                none, none, &x_rows, &y_cols, &x_cols, &one, x, &x_rows, y, &y_rows, &zero,
                z_pointer, &x_rows, 1, 1,
            ),
            Product::Cross if symmetric => (blas.dsyrk)(
                upper, transposed, &x_cols, &x_rows, &one, x, &x_rows, &zero, z_pointer, &x_cols,
                1, 1,
            ),
            Product::Cross if y_cols == 1 => (blas.dgemv)(
                transposed, &x_rows, &x_cols, &one, x, &x_rows, y, &unit, &zero, z_pointer, &unit,
                1,
            ),
            Product::Cross if x_cols == 1 => (blas.dgemv)(
                transposed, &y_rows, &y_cols, &one, y, &y_rows, x, &unit, &zero, z_pointer, &unit,
                1,
            ),
            Product::Cross => (blas.dgemm)(
                transposed, none, &x_cols, &y_cols, &x_rows, &one, x, &x_rows, y, &y_rows, &zero,
                z_pointer, &x_cols, 1, 1,
            ),
            Product::TransposedCross if symmetric => (blas.dsyrk)(
                upper, none, &x_rows, &x_cols, &one, x, &x_rows, &zero, z_pointer, &x_rows, 1, 1,
            ),
            Product::TransposedCross if y_rows == 1 => (blas.dgemv)(
                none, &x_rows, &x_cols, &one, x, &x_rows, y, &unit, &zero, z_pointer, &unit, 1,
            ),
            Product::TransposedCross if x_rows == 1 => (blas.dgemv)(
                none, &y_rows, &y_cols, &one, y, &y_rows, x, &unit, &zero, z_pointer, &unit, 1,
            ),
            Product::TransposedCross => (blas.dgemm)(
                none, transposed, &x_rows, &y_rows, &x_cols, &one, x, &x_rows, y, &y_rows, &zero,
                z_pointer, &x_rows, 1, 1,
            ),
        }
    }
    drop(result);
    if symmetric {
        match product {
            Product::Cross => mirror_upper(z, x_cols as usize),
            Product::TransposedCross => mirror_upper(z, x_rows as usize),
            Product::Matrix => {}
        }
    }
    Ok(true)
}

/// The complex products through the host `zgemm`, as `host_real_product`.
fn host_complex_product(
    product: Product,
    screen: Screen,
    shape: &Shape,
    x: &[Rcomplex],
    y: &[Rcomplex],
    z: &mut [Rcomplex],
) -> R<bool> {
    let Shape {
        x_rows,
        x_cols,
        y_rows,
        y_cols,
    } = *shape;
    if x_rows == 0 || x_cols == 0 || y_rows == 0 || y_cols == 0 {
        z.fill(Rcomplex { r: 0.0, i: 0.0 });
        return Ok(true);
    }
    if may_have_non_finite(screen, x) || may_have_non_finite(screen, y) {
        return Ok(false);
    }
    let blas = blas()?;
    let one = Rcomplex { r: 1.0, i: 0.0 };
    let zero = Rcomplex { r: 0.0, i: 0.0 };
    let (x_rows, x_cols, y_rows, y_cols) =
        (x_rows as i32, x_cols as i32, y_rows as i32, y_cols as i32);
    let (none, transposed) = (c"N".as_ptr(), c"T".as_ptr());
    let (x_placed, y_placed) = (PlacedInput::vector(x), PlacedInput::vector(y));
    let mut result = Placed::vector(z);
    let (x, y, z) = (x_placed.as_ptr(), y_placed.as_ptr(), result.as_mut_ptr());
    // SAFETY: as for `host_real_product`.
    unsafe {
        match product {
            Product::Matrix => (blas.zgemm)(
                none, none, &x_rows, &y_cols, &x_cols, &one, x, &x_rows, y, &y_rows, &zero, z,
                &x_rows, 1, 1,
            ),
            Product::Cross => (blas.zgemm)(
                transposed, none, &x_cols, &y_cols, &x_rows, &one, x, &x_rows, y, &y_rows, &zero,
                z, &x_cols, 1, 1,
            ),
            Product::TransposedCross => (blas.zgemm)(
                none, transposed, &x_rows, &y_rows, &x_cols, &one, x, &x_rows, y, &y_rows, &zero,
                z, &x_rows, 1, 1,
            ),
        }
    }
    Ok(true)
}

/// The complex products, in reference `zgemm`'s order for the same reasons as `real_product`.
/// GNU R calls `zgemm` unless an operand holds a NaN or an infinity, and `zgemm` multiplies with
/// Fortran's plain formula, which overflows to NaN where C99's product, the one GNU R's fallback
/// loop uses, recovers an infinity. `zgemm`'s scaling by `alpha = 1` cannot change a bit,
/// because the sums start at positive zero and so never hold a negative zero.
fn complex_product(
    product: Product,
    extended: bool,
    shape: &Shape,
    x: &[Rcomplex],
    y: &[Rcomplex],
    z: &mut [Rcomplex],
) {
    let Shape {
        x_rows,
        x_cols,
        y_rows,
        y_cols,
    } = *shape;
    let zero = Rcomplex { r: 0.0, i: 0.0 };
    if x_rows == 0 || x_cols == 0 || y_rows == 0 || y_cols == 0 {
        z.fill(zero);
        return;
    }
    if extended {
        let terms = shape.dimensions(product).2;
        long_double_product(
            product,
            shape,
            x,
            y,
            z,
            (vec![0.0; terms], vec![0.0; terms]),
            |(real_terms, imag_terms), term, left, right| {
                let term_product = arith::complex_multiply(left, right);
                real_terms[term] = term_product.r;
                imag_terms[term] = term_product.i;
            },
            |(real_terms, imag_terms)| Rcomplex {
                r: long_double::add_all(LongDouble::ZERO, real_terms).to_f64(),
                i: long_double::add_all(LongDouble::ZERO, imag_terms).to_f64(),
            },
        );
        return;
    }
    let finite = |values: &[Rcomplex]| values.iter().all(|value| value.is_finite());
    // C99 Annex G complex multiplication (`arith::complex_multiply`) recovers infinite products
    // where Fortran's plain formula overflows to NaN and preserves `NA` payloads deterministically.
    let multiply = if finite(x) && finite(y) {
        fortran_multiply
    } else {
        arith::complex_multiply
    };
    // Keep the accumulator's NaN payload on the left so `NA + NaN` stays `NA`, as GNU R's loops do.
    let add = |sum: &mut Rcomplex, term: Rcomplex| {
        sum.r = arith::add(sum.r, term.r);
        sum.i = arith::add(sum.i, term.i);
    };
    match product {
        Product::Matrix | Product::TransposedCross => {
            for (col, z_col) in z.chunks_exact_mut(x_rows).enumerate() {
                z_col.fill(zero);
                for (inner, x_col) in x.chunks_exact(x_rows).enumerate() {
                    let scale = if product == Product::Matrix {
                        y[inner + col * y_rows]
                    } else {
                        y[col + inner * y_rows]
                    };
                    for (entry, &value) in z_col.iter_mut().zip(x_col) {
                        add(entry, multiply(value, scale));
                    }
                }
            }
        }
        Product::Cross => {
            for col in 0..y_cols {
                let y_col = &y[col * y_rows..][..y_rows];
                for row in 0..x_cols {
                    let x_col = &x[row * x_rows..][..x_rows];
                    let mut sum = zero;
                    for (&left, &right) in x_col.iter().zip(y_col) {
                        add(&mut sum, multiply(left, right));
                    }
                    z[row + col * x_cols] = sum;
                }
            }
        }
    }
}

/// The product gfortran compiles for `COMPLEX*16` under Fortran's rules, with no NaN recovery.
fn fortran_multiply(left: Rcomplex, right: Rcomplex) -> Rcomplex {
    Rcomplex {
        r: left.r * right.r - left.i * right.i,
        i: left.r * right.i + left.i * right.r,
    }
}

/// Copies a square matrix's upper triangle to its lower one.
fn mirror_upper(z: &mut [f64], size: usize) {
    for col in 0..size {
        for row in col + 1..size {
            z[row + col * size] = z[col + row * size];
        }
    }
}

/// The result's dimnames, from the operands' as GNU R picks them: a vector operand contributes
/// no names, except that `%*%` keeps a row vector's or column vector's dimnames when it is used
/// as such.
unsafe fn product_dimnames(
    product: Product,
    x: Sexp,
    y: Sexp,
    x_is_matrix: bool,
    y_is_matrix: bool,
    shape: &Shape,
    result: Sexp,
) -> R<()> {
    let x_dimnames = get_attr(x, symbols().dimnames);
    let y_dimnames = get_attr(y, symbols().dimnames);
    if x_dimnames == nil() && y_dimnames == nil() {
        return Ok(());
    }
    let pick = |dimnames: Sexp, index: usize| -> (Sexp, Option<Sexp>) {
        let names = values::names(dimnames);
        let label = (names != nil()).then(|| names.element(index));
        (list_or_nil(dimnames, index), label)
    };
    let x_index = match product {
        Product::Matrix if x_is_matrix || shape.x_cols == 1 => Some(0),
        Product::Cross if x_is_matrix => Some(1),
        Product::TransposedCross if x_is_matrix => Some(0),
        _ => None,
    };
    let y_index = match product {
        Product::Matrix | Product::Cross if y_is_matrix => Some(1),
        Product::Matrix | Product::Cross if shape.y_rows == 1 => Some(0),
        Product::TransposedCross if y_is_matrix => Some(0),
        _ => None,
    };
    let (rows, row_label) = match x_index.filter(|_| x_dimnames != nil()) {
        Some(index) => pick(x_dimnames, index),
        None => (nil(), None),
    };
    let (cols, col_label) = match y_index.filter(|_| y_dimnames != nil()) {
        Some(index) => pick(y_dimnames, index),
        None => (nil(), None),
    };
    if rows == nil() && cols == nil() {
        return Ok(());
    }
    let dimnames = values::list_vector(&[rows, cols])?;
    if row_label.is_some() || col_label.is_some() {
        let labels = alloc(SexpType::String, 2)?;
        for (index, label) in [row_label, col_label].into_iter().enumerate() {
            values::set_elt(labels, index, label.unwrap_or_else(values::blank_string));
        }
        values::set_attr(dimnames, symbols().names, labels)?;
    }
    values::set_attr(result, symbols().dimnames, dimnames)
}

// Linear systems and decompositions.

/// `solve(a, b)` through `dgesv` or `zgesv`, with the condition check `tol` asks for.
unsafe fn la_solve<T: LapackScalar>(call: &Call<'_>) -> R<Sexp> {
    let lapack = lapack()?;
    let ops = T::ops(&lapack);
    let (a, b, tol) = (
        call.arg(0),
        call.arg(1),
        values::as_real_scalar_warning(call.arg(2))?,
    );
    if (T::KIND == SexpType::Real && !values::is_numeric_type(a.kind())) || matrix_dims(a).is_none()
    {
        return Err(error(format!("'a' must be a {} matrix", T::TYPE_NAME)));
    }
    let n = square_for_solve(a)?;
    let (result, columns) = solve_right_hand_side(a, b, n, T::KIND)?;
    let b_values = coerce_vector(b, T::KIND)?;
    T::slice_mut(result).copy_from_slice(&T::slice(b_values)[..n * columns]);
    // GNU R factors an `R_alloc` copy of a native `a`, and a coerced `a` in place.
    let a_native = a.kind() == T::KIND;
    let mut factors = placed_copy::<T>(a, false)?;
    let mut pivots = vec![0i32; n];
    let (order, rhs) = (n as i32, columns as i32);
    let mut info = 0;
    {
        let mut solution = Placed::vector(T::slice_mut(result));
        (ops.gesv)(
            &order,
            &rhs,
            factors.as_mut_ptr(),
            &order,
            pivots.as_mut_ptr(),
            solution.as_mut_ptr(),
            &order,
            &mut info,
        );
    }
    if info < 0 {
        return Err(error(format!(
            "argument {} of Lapack routine {}gesv had invalid value",
            -info,
            T::PREFIX
        )));
    }
    if info > 0 {
        return Err(error(if T::KIND == SexpType::Real {
            format!(
                "Lapack routine {}gesv: system is exactly singular: U[{info},{info}] = 0",
                T::PREFIX
            )
        } else {
            format!(
                "Lapack routine {}gesv: system is exactly singular",
                T::PREFIX
            )
        }));
    }
    if tol > 0.0 {
        // GNU R takes the norm of its working copy, which for a coerced `a` (an integer or
        // logical real `a`, or any coerced complex `a`) is the copy `dgesv`/`zgesv` has just
        // factored: a coerced `a` is normed after factoring.
        let original = a_native.then(|| PlacedInput::vector(T::slice(a)));
        let anorm = (ops.lange)(
            c"1".as_ptr(),
            &order,
            &order,
            original.as_deref().unwrap_or(&factors).as_ptr(),
            &order,
            std::ptr::null_mut(),
            1,
        );
        let real_work_len = if T::KIND == SexpType::Real {
            4 * n
        } else {
            2 * n
        };
        let mut real_work = Placed::<f64>::zeroed(real_work_len, Allocation::Scratch);
        let (rcond, _) = T::gecon(
            &lapack,
            c"1".as_ptr(),
            n,
            &factors,
            anorm,
            &mut real_work,
            &mut pivots,
            2 * n,
        );
        // The estimate for a matrix with an infinite entry is zero and says nothing.
        let entries = original.as_deref().unwrap_or(&factors);
        if rcond < tol && entries.iter().all(|&entry| Element::is_finite(entry)) {
            return Err(error(format!(
                "system is computationally singular: reciprocal condition number = {}",
                format_g(rcond)
            )));
        }
    }
    Ok(result)
}

unsafe fn square_for_solve(a: Sexp) -> R<usize> {
    let (rows, cols) = matrix_dims(a).unwrap_or((0, 0));
    if rows == 0 {
        return Err(error("'a' is 0-diml"));
    }
    if cols != rows {
        return Err(error(format!("'a' ({rows} x {cols}) must be square")));
    }
    Ok(rows)
}

/// The result `solve` fills: shaped like `b`, named by `a`'s column names and `b`'s.
unsafe fn solve_right_hand_side(a: Sexp, b: Sexp, n: usize, kind: SexpType) -> R<(Sexp, usize)> {
    let a_dimnames = get_attr(a, symbols().dimnames);
    if let Some((b_rows, columns)) = matrix_dims(b) {
        if columns == 0 {
            return Err(error("no right-hand side in 'b'"));
        }
        if b_rows != n {
            return Err(error(format!(
                "'b' ({b_rows} x {columns}) must be compatible with 'a' ({n} x {n})"
            )));
        }
        let result = alloc_matrix(kind, n, columns)?;
        let b_dimnames = get_attr(b, symbols().dimnames);
        if a_dimnames != nil() || b_dimnames != nil() {
            let rows = list_or_nil(a_dimnames, 1);
            let cols = list_or_nil(b_dimnames, 1);
            if rows != nil() || cols != nil() {
                let dimnames = values::list_vector(&[rows, cols])?;
                values::set_attr(result, symbols().dimnames, dimnames)?;
            }
        }
        return Ok((result, columns));
    }
    if kind == SexpType::Real && !values::is_numeric_type(b.kind()) {
        return Err(error("'b' must be a numeric matrix"));
    }
    if length(b) != n {
        return Err(error(format!(
            "'b' ({} x 1) must be compatible with 'a' ({n} x {n})",
            length(b)
        )));
    }
    let result = alloc(kind, n)?;
    let names = list_or_nil(a_dimnames, 1);
    if names != nil() {
        values::set_attr(result, symbols().names, names)?;
    }
    Ok((result, 1))
}

/// `chol(x, pivot, tol)`: `dpotrf`, or `dpstrf` with pivoting.
unsafe fn la_chol(call: &Call<'_>) -> R<Sexp> {
    let lapack = lapack()?;
    let (a, pivot, tol) = (call.arg(0), call.arg(1), call.arg(2));
    let Some((rows, cols)) = matrix_dims(a) else {
        return Err(error("'a' must be a numeric matrix"));
    };
    let result = fresh_copy(a, SexpType::Real)?;
    if rows != cols {
        return Err(error("'a' must be a square matrix"));
    }
    if rows == 0 {
        return Err(error("'a' must have dims > 0"));
    }
    let n = rows;
    let mut values_out = Placed::vector(reals_mut(result));
    for col in 0..n {
        for row in col + 1..n {
            values_out[row + n * col] = 0.0;
        }
    }
    let pivoting = values::as_integer_scalar(pivot);
    if pivoting != 0 && pivoting != 1 {
        return Err(error("invalid 'pivot' value"));
    }
    let order = n as i32;
    let mut info = 0;
    if pivoting == 0 {
        (lapack.dpotrf)(
            c"U".as_ptr(),
            &order,
            values_out.as_mut_ptr(),
            &order,
            &mut info,
            1,
        );
        if info > 0 {
            return Err(error(format!(
                "the leading minor of order {info} is not positive"
            )));
        }
        if info < 0 {
            return Err(error(format!(
                "argument {} of Lapack routine dpotrf had invalid value",
                -info
            )));
        }
        return Ok(result);
    }
    let tol = values::as_real_scalar(tol);
    let mut work = Placed::zeroed(2 * n, Allocation::Scratch);
    let pivots = alloc(SexpType::Integer, n)?;
    let mut rank = 0;
    (lapack.dpstrf)(
        c"U".as_ptr(),
        &order,
        values_out.as_mut_ptr(),
        &order,
        ints_mut(pivots).as_mut_ptr(),
        &mut rank,
        &tol,
        work.as_mut_ptr(),
        &mut info,
        1,
    );
    if info > 0 {
        conditions::warning("the matrix is either rank-deficient or not positive definite")?;
    } else if info < 0 {
        return Err(error(format!(
            "argument {} of Lapack routine dpstrf had invalid value",
            -info
        )));
    }
    values::set_attr(result, values::install("pivot")?, pivots)?;
    values::set_attr(
        result,
        values::install("rank")?,
        values::scalar_integer(rank)?,
    )?;
    permute_column_names(result, ints(pivots))?;
    Ok(result)
}

/// `chol2inv(x, size)`: the inverse from the Cholesky factor in `x`'s leading `size` columns.
unsafe fn la_chol2inv(call: &Call<'_>) -> R<Sexp> {
    let lapack = lapack()?;
    let (a, size) = (call.arg(0), values::as_integer_scalar_warning(call.arg(1))?);
    if values::is_na_int(size) || size < 1 {
        return Err(error("'size' argument must be a positive integer"));
    }
    let size = size as usize;
    let (rows, cols) = match matrix_dims(a) {
        Some(shape) => shape,
        None if a.kind() == SexpType::Real => (length(a), 1),
        None => return Err(error("'a' must be a numeric matrix")),
    };
    if size > cols {
        return Err(error(format!("'size' cannot exceed ncol(x) = {cols}")));
    }
    if size > rows {
        return Err(error(format!("'size' cannot exceed nrow(x) = {rows}")));
    }
    let source = coerce_vector(a, SexpType::Real)?;
    let result = alloc_matrix(SexpType::Real, size, size)?;
    let (input, mut output) = (reals(source), Placed::vector(reals_mut(result)));
    output.fill(0.0);
    for col in 0..size {
        for row in 0..=col {
            output[row + col * size] = input[row + col * rows];
        }
    }
    let order = size as i32;
    let mut info = 0;
    (lapack.dpotri)(
        c"U".as_ptr(),
        &order,
        output.as_mut_ptr(),
        &order,
        &mut info,
        1,
    );
    if info > 0 {
        return Err(error(format!(
            "element ({info}, {info}) is zero, so the inverse cannot be computed"
        )));
    }
    if info < 0 {
        return Err(error(format!(
            "argument {} of Lapack routine dpotri had invalid value",
            -info
        )));
    }
    mirror_upper(&mut output, size);
    Ok(result)
}

/// `qr(x, LAPACK = TRUE)`: `dgeqp3` or `zgeqp3`, whose pivoting is full column pivoting.
unsafe fn la_qr<T: LapackScalar>(call: &Call<'_>) -> R<Sexp> {
    let lapack = lapack()?;
    let a = call.arg(0);
    let Some((rows, cols)) = matrix_dims(a) else {
        return Err(error(format!("'a' must be a {} matrix", T::TYPE_NAME)));
    };
    let result = fresh_copy(a, T::KIND)?;
    let pivots = alloc(SexpType::Integer, cols)?;
    ints_mut(pivots).fill(0);
    let tau = alloc(T::KIND, rows.min(cols))?;
    let mut real_work = (T::KIND == SexpType::Complex)
        .then(|| Placed::<f64>::zeroed(2 * cols, Allocation::Scratch));
    let shape = (rows as i32, cols as i32);
    {
        let mut factor = Placed::vector(T::slice_mut(result));
        let mut scalars = Placed::vector(T::slice_mut(tau));
        let pivots_out = ints_mut(pivots);
        let real_work_slice = real_work.as_deref_mut().unwrap_or(&mut []);
        let routine = format!("{}geqp3", T::PREFIX);
        with_workspace::<T>(&routine, true, |work, lwork| {
            T::geqp3(
                &lapack,
                shape,
                &mut factor,
                pivots_out,
                &mut scalars,
                work,
                lwork,
                real_work_slice,
            )
        })?;
    }
    permute_column_names(result, ints(pivots))?;
    qr_list(result, rows.min(cols), tau, pivots)
}

unsafe fn qr_list(qr: Sexp, rank: usize, tau: Sexp, pivots: Sexp) -> R<Sexp> {
    values::named_list(&[
        ("qr", qr),
        ("rank", values::scalar_integer(rank as i32)?),
        ("qraux", tau),
        ("pivot", pivots),
    ])
}

/// The pieces of a LAPACK `qr` object the coefficient and `Q` products read: the compact
/// factor, its row count, and the Householder scalars.
struct LapackQr {
    qr: Sexp,
    rows: usize,
    tau: Sexp,
}

unsafe fn lapack_qr(qr_object: Sexp, kind: SexpType, right_rows: usize) -> R<LapackQr> {
    if qr_object.kind() != SexpType::List || length(qr_object) < 3 {
        return Err(error("invalid 'qr' argument"));
    }
    let qr = qr_object.element(0);
    let tau = qr_object.element(2);
    let Some((rows, cols)) = matrix_dims(qr).filter(|_| qr.kind() == kind && tau.kind() == kind)
    else {
        return Err(error("invalid 'qr' argument"));
    };
    if rows != right_rows {
        return Err(error(format!(
            "right-hand side should have {rows} not {right_rows} rows"
        )));
    }
    if length(tau) > rows.min(cols) {
        return Err(error("invalid 'qr' argument"));
    }
    Ok(LapackQr { qr, rows, tau })
}

/// `qr.coef` for a LAPACK decomposition: `Q'y` by `dormqr`/`zunmqr`, then the triangular solve.
unsafe fn qr_coef<T: LapackScalar>(call: &Call<'_>) -> R<Sexp> {
    let lapack = lapack()?;
    let (qr_object, b) = (call.arg(0), call.arg(1));
    let Some((rows, rhs_count)) = matrix_dims(b) else {
        return Err(error(format!("'b' must be a {} matrix", T::TYPE_NAME)));
    };
    let result = fresh_copy(b, T::KIND)?;
    let factor = lapack_qr(qr_object, T::KIND, rows)?;
    let k = length(factor.tau) as i32;
    let (n, rhs) = (factor.rows as i32, rhs_count as i32);
    multiply_by_q::<T>(&lapack, &factor, result, T::ADJOINT, n, rhs, k)?;
    let mut info = 0;
    {
        let factor_values = PlacedInput::vector(T::slice(factor.qr));
        let mut solution = Placed::vector(T::slice_mut(result));
        (T::ops(&lapack).trtrs)(
            c"U".as_ptr(),
            c"N".as_ptr(),
            c"N".as_ptr(),
            &k,
            &rhs,
            factor_values.as_ptr(),
            &n,
            solution.as_mut_ptr(),
            &n,
            &mut info,
            1,
            1,
            1,
        );
    }
    lapack_status(info != 0, info, &format!("{}trtrs", T::PREFIX))?;
    Ok(result)
}

/// `qr.qy` and `qr.qty` for a LAPACK decomposition.
unsafe fn qr_qy<T: LapackScalar>(call: &Call<'_>) -> R<Sexp> {
    let lapack = lapack()?;
    let (qr_object, b, transpose) = (call.arg(0), call.arg(1), call.arg(2));
    // Unlike `qr_coef_cmplx`, GNU R does not coerce a real `b` here.
    let Some((rows, rhs_count)) =
        matrix_dims(b).filter(|_| T::KIND == SexpType::Real || b.kind() == SexpType::Complex)
    else {
        return Err(error(format!("'b' must be a {} matrix", T::TYPE_NAME)));
    };
    let transpose = transpose_flag(transpose)?;
    let result = fresh_copy(b, T::KIND)?;
    let factor = lapack_qr(qr_object, T::KIND, rows)?;
    let k = length(factor.tau) as i32;
    let trans = if transpose { T::ADJOINT } else { c"N" };
    multiply_by_q::<T>(
        &lapack,
        &factor,
        result,
        trans,
        factor.rows as i32,
        rhs_count as i32,
        k,
    )?;
    Ok(result)
}

unsafe fn transpose_flag(transpose: Sexp) -> R<bool> {
    match values::as_logical_scalar(transpose) {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(error("invalid 'trans' argument")),
    }
}

unsafe fn multiply_by_q<T: LapackScalar>(
    lapack: &Lapack,
    factor: &LapackQr,
    target: Sexp,
    trans: &CStr,
    n: i32,
    rhs: i32,
    k: i32,
) -> R<()> {
    let factor_values = PlacedInput::vector(T::slice(factor.qr));
    let scalars = PlacedInput::vector(T::slice(factor.tau));
    let mut product = Placed::vector(T::slice_mut(target));
    let ormqr = T::ops(lapack).ormqr;
    with_workspace::<T>(T::ORMQR_NAME, false, |work, lwork| {
        let mut info = 0;
        // SAFETY: `factor_values`, `scalars`, `product` and `work` hold the LAPACK extents.
        unsafe {
            ormqr(
                c"L".as_ptr(),
                trans.as_ptr(),
                &n,
                &rhs,
                &k,
                factor_values.as_ptr(),
                &n,
                scalars.as_ptr(),
                product.as_mut_ptr(),
                &n,
                work.as_mut_ptr(),
                &lwork,
                &mut info,
                1,
                1,
            );
        }
        info
    })
}

/// The arguments `La.svd` passes: `jobu`, `x`, and the `d`, `u` and `vt` it preallocated, whose
/// shapes tell `dgesdd`/`zgesdd` how many singular vectors to compute.
struct SvdArgs {
    job: String,
    rows: i32,
    cols: i32,
    d: Sexp,
    u: Sexp,
    vt: Sexp,
    u_rows: i32,
    vt_rows: i32,
}

unsafe fn svd_args(call: &Call<'_>, kind: SexpType) -> R<SvdArgs> {
    let job = call.arg(0);
    if job.kind() != SexpType::String || length(job) < 1 {
        return Err(error("'jobu' must be a character string"));
    }
    let job = values::char_str(job.element(0)).into_owned();
    let Some((rows, cols)) = matrix_dims(call.arg(1)) else {
        return Err(error("'x' must be a numeric or complex matrix"));
    };
    let d = fresh_copy(call.arg(2), SexpType::Real)?;
    let u = fresh_copy(call.arg(3), kind)?;
    let vt = fresh_copy(call.arg(4), kind)?;
    let (Some((u_rows, u_cols)), Some((vt_rows, vt_cols))) = (matrix_dims(u), matrix_dims(vt))
    else {
        return Err(error("'u' and 'vt' must be matrices"));
    };
    let smaller = rows.min(cols);
    let (u_need, vt_need) = match job.as_str() {
        "N" => ((1, 1), (1, 1)),
        "A" => ((rows, rows), (cols, cols)),
        "S" => ((rows, smaller), (smaller, cols)),
        _ => return Err(error(format!("invalid 'jobu' value '{job}'"))),
    };
    if length(d) < smaller
        || u_rows < u_need.0
        || u_cols < u_need.1
        || vt_rows < vt_need.0
        || vt_cols < vt_need.1
    {
        return Err(error(
            "the preallocated singular value storage is too small",
        ));
    }
    Ok(SvdArgs {
        job,
        rows: rows as i32,
        cols: cols as i32,
        d,
        u,
        vt,
        u_rows: u_rows as i32,
        vt_rows: vt_rows as i32,
    })
}

/// `La.svd(x)`: the divide-and-conquer SVD, `dgesdd` or `zgesdd`.
unsafe fn la_svd<T: LapackScalar>(call: &Call<'_>) -> R<Sexp> {
    let lapack = lapack()?;
    let args = svd_args(call, T::KIND)?;
    // GNU R decomposes an `R_alloc` copy of a double `x` (and any complex `x`), and a coerced
    // real `x` in place.
    let mut x = placed_copy::<T>(call.arg(1), T::KIND == SexpType::Complex)?;
    let smaller = args.rows.min(args.cols) as usize;
    let mut real_work = (T::KIND == SexpType::Complex).then(|| {
        let larger = args.rows.max(args.cols) as usize;
        // GNU R's size, with the 7 of LAPACK erratum 111, which sets where the buffer starts.
        let size = if args.job == "N" {
            7 * smaller
        } else {
            (5 * larger + 7).max(2 * larger + 2 * smaller + 1) * smaller
        };
        Placed::<f64>::zeroed(size, Allocation::Scratch)
    });
    let mut integer_work = vec![0i32; 8 * smaller];
    let job =
        std::ffi::CString::new(args.job.as_str()).map_err(|_| error("invalid 'jobu' value"))?;
    {
        let mut d = Placed::vector(reals_mut(args.d));
        let mut u = Placed::vector(T::slice_mut(args.u));
        let mut vt = Placed::vector(T::slice_mut(args.vt));
        let real_work_slice = real_work.as_deref_mut().unwrap_or(&mut []);
        let routine = format!("{}gesdd", T::PREFIX);
        with_workspace::<T>(&routine, false, |work, lwork| {
            T::gesdd(
                &lapack,
                job.as_ptr(),
                &args,
                (&mut x, &mut d, &mut u, &mut vt),
                (work, lwork, real_work_slice, &mut integer_work),
            )
        })?;
    }
    values::named_list(&[("d", args.d), ("u", args.u), ("vt", args.vt)])
}

unsafe fn square_order(x: Sexp, message: &str) -> R<usize> {
    match matrix_dims(x) {
        Some((rows, cols)) if rows == cols => Ok(rows),
        _ => Err(error(message)),
    }
}

unsafe fn only_values_flag(only_values: Sexp) -> R<bool> {
    match values::as_logical_scalar(only_values) {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(error("invalid 'only.values' argument")),
    }
}

/// `eigen(x, symmetric = TRUE)`: `dsyevr` on the lower triangle (eigenvalues ascending) for real
/// matrices, `zheev` on the lower triangle (eigenvalues ascending, overwriting the matrix with
/// eigenvectors) for complex ones.
unsafe fn la_rs<T: LapackScalar>(call: &Call<'_>) -> R<Sexp> {
    let lapack = lapack()?;
    let (x, only_values) = (call.arg(0), call.arg(1));
    let n = square_order(x, &format!("'x' must be a square {} matrix", T::TYPE_NAME))?;
    let only_values = only_values_flag(only_values)?;
    let eigenvalues = alloc(SexpType::Real, n)?;
    let vectors = T::symmetric_eigen(&lapack, x, n, only_values, eigenvalues)?;
    eigen_result(eigenvalues, vectors)
}

/// `eigen(x, symmetric = FALSE)`: `dgeev` or `zgeev`, right eigenvectors only. For real `x`, the
/// values are complex as soon as one has an imaginary part that is not negligible next to its
/// real part.
unsafe fn la_rg<T: LapackScalar>(call: &Call<'_>) -> R<Sexp> {
    let lapack = lapack()?;
    let (x, only_values) = (call.arg(0), call.arg(1));
    let n = square_order(x, "'x' must be a square numeric matrix")?;
    let only_values = only_values_flag(only_values)?;
    T::general_eigen(&lapack, x, n, only_values)
}

unsafe fn eigen_result(eigenvalues: Sexp, vectors: Option<Sexp>) -> R<Sexp> {
    match vectors {
        Some(vectors) => values::named_list(&[("values", eigenvalues), ("vectors", vectors)]),
        None => values::named_list(&[("values", eigenvalues)]),
    }
}

/// `dgeev` stores a complex conjugate pair of eigenvectors as two real columns, the real and
/// the imaginary part of the first.
unsafe fn unscramble(imaginary_parts: &[f64], n: usize, packed: &[f64]) -> R<Sexp> {
    let result = alloc_matrix(SexpType::Complex, n, n)?;
    let output = complexes_mut(result);
    let mut col = 0;
    while col < n {
        if imaginary_parts[col] != 0.0 && col + 1 < n {
            for row in 0..n {
                let real = packed[row + col * n];
                let imaginary = packed[row + (col + 1) * n];
                output[row + col * n] = Rcomplex {
                    r: real,
                    i: imaginary,
                };
                output[row + (col + 1) * n] = Rcomplex {
                    r: real,
                    i: -imaginary,
                };
            }
            col += 2;
        } else {
            for row in 0..n {
                output[row + col * n] = Rcomplex {
                    r: packed[row + col * n],
                    i: 0.0,
                };
            }
            col += 1;
        }
    }
    Ok(result)
}

/// `determinant(x)`: the LU factorization's diagonal, as a modulus (or its log) and a sign.
unsafe fn det_ge_real(call: &Call<'_>) -> R<Sexp> {
    let lapack = lapack()?;
    let (a, logarithm) = (call.arg(0), call.arg(1));
    let use_log = values::as_logical_scalar(logarithm);
    if matrix_dims(a).is_none() {
        return Err(error("'a' must be a numeric matrix"));
    }
    if values::is_na_int(use_log) {
        return Err(error("argument 'logarithm' must be logical"));
    }
    let use_log = use_log != 0;
    let n = square_order(a, "'a' must be a square matrix")?;
    let mut factors = Placed::copy_of(reals(coerce_vector(a, SexpType::Real)?), Allocation::Vector);
    let mut pivots = vec![0i32; n];
    let order = n as i32;
    let mut info = 0;
    (lapack.dgetrf)(
        &order,
        &order,
        factors.as_mut_ptr(),
        &order,
        pivots.as_mut_ptr(),
        &mut info,
    );
    let mut sign = 1;
    let modulus = if info < 0 {
        return Err(error(format!(
            "error code {info} from Lapack routine 'dgetrf'"
        )));
    } else if info > 0 {
        if use_log { f64::NEG_INFINITY } else { 0.0 }
    } else {
        for (index, &pivot) in pivots.iter().enumerate() {
            if pivot != index as i32 + 1 {
                sign = -sign;
            }
        }
        let diagonal = (0..n).map(|index| factors[index * (n + 1)]);
        if use_log {
            let mut modulus = 0.0;
            for entry in diagonal {
                modulus += entry.abs().ln();
                if entry < 0.0 {
                    sign = -sign;
                }
            }
            modulus
        } else {
            let mut modulus = 1.0;
            for entry in diagonal {
                modulus *= entry;
            }
            if modulus < 0.0 {
                modulus = -modulus;
                sign = -sign;
            }
            modulus
        }
    };
    let modulus = values::scalar_real(modulus)?;
    values::set_attr(
        modulus,
        values::install("logarithm")?,
        values::scalar_bool(use_log)?,
    )?;
    let result = values::named_list(&[
        ("modulus", modulus),
        ("sign", values::scalar_integer(sign)?),
    ])?;
    values::set_attr(result, symbols().class, values::scalar_string("det")?)?;
    Ok(result)
}

// Norms and condition numbers.

/// `norm(x, type)`: `dlange` or `zlange`.
unsafe fn la_lange<T: LapackScalar>(call: &Call<'_>) -> R<Sexp> {
    let lapack = lapack()?;
    let (a, norm) = (call.arg(0), call.arg(1));
    let Some((rows, cols)) = matrix_dims(a) else {
        return Err(error(format!("'A' must be a {} matrix", T::TYPE_NAME)));
    };
    if norm.kind() != SexpType::String {
        return Err(error("'type' must be a character string"));
    }
    let source = coerce_vector(a, T::KIND)?;
    let letter = norm_type(&first_text(norm), true)?;
    let (m, n) = (rows as i32, cols as i32);
    let work_len = T::lange_work_len(letter, rows);
    let mut work = Placed::zeroed(work_len, Allocation::Scratch);
    let work_pointer = if work_len > 0 {
        work.as_mut_ptr()
    } else {
        std::ptr::null_mut()
    };
    let kind = [letter as c_char, 0];
    let values_in = PlacedInput::vector(T::slice(source));
    let value = (T::ops(&lapack).lange)(
        kind.as_ptr(),
        &m,
        &n,
        values_in.as_ptr(),
        &m.max(1),
        work_pointer,
        1,
    );
    values::scalar_real(value)
}

/// `rcond(x)`: the LU factorization's reciprocal condition estimate, `dgecon` or `zgecon`.
unsafe fn la_gecon<T: LapackScalar>(call: &Call<'_>) -> R<Sexp> {
    let lapack = lapack()?;
    let ops = T::ops(&lapack);
    let (a, norm) = (call.arg(0), call.arg(1));
    let Some((rows, cols)) = matrix_dims(a) else {
        return Err(error(format!("'A' must be a {} matrix", T::TYPE_NAME)));
    };
    if norm.kind() != SexpType::String {
        return Err(error("'norm' must be a character string"));
    }
    // GNU R factors an m x n matrix but then estimates with n as the leading dimension, which
    // reads past the matrix when m < n; `La_zgecon` requires a square matrix.
    if (T::KIND == SexpType::Real && rows < cols) || (T::KIND == SexpType::Complex && rows != cols)
    {
        return Err(error("'A' must be a square matrix"));
    }
    let letter = norm_type(&first_text(norm), false)?;
    let kind = [letter as c_char, 0];
    let source = coerce_vector(a, T::KIND)?;
    let (m, n) = (rows as i32, cols as i32);
    // For complex matrices GNU R sizes this real workspace in complex elements (`4 * n`).
    let real_work_size = if T::KIND == SexpType::Real && letter == b'I' && rows > 4 * cols {
        rows
    } else {
        4 * cols.max(1)
    };
    let mut real_work = Placed::<f64>::zeroed(real_work_size.max(1), Allocation::Scratch);
    let values_in = PlacedInput::vector(T::slice(source));
    let anorm = (ops.lange)(
        kind.as_ptr(),
        &m,
        &n,
        values_in.as_ptr(),
        &m.max(1),
        real_work.as_mut_ptr(),
        1,
    );
    let matrix_alloc = if T::KIND == SexpType::Real {
        Allocation::Vector
    } else {
        Allocation::Scratch
    };
    let mut matrix = Placed::copy_of(T::slice(source), matrix_alloc);
    let mut pivots = vec![0i32; rows.max(1)];
    let mut info = 0;
    (ops.getrf)(
        &m,
        &n,
        matrix.as_mut_ptr(),
        &m.max(1),
        pivots.as_mut_ptr(),
        &mut info,
    );
    if info < 0 {
        return Err(error(format!(
            "error code {info} from Lapack routine '{}getrf()'",
            T::PREFIX
        )));
    }
    if info > 0 {
        return values::scalar_real(0.0);
    }
    let (rcond, info) = T::gecon(
        &lapack,
        kind.as_ptr(),
        cols,
        &matrix,
        anorm,
        &mut real_work,
        &mut pivots,
        4 * cols.max(1),
    );
    if info != 0 {
        return Err(error(format!(
            "error code {info} from Lapack routine '{}gecon()'",
            T::PREFIX
        )));
    }
    values::scalar_real(rcond)
}

/// `rcond(x, triangular = TRUE)`: `dtrcon` or `ztrcon` on the upper triangle (or `uplo` when
/// supplied).
unsafe fn la_trcon<T: LapackScalar, const HAS_UPLO: bool>(call: &Call<'_>) -> R<Sexp> {
    let triangle = if HAS_UPLO { uplo(call.arg(2))? } else { c"U" };
    let lapack = lapack()?;
    let (a, norm) = (call.arg(0), call.arg(1));
    if matrix_dims(a).is_none() {
        return Err(error(format!("'A' must be a {} matrix", T::TYPE_NAME)));
    }
    if norm.kind() != SexpType::String {
        return Err(error("'norm' must be a character string"));
    }
    let n = square_order(a, T::TRCON_SQUARE_ERROR)?;
    let kind = [norm_type(&first_text(norm), false)? as c_char, 0];
    let values_in = PlacedInput::vector(T::slice(coerce_vector(a, T::KIND)?));
    let order = n as i32;
    let mut work = Placed::<T>::zeroed(T::TRCON_WORK_SCALE * n.max(1), Allocation::Scratch);
    let mut aux = T::alloc_aux(n.max(1));
    let mut rcond = 0.0;
    let mut info = 0;
    (T::ops(&lapack).trcon)(
        kind.as_ptr(),
        triangle.as_ptr(),
        c"N".as_ptr(),
        &order,
        values_in.as_ptr(),
        &order.max(1),
        &mut rcond,
        work.as_mut_ptr(),
        aux.as_mut_ptr(),
        &mut info,
        1,
        1,
        1,
    );
    if info != 0 {
        return Err(error(format!(
            "error code {info} from Lapack routine '{}trcon()'",
            T::PREFIX
        )));
    }
    values::scalar_real(rcond)
}

/// The triangle `uplo` names, `"U"` or `"L"`.
unsafe fn uplo(value: Sexp) -> R<&'static CStr> {
    match values::first_string(value).as_deref() {
        Some("U") => Ok(c"U"),
        Some("L") => Ok(c"L"),
        _ => Err(error("'uplo' must be \"U\" or \"L\"")),
    }
}

/// The LAPACK norm letter `type` names: `M`, `O` (or `1`), `I`, `F` (or `E`); condition
/// estimates take only the one and infinity norms.
fn norm_type(text: &str, any_norm: bool) -> R<u8> {
    let bytes = text.as_bytes();
    if bytes.len() != 1 {
        return Err(error(format!(
            "argument type[1]='{text}' must be a character string of string length 1"
        )));
    }
    let letter = match bytes[0].to_ascii_uppercase() {
        b'1' => b'O',
        b'E' if any_norm => b'F',
        letter => letter,
    };
    let allowed: &[u8] = if any_norm { b"MOIF" } else { b"OI" };
    if !allowed.contains(&letter) {
        return Err(error(if any_norm {
            format!("argument type[1]='{text}' must be one of 'M','1','O','I','F' or 'E'")
        } else {
            format!("argument type[1]='{text}' must be one of '1','O', or 'I'")
        }));
    }
    Ok(letter)
}

// `backsolve` and the library information.

/// `backsolve(r, x, k, upper.tri, transpose)`: `dtrsm` on the leading `k` rows and columns.
unsafe fn backsolve(call: &Call<'_>) -> R<Sexp> {
    let blas = blas()?;
    let (r, x) = (call.arg(0), call.arg(1));
    let (r_rows, r_cols) = matrix_dims(r).unwrap_or((length(r), 1));
    let (x_rows, x_cols) = matrix_dims(x).unwrap_or((length(x), 1));
    let k = values::as_integer_scalar_warning(call.arg(2))?;
    if values::is_na_int(k)
        || k <= 0
        || k as usize > r_rows
        || k as usize > r_cols
        || k as usize > x_rows
    {
        return Err(error("invalid 'k' argument"));
    }
    let k = k as usize;
    let upper = values::as_logical_scalar(call.arg(3));
    if values::is_na_int(upper) {
        return Err(error("invalid 'upper.tri' argument"));
    }
    let transpose = values::as_logical_scalar(call.arg(4));
    if values::is_na_int(transpose) {
        return Err(error("invalid 'transpose' argument"));
    }
    let r_values = coerce_vector(r, SexpType::Real)?;
    let x_values = coerce_vector(x, SexpType::Real)?;
    let triangle = reals(r_values);
    for index in 0..k {
        if triangle[index * (r_rows + 1)] == 0.0 {
            return Err(error(format!(
                "singular matrix in 'backsolve'. First zero in diagonal [{}]",
                index + 1
            )));
        }
    }
    let result = alloc_matrix(SexpType::Real, k, x_cols)?;
    if x_cols > 0 {
        let triangle = PlacedInput::vector(triangle);
        let mut output = Placed::vector(reals_mut(result));
        let input = reals(x_values);
        for col in 0..x_cols {
            output[col * k..(col + 1) * k].copy_from_slice(&input[col * x_rows..col * x_rows + k]);
        }
        let (order, columns, leading) = (k as i32, x_cols as i32, r_rows as i32);
        let one = 1.0;
        let uplo = if upper != 0 { c"U" } else { c"L" };
        let trans = if transpose != 0 { c"T" } else { c"N" };
        (blas.dtrsm)(
            c"L".as_ptr(),
            uplo.as_ptr(),
            trans.as_ptr(),
            c"N".as_ptr(),
            &order,
            &columns,
            &one,
            triangle.as_ptr(),
            &leading,
            output.as_mut_ptr(),
            &order,
            1,
            1,
            1,
            1,
        );
    }
    Ok(result)
}

unsafe fn la_version(_: &Call<'_>) -> R<Sexp> {
    let lapack = lapack()?;
    let (mut major, mut minor, mut patch) = (0, 0, 0);
    (lapack.ilaver)(&mut major, &mut minor, &mut patch);
    values::scalar_string(&format!("{major}.{minor}.{patch}"))
}

/// The file the LAPACK routines came from, with symbolic links resolved, as GNU R reports it.
unsafe fn la_library(_: &Call<'_>) -> R<Sexp> {
    let lapack = lapack()?;
    let Some(path) = platform::library_path(lapack.ilaver as *const c_void) else {
        return values::scalar_string("");
    };
    let resolved =
        std::fs::canonicalize(&path).map_or(path, |resolved| platform::path_text(&resolved));
    values::scalar_string(&resolved)
}

// The LINPACK routines base registers for `.Fortran`. Each receives the copies `.Fortran` made
// of its arguments and updates them in place.

/// `dqrdc2(x, ldx, n, p, tol, rank, qraux, pivot, work)`: the QR decomposition `qr()` computes
/// by default.
pub unsafe fn dqrdc2(args: &[Sexp]) -> R<()> {
    let blas = blas()?;
    let ldx = integer_arg(args, 1)?;
    let n = integer_arg(args, 2)?;
    let p = integer_arg(args, 3)?;
    let tol = real_arg(args, 4)?;
    if ldx < n {
        return Err(error("invalid 'ldx' argument to 'dqrdc2'"));
    }
    let mut x = real_slice(args, 0, ldx * p)?;
    let rank = integer_slice(args, 5, 1)?;
    let mut qraux = real_slice(args, 6, p)?;
    let pivot = integer_slice(args, 7, p)?;
    let mut work = real_slice(args, 8, 2 * p)?;
    let (downdated_norms, original_norms) = work.split_at_mut(p);
    for col in 0..p {
        let norm = blas.nrm2(&x[col * ldx..col * ldx + n]);
        qraux[col] = norm;
        downdated_norms[col] = norm;
        original_norms[col] = if norm == 0.0 { 1.0 } else { norm };
    }
    // `kept` counts the columns not yet moved to the end, plus one.
    let mut kept = p + 1;
    for l in 0..n.min(p) {
        while l + 1 < kept && qraux[l] < original_norms[l] * tol {
            for row in 0..n {
                let moved = x[row + l * ldx];
                for col in l + 1..p {
                    x[row + (col - 1) * ldx] = x[row + col * ldx];
                }
                x[row + (p - 1) * ldx] = moved;
            }
            pivot[l..p].rotate_left(1);
            qraux[l..p].rotate_left(1);
            downdated_norms[l..p].rotate_left(1);
            original_norms[l..p].rotate_left(1);
            kept -= 1;
        }
        if l + 1 == n {
            break;
        }
        let diagonal = l + l * ldx;
        let mut norm = blas.nrm2(&x[diagonal..l * ldx + n]);
        if norm == 0.0 {
            continue;
        }
        if x[diagonal] != 0.0 {
            norm = norm.copysign(x[diagonal]);
        }
        blas.scal(1.0 / norm, &mut x[diagonal..l * ldx + n]);
        x[diagonal] += 1.0;
        for col in l + 1..p {
            let (left, right) = x.split_at_mut(col * ldx);
            let reflector = &left[diagonal..l * ldx + n];
            let target = &mut right[l..n];
            let t = -blas.dot(reflector, target) / reflector[0];
            blas.axpy(t, reflector, target);
            if qraux[col] != 0.0 {
                let ratio = target[0].abs() / qraux[col];
                let remaining = (1.0 - ratio * ratio).max(0.0);
                // R's change to LINPACK: recompute the norm instead of downdating it once
                // cancellation has eaten most of its digits.
                if remaining.abs() < 1e-6 {
                    qraux[col] = blas.nrm2(&target[1..]);
                    downdated_norms[col] = qraux[col];
                } else {
                    qraux[col] *= remaining.sqrt();
                }
            }
        }
        qraux[l] = x[diagonal];
        x[diagonal] = -norm;
    }
    rank[0] = (kept - 1).min(n) as i32;
    Ok(())
}

/// `dqrqty(qr, n, k, qraux, y, ny, qty)`: `Q'y` for each column of `y`.
pub unsafe fn dqrqty(args: &[Sexp]) -> R<()> {
    dqr_transform(args, true)
}

/// `dqrqy(qr, n, k, qraux, y, ny, qy)`: `Qy` for each column of `y`.
pub unsafe fn dqrqy(args: &[Sexp]) -> R<()> {
    dqr_transform(args, false)
}

unsafe fn dqr_transform(args: &[Sexp], transpose: bool) -> R<()> {
    let mut problem = QrProblem::read(args)?;
    let size = problem.n * problem.columns;
    let (y, mut output) = (real_slice(args, 4, size)?, real_slice(args, 6, size)?);
    for col in 0..problem.columns {
        let column = problem.column(col);
        let mut outputs = QrOutputs::default();
        if transpose {
            outputs.qty = Some(&mut output[column.clone()]);
        } else {
            outputs.qy = Some(&mut output[column.clone()]);
        }
        problem.solve(&y[column], &mut outputs);
    }
    Ok(())
}

/// `dqrcf(qr, n, k, qraux, y, ny, b, info)`: least-squares coefficients for each column of `y`,
/// which is overwritten with `Q'y`.
pub unsafe fn dqrcf(args: &[Sexp]) -> R<()> {
    let mut problem = QrProblem::read(args)?;
    let (n, k) = (problem.n, problem.k);
    let mut y = real_slice(args, 4, n * problem.columns)?;
    let mut coefficients = real_slice(args, 6, k * problem.columns)?;
    let info = integer_slice(args, 7, 1)?;
    for col in 0..problem.columns {
        let column = problem.column(col);
        let input = y[column.clone()].to_vec();
        let mut outputs = QrOutputs {
            qty: Some(&mut y[column]),
            b: Some(&mut coefficients[col * k..(col + 1) * k]),
            ..QrOutputs::default()
        };
        info[0] = problem.solve(&input, &mut outputs);
    }
    Ok(())
}

/// `dqrrsd(qr, n, k, qraux, y, ny, rsd)`: least-squares residuals; `y` becomes `Q'y`.
pub unsafe fn dqrrsd(args: &[Sexp]) -> R<()> {
    dqr_projection(args, true)
}

/// `dqrxb(qr, n, k, qraux, y, ny, xb)`: fitted values; `y` becomes `Q'y`.
pub unsafe fn dqrxb(args: &[Sexp]) -> R<()> {
    dqr_projection(args, false)
}

unsafe fn dqr_projection(args: &[Sexp], residuals: bool) -> R<()> {
    let mut problem = QrProblem::read(args)?;
    let size = problem.n * problem.columns;
    let (mut y, mut target) = (real_slice(args, 4, size)?, real_slice(args, 6, size)?);
    for col in 0..problem.columns {
        let column = problem.column(col);
        let input = y[column.clone()].to_vec();
        let mut outputs = QrOutputs {
            qty: Some(&mut y[column.clone()]),
            ..QrOutputs::default()
        };
        if residuals {
            outputs.rsd = Some(&mut target[column]);
        } else {
            outputs.xb = Some(&mut target[column]);
        }
        problem.solve(&input, &mut outputs);
    }
    Ok(())
}

/// The shared arguments of the `dqr*` routines: a compact QR factor from `dqrdc2` with `n`
/// rows and rank `k`, and the number of right-hand side columns.
struct QrProblem<'a> {
    blas: DirectFortran<Blas>,
    qr: Placed<'a, f64>,
    n: usize,
    k: usize,
    qraux: Placed<'a, f64>,
    columns: usize,
}

/// Which products [`QrProblem::solve`] computes: LINPACK `dqrsl`'s `job`.
#[derive(Default)]
struct QrOutputs<'a> {
    qy: Option<&'a mut [f64]>,
    qty: Option<&'a mut [f64]>,
    b: Option<&'a mut [f64]>,
    rsd: Option<&'a mut [f64]>,
    xb: Option<&'a mut [f64]>,
}

impl<'a> QrProblem<'a> {
    unsafe fn read(args: &[Sexp]) -> R<QrProblem<'a>> {
        let blas = blas()?;
        let n = integer_arg(args, 1)?;
        let k = integer_arg(args, 2)?;
        let columns = integer_arg(args, 5)?;
        if k > n {
            return Err(error(
                "the rank of the QR decomposition exceeds its row count",
            ));
        }
        Ok(QrProblem {
            blas,
            qr: real_slice(args, 0, n * k)?,
            n,
            k,
            qraux: real_slice(args, 3, k)?,
            columns,
        })
    }

    fn column(&self, col: usize) -> std::ops::Range<usize> {
        col * self.n..(col + 1) * self.n
    }

    /// LINPACK's `dqrsl` for one right-hand side `y`. Returns `info`: 0, or the index of the
    /// first zero diagonal element of `R` met while solving for `b`. `b`, `rsd` and `xb` are
    /// built from `Q'y`, so asking for one of them computes `qty` too.
    fn solve(&mut self, y: &[f64], outputs: &mut QrOutputs<'_>) -> i32 {
        let QrProblem {
            blas,
            qr,
            n,
            k,
            qraux,
            ..
        } = self;
        let (n, k) = (*n, *k);
        if n == 0 {
            return 0;
        }
        let mut info = 0;
        let reflectors = k.min(n - 1);
        if reflectors == 0 {
            // LINPACK's special case for a single row (or rank zero) sets only the first
            // element of each output.
            for output in [&mut outputs.qy, &mut outputs.qty, &mut outputs.xb]
                .into_iter()
                .flatten()
            {
                output[0] = y[0];
            }
            if let Some(b) = outputs.b.as_deref_mut() {
                if qr[0] == 0.0 {
                    info = 1;
                } else {
                    b[0] = y[0] / qr[0];
                }
            }
            if let Some(rsd) = outputs.rsd.as_deref_mut() {
                rsd[0] = 0.0;
            }
            return info;
        }
        if let Some(qy) = outputs.qy.as_deref_mut() {
            qy.copy_from_slice(y);
            for j in (0..reflectors).rev() {
                reflect(blas, qr, n, qraux[j], j, qy);
            }
        }
        let wants_qty = outputs.qty.is_some()
            || outputs.b.is_some()
            || outputs.rsd.is_some()
            || outputs.xb.is_some();
        if !wants_qty {
            return info;
        }
        let mut local_qty = Vec::new();
        let qty: &mut [f64] = match outputs.qty.as_deref_mut() {
            Some(qty) => qty,
            None => {
                local_qty.resize(n, 0.0);
                &mut local_qty
            }
        };
        qty.copy_from_slice(y);
        for j in 0..reflectors {
            reflect(blas, qr, n, qraux[j], j, qty);
        }
        if let Some(b) = outputs.b.as_deref_mut() {
            b.copy_from_slice(&qty[..k]);
        }
        if let Some(xb) = outputs.xb.as_deref_mut() {
            xb[..k].copy_from_slice(&qty[..k]);
            xb[k..].fill(0.0);
        }
        if let Some(rsd) = outputs.rsd.as_deref_mut() {
            rsd[k..].copy_from_slice(&qty[k..]);
            rsd[..k].fill(0.0);
        }
        if let Some(b) = outputs.b.as_deref_mut() {
            for j in (0..k).rev() {
                let pivot = qr[j + j * n];
                if pivot == 0.0 {
                    info = j as i32 + 1;
                    break;
                }
                b[j] /= pivot;
                if j > 0 {
                    let (head, tail) = b.split_at_mut(j);
                    blas.axpy(-tail[0], &qr[j * n..j * n + j], head);
                }
            }
        }
        for j in (0..reflectors).rev() {
            if let Some(rsd) = outputs.rsd.as_deref_mut() {
                reflect(blas, qr, n, qraux[j], j, rsd);
            }
            if let Some(xb) = outputs.xb.as_deref_mut() {
                reflect(blas, qr, n, qraux[j], j, xb);
            }
        }
        info
    }
}

/// Applies the Householder reflector of column `j` to rows `j..` of `target`. The reflector is
/// stored below the diagonal with its leading element in `leading` (`qraux[j]`), so the
/// diagonal holds that element for the duration.
fn reflect(blas: &Blas, qr: &mut [f64], n: usize, leading: f64, j: usize, target: &mut [f64]) {
    if leading == 0.0 {
        return;
    }
    let diagonal = j + j * n;
    let saved = qr[diagonal];
    qr[diagonal] = leading;
    let reflector = &qr[diagonal..j * n + n];
    let t = -blas.dot(reflector, &target[j..]) / reflector[0];
    blas.axpy(t, reflector, &mut target[j..]);
    qr[diagonal] = saved;
}

/// `dtrco(t, ldt, n, rcond, z, job)`: LINPACK's estimate of a triangular matrix's reciprocal
/// condition number in the one norm (`job` 0 for lower, 1 for upper triangular), which
/// `kappa()` reports.
pub unsafe fn dtrco(args: &[Sexp]) -> R<()> {
    let blas = blas()?;
    let ldt = integer_arg(args, 1)?;
    let n = integer_arg(args, 2)?;
    if ldt < n.max(1) {
        return Err(error("invalid 'ldt' argument to 'dtrco'"));
    }
    let t = real_slice(args, 0, ldt * n)?;
    let mut rcond = real_slice(args, 3, 1)?;
    let mut z = real_slice(args, 4, n)?;
    let lower = integer_arg(args, 5)? == 0;
    let at = |row: usize, col: usize| t[row + col * ldt];
    let mut t_norm = 0.0f64;
    for col in 0..n {
        let (start, count) = if lower { (col, n - col) } else { (0, col + 1) };
        t_norm = t_norm.max(blas.asum(&t[start + col * ldt..start + col * ldt + count]));
    }
    // Solve t' y = e, choosing each e entry as +1 or -1 to make y grow.
    let mut ek = 1.0f64;
    z.fill(0.0);
    for step in 0..n {
        let k = if lower { n - 1 - step } else { step };
        if z[k] != 0.0 {
            ek = ek.abs().copysign(-z[k]);
        }
        if (ek - z[k]).abs() > at(k, k).abs() {
            let s = at(k, k).abs() / (ek - z[k]).abs();
            blas.scal(s, &mut z);
            ek *= s;
        }
        let mut wk = ek - z[k];
        let mut wkm = -ek - z[k];
        let mut s = wk.abs();
        let mut sm = wkm.abs();
        if at(k, k) != 0.0 {
            wk /= at(k, k);
            wkm /= at(k, k);
        } else {
            wk = 1.0;
            wkm = 1.0;
        }
        if step + 1 != n {
            let range = if lower { 0..k } else { k + 1..n };
            for j in range.clone() {
                sm += (z[j] + wkm * at(k, j)).abs();
                z[j] += wk * at(k, j);
                s += z[j].abs();
            }
            if s < sm {
                let w = wkm - wk;
                wk = wkm;
                for j in range {
                    z[j] += w * at(k, j);
                }
            }
        }
        z[k] = wk;
    }
    let s = 1.0 / blas.asum(&z);
    blas.scal(s, &mut z);
    let mut y_norm = 1.0f64;
    // Solve t z = y.
    for step in 0..n {
        let k = if lower { step } else { n - 1 - step };
        if z[k].abs() > at(k, k).abs() {
            let s = at(k, k).abs() / z[k].abs();
            blas.scal(s, &mut z);
            y_norm *= s;
        }
        if at(k, k) != 0.0 {
            z[k] /= at(k, k);
        } else {
            z[k] = 1.0;
        }
        if step + 1 < n {
            let start = if lower { k + 1 } else { 0 };
            let w = -z[k];
            let column = &t[start + k * ldt..start + k * ldt + (n - step - 1)];
            blas.axpy(w, column, &mut z[start..start + n - step - 1]);
        }
    }
    let s = 1.0 / blas.asum(&z);
    blas.scal(s, &mut z);
    y_norm *= s;
    rcond[0] = if t_norm != 0.0 { y_norm / t_norm } else { 0.0 };
    Ok(())
}

unsafe fn integer_arg(args: &[Sexp], index: usize) -> R<usize> {
    let value = args
        .get(index)
        .copied()
        .filter(|value| value.kind() == SexpType::Integer && length(*value) >= 1);
    match value.map(|value| ints(value)[0]) {
        Some(value) if value >= 0 => Ok(value as usize),
        _ => Err(error(format!(
            "argument {} must be a non-negative integer",
            index + 1
        ))),
    }
}

unsafe fn real_arg(args: &[Sexp], index: usize) -> R<f64> {
    match args
        .get(index)
        .copied()
        .filter(|value| value.kind() == SexpType::Real && length(*value) >= 1)
    {
        Some(value) => Ok(reals(value)[0]),
        None => Err(error(format!("argument {} must be a double", index + 1))),
    }
}

/// The first `count` doubles of argument `index`, placed where GNU R's `.Fortran` places the
/// whole vector. `count` is the extent a Fortran routine silently assumes.
unsafe fn real_slice<'a>(args: &[Sexp], index: usize, count: usize) -> R<Placed<'a, f64>> {
    match args
        .get(index)
        .copied()
        .filter(|value| value.kind() == SexpType::Real)
    {
        Some(value) if length(value) >= count => Ok(Placed::vector_prefix(reals_mut(value), count)),
        _ => Err(error(format!(
            "argument {} must be a double vector of length {count} or more",
            index + 1
        ))),
    }
}

unsafe fn integer_slice<'a>(args: &[Sexp], index: usize, count: usize) -> R<&'a mut [i32]> {
    match args
        .get(index)
        .copied()
        .filter(|value| value.kind() == SexpType::Integer)
    {
        Some(value) if length(value) >= count => Ok(&mut ints_mut(value)[..count]),
        _ => Err(error(format!(
            "argument {} must be an integer vector of length {count} or more",
            index + 1
        ))),
    }
}

// Shared helpers.

unsafe fn is_numeric_or_complex(x: Sexp) -> bool {
    match x.kind() {
        SexpType::Integer => !values::inherits(x, "factor"),
        SexpType::Logical | SexpType::Real | SexpType::Complex => true,
        _ => false,
    }
}

/// `x`'s rows and columns when it is a matrix: a vector with a two-element `dim`.
unsafe fn matrix_dims(x: Sexp) -> Option<(usize, usize)> {
    if !x.kind().is_vector() {
        return None;
    }
    match dims(x)?.as_slice() {
        &[rows, cols] => Some((rows, cols)),
        _ => None,
    }
}

unsafe fn alloc_matrix(kind: SexpType, rows: usize, cols: usize) -> R<Sexp> {
    let result = alloc(kind, rows * cols)?;
    let dim = values::integer_vector(&[rows as i32, cols as i32])?;
    values::set_attr(result, symbols().dim, dim)?;
    Ok(result)
}

/// A copy of `x` as `kind` that LAPACK may overwrite, keeping its attributes.
unsafe fn fresh_copy(x: Sexp, kind: SexpType) -> R<Sexp> {
    if x.kind() == kind {
        values::duplicate(x)
    } else {
        coerce_vector(x, kind)
    }
}

unsafe fn list_or_nil(list: Sexp, index: usize) -> Sexp {
    if list.kind() == SexpType::List && length(list) > index {
        list.element(index)
    } else {
        nil()
    }
}

unsafe fn first_text(strings: Sexp) -> String {
    values::first_string(strings)
        .map(|text| text.into_owned())
        .unwrap_or_else(|| "NA".to_owned())
}

/// Reorders the column names of a pivoted decomposition to follow its columns.
unsafe fn permute_column_names(matrix: Sexp, pivots: &[i32]) -> R<()> {
    let dimnames = get_attr(matrix, symbols().dimnames);
    let names = list_or_nil(dimnames, 1);
    if names == nil() {
        return Ok(());
    }
    let permuted = alloc(SexpType::String, pivots.len())?;
    for (index, &pivot) in pivots.iter().enumerate() {
        let source = (pivot as usize)
            .saturating_sub(1)
            .min(length(names).saturating_sub(1));
        values::set_elt(permuted, index, names.element(source));
    }
    let dimnames = values::shallow_duplicate(dimnames)?;
    values::set_elt(dimnames, 1, permuted);
    values::set_attr(matrix, symbols().dimnames, dimnames)
}

fn lapack_status(failed: bool, info: i32, routine: &str) -> R<()> {
    if failed {
        return Err(error(format!(
            "error code {info} from Lapack routine '{routine}'"
        )));
    }
    Ok(())
}

/// A copy of `x` as `T` at GNU R's address modulo 16: `R_alloc` scratch when `x` is already
/// `T` (or when `always_scratch` is set), and a vector allocation when coerced in place.
unsafe fn placed_copy<T: LapackScalar>(x: Sexp, always_scratch: bool) -> R<Placed<'static, T>> {
    let allocation = if always_scratch || x.kind() == T::KIND {
        Allocation::Scratch
    } else {
        Allocation::Vector
    };
    Ok(Placed::copy_of(
        T::slice(coerce_vector(x, T::KIND)?),
        allocation,
    ))
}

/// Runs a LAPACK routine twice: first with `lwork = -1` to query the workspace size, then with a
/// `Placed` scratch buffer of that size.
fn with_workspace<T: LapackScalar>(
    routine: &str,
    accept_positive_info: bool,
    mut run: impl FnMut(&mut [T], i32) -> i32,
) -> R<()> {
    let mut query = [T::ZERO];
    let info = run(&mut query, -1);
    let failed = |status: i32| {
        if accept_positive_info {
            status < 0
        } else {
            status != 0
        }
    };
    lapack_status(failed(info), info, routine)?;
    let lwork = query[0].work_len();
    let mut work = Placed::<T>::zeroed(lwork.max(1) as usize, Allocation::Scratch);
    let info = run(&mut work, lwork);
    lapack_status(failed(info), info, routine)
}

/// Runs a LAPACK routine that queries both a real workspace (`lwork = -1`) and an integer
/// workspace (`liwork = -1`).
fn with_dual_workspace(
    routine: &str,
    mut run: impl FnMut(&mut [f64], i32, &mut [i32], i32) -> i32,
) -> R<()> {
    let mut query = [0.0];
    let mut integer_query = [0i32];
    let info = run(&mut query, -1, &mut integer_query, -1);
    lapack_status(info != 0, info, routine)?;
    let (lwork, liwork) = (query[0] as i32, integer_query[0]);
    let mut work = Placed::zeroed(lwork.max(1) as usize, Allocation::Scratch);
    let mut integer_work = vec![0i32; liwork.max(1) as usize];
    let info = run(&mut work, lwork, &mut integer_work, liwork);
    lapack_status(info != 0, info, routine)
}

/// The LAPACK routines whose signatures match across `f64` and `Rcomplex` modulo the scalar type
/// `T` and auxiliary workspace element `Aux` (`i32` for real, `f64` for complex).
struct LapackOps<T, Aux> {
    gesv: unsafe extern "C" fn(
        Integer,
        Integer,
        *mut T,
        Integer,
        IntegerOut,
        *mut T,
        Integer,
        IntegerOut,
    ),
    getrf: unsafe extern "C" fn(Integer, Integer, *mut T, Integer, IntegerOut, IntegerOut),
    gecon: unsafe extern "C" fn(
        Text,
        Integer,
        *const T,
        Integer,
        Double,
        DoubleOut,
        *mut T,
        *mut Aux,
        IntegerOut,
        TextLength,
    ),
    lange: unsafe extern "C" fn(
        Text,
        Integer,
        Integer,
        *const T,
        Integer,
        DoubleOut,
        TextLength,
    ) -> f64,
    trcon: unsafe extern "C" fn(
        Text,
        Text,
        Text,
        Integer,
        *const T,
        Integer,
        DoubleOut,
        *mut T,
        *mut Aux,
        IntegerOut,
        TextLength,
        TextLength,
        TextLength,
    ),
    ormqr: unsafe extern "C" fn(
        Text,
        Text,
        Integer,
        Integer,
        Integer,
        *const T,
        Integer,
        *const T,
        *mut T,
        Integer,
        *mut T,
        Integer,
        IntegerOut,
        TextLength,
        TextLength,
    ),
    trtrs: unsafe extern "C" fn(
        Text,
        Text,
        Text,
        Integer,
        Integer,
        *const T,
        Integer,
        *mut T,
        Integer,
        IntegerOut,
        TextLength,
        TextLength,
        TextLength,
    ),
}

fn run_gecon<T: LapackScalar>(
    lapack: &Lapack,
    kind: Text,
    order: usize,
    matrix: &[T],
    anorm: f64,
    work: &mut [T],
    aux: &mut [T::Aux],
) -> (f64, i32) {
    let (order, mut rcond, mut info) = (order as i32, 0.0, 0);
    // SAFETY: `matrix`, `work` and `aux` hold `gecon`'s required extents.
    unsafe {
        (T::ops(lapack).gecon)(
            kind,
            &order,
            matrix.as_ptr(),
            &order.max(1),
            &anorm,
            &mut rcond,
            work.as_mut_ptr(),
            aux.as_mut_ptr(),
            &mut info,
            1,
        );
    }
    (rcond, info)
}

/// The scalar types LAPACK operates on (`f64` for `d*` routines, `Rcomplex` for `z*` routines).
trait LapackScalar: Element {
    type Aux: Copy;
    type AuxBuf: DerefMut<Target = [Self::Aux]>;
    const KIND: SexpType;
    const PREFIX: char;
    const TYPE_NAME: &'static str;
    const ZERO: Self;
    const ADJOINT: &'static CStr;
    const ORMQR_NAME: &'static str;
    const TRCON_WORK_SCALE: usize;
    const TRCON_SQUARE_ERROR: &'static str;

    fn work_len(self) -> i32;
    fn lange_work_len(letter: u8, rows: usize) -> usize;
    fn alloc_aux(len: usize) -> Self::AuxBuf;
    fn ops(lapack: &Lapack) -> LapackOps<Self, Self::Aux>;

    unsafe fn slice<'a>(value: Sexp) -> &'a [Self];
    unsafe fn slice_mut<'a>(value: Sexp) -> &'a mut [Self];

    #[allow(clippy::too_many_arguments)]
    fn gecon(
        lapack: &Lapack,
        kind: Text,
        order: usize,
        matrix: &[Self],
        anorm: f64,
        real_work: &mut [f64],
        pivots: &mut [i32],
        complex_work_len: usize,
    ) -> (f64, i32);

    #[allow(clippy::too_many_arguments)]
    fn geqp3(
        lapack: &Lapack,
        shape: (i32, i32),
        factor: &mut [Self],
        pivots: &mut [i32],
        tau: &mut [Self],
        work: &mut [Self],
        lwork: i32,
        real_work: &mut [f64],
    ) -> i32;

    fn gesdd(
        lapack: &Lapack,
        job: Text,
        args: &SvdArgs,
        buffers: (&mut [Self], &mut [f64], &mut [Self], &mut [Self]),
        work: (&mut [Self], i32, &mut [f64], &mut [i32]),
    ) -> i32;

    unsafe fn symmetric_eigen(
        lapack: &Lapack,
        x: Sexp,
        order: usize,
        only_values: bool,
        eigenvalues: Sexp,
    ) -> R<Option<Sexp>>;

    unsafe fn general_eigen(lapack: &Lapack, x: Sexp, order: usize, only_values: bool) -> R<Sexp>;
}

impl LapackScalar for f64 {
    type Aux = i32;
    type AuxBuf = Vec<i32>;
    const KIND: SexpType = SexpType::Real;
    const PREFIX: char = 'd';
    const TYPE_NAME: &'static str = "numeric";
    const ZERO: Self = 0.0;
    const ADJOINT: &'static CStr = c"T";
    const ORMQR_NAME: &'static str = "dormqr";
    const TRCON_WORK_SCALE: usize = 3;
    const TRCON_SQUARE_ERROR: &'static str = "'A' must be a *square* matrix";

    fn work_len(self) -> i32 {
        self as i32
    }

    fn lange_work_len(letter: u8, rows: usize) -> usize {
        if letter == b'I' { rows.max(1) } else { 0 }
    }

    fn alloc_aux(len: usize) -> Vec<i32> {
        vec![0; len]
    }

    fn ops(lapack: &Lapack) -> LapackOps<Self, Self::Aux> {
        LapackOps {
            gesv: lapack.dgesv,
            getrf: lapack.dgetrf,
            gecon: lapack.dgecon,
            lange: lapack.dlange,
            trcon: lapack.dtrcon,
            ormqr: lapack.dormqr,
            trtrs: lapack.dtrtrs,
        }
    }

    unsafe fn slice<'a>(value: Sexp) -> &'a [Self] {
        reals(value)
    }

    unsafe fn slice_mut<'a>(value: Sexp) -> &'a mut [Self] {
        reals_mut(value)
    }

    fn gecon(
        lapack: &Lapack,
        kind: Text,
        order: usize,
        matrix: &[Self],
        anorm: f64,
        real_work: &mut [f64],
        pivots: &mut [i32],
        _complex_work_len: usize,
    ) -> (f64, i32) {
        run_gecon(lapack, kind, order, matrix, anorm, real_work, pivots)
    }

    fn geqp3(
        lapack: &Lapack,
        (rows, cols): (i32, i32),
        factor: &mut [Self],
        pivots: &mut [i32],
        tau: &mut [Self],
        work: &mut [Self],
        lwork: i32,
        _real_work: &mut [f64],
    ) -> i32 {
        let mut info = 0;
        // SAFETY: `factor`, `pivots`, `tau` and `work` hold `dgeqp3`'s required extents.
        unsafe {
            (lapack.dgeqp3)(
                &rows,
                &cols,
                factor.as_mut_ptr(),
                &rows,
                pivots.as_mut_ptr(),
                tau.as_mut_ptr(),
                work.as_mut_ptr(),
                &lwork,
                &mut info,
            );
        }
        info
    }

    fn gesdd(
        lapack: &Lapack,
        job: Text,
        args: &SvdArgs,
        (x, d, u, vt): (&mut [Self], &mut [f64], &mut [Self], &mut [Self]),
        (work, lwork, _real_work, integer_work): (&mut [Self], i32, &mut [f64], &mut [i32]),
    ) -> i32 {
        let mut info = 0;
        // SAFETY: all slices hold `dgesdd`'s required extents.
        unsafe {
            (lapack.dgesdd)(
                job,
                &args.rows,
                &args.cols,
                x.as_mut_ptr(),
                &args.rows,
                d.as_mut_ptr(),
                u.as_mut_ptr(),
                &args.u_rows,
                vt.as_mut_ptr(),
                &args.vt_rows,
                work.as_mut_ptr(),
                &lwork,
                integer_work.as_mut_ptr(),
                &mut info,
                1,
            );
        }
        info
    }

    unsafe fn symmetric_eigen(
        lapack: &Lapack,
        x: Sexp,
        n: usize,
        only_values: bool,
        eigenvalues: Sexp,
    ) -> R<Option<Sexp>> {
        // GNU R works on an `R_alloc` copy of a double `x`, and on a coerced `x` in place.
        let mut matrix = placed_copy::<f64>(x, false)?;
        let vectors = if only_values {
            None
        } else {
            Some(alloc_matrix(SexpType::Real, n, n)?)
        };
        let job = if only_values { c"N" } else { c"V" };
        let order = n as i32;
        let (lower_bound, upper_bound, abstol) = (0.0f64, 0.0f64, 0.0f64);
        let (lower_index, upper_index) = (0i32, 0i32);
        let mut found = 0;
        let mut support = vec![0i32; 2 * n.max(1)];
        {
            let mut values_out = Placed::vector(reals_mut(eigenvalues));
            let mut vectors_out = vectors.map(|vectors| Placed::vector(reals_mut(vectors)));
            let vectors_pointer = vectors_out
                .as_deref_mut()
                .map_or(std::ptr::null_mut(), <[f64]>::as_mut_ptr);
            with_dual_workspace("dsyevr", |work, lwork, integer_work, liwork| {
                let mut info = 0;
                // SAFETY: all buffers hold `dsyevr`'s required extents.
                unsafe {
                    (lapack.dsyevr)(
                        job.as_ptr(),
                        c"A".as_ptr(),
                        c"L".as_ptr(),
                        &order,
                        matrix.as_mut_ptr(),
                        &order,
                        &lower_bound,
                        &upper_bound,
                        &lower_index,
                        &upper_index,
                        &abstol,
                        &mut found,
                        values_out.as_mut_ptr(),
                        vectors_pointer,
                        &order,
                        support.as_mut_ptr(),
                        work.as_mut_ptr(),
                        &lwork,
                        integer_work.as_mut_ptr(),
                        &liwork,
                        &mut info,
                        1,
                        1,
                        1,
                    );
                }
                info
            })?;
        }
        Ok(vectors)
    }

    unsafe fn general_eigen(lapack: &Lapack, x: Sexp, n: usize, only_values: bool) -> R<Sexp> {
        // GNU R works on an `R_alloc` copy of a double `x`, and on a coerced `x` in place.
        let mut matrix = placed_copy::<f64>(x, false)?;
        let mut right = Placed::zeroed(if only_values { 0 } else { n * n }, Allocation::Scratch);
        let right_pointer = if only_values {
            std::ptr::null_mut()
        } else {
            right.as_mut_ptr()
        };
        let job_right = if only_values { c"N" } else { c"V" };
        let mut real_parts = Placed::zeroed(n, Allocation::Scratch);
        let mut imaginary_parts = Placed::zeroed(n, Allocation::Scratch);
        let order = n as i32;
        with_workspace::<f64>("dgeev", false, |work, lwork| {
            let mut info = 0;
            // SAFETY: all buffers hold `dgeev`'s required extents.
            unsafe {
                (lapack.dgeev)(
                    c"N".as_ptr(),
                    job_right.as_ptr(),
                    &order,
                    matrix.as_mut_ptr(),
                    &order,
                    real_parts.as_mut_ptr(),
                    imaginary_parts.as_mut_ptr(),
                    std::ptr::null_mut(),
                    &order,
                    right_pointer,
                    &order,
                    work.as_mut_ptr(),
                    &lwork,
                    &mut info,
                    1,
                    1,
                );
            }
            info
        })?;
        // The values are complex as soon as one has a non-negligible imaginary part.
        let complex_values = real_parts
            .iter()
            .zip(imaginary_parts.iter())
            .any(|(real, imaginary)| imaginary.abs() > 10.0 * f64::EPSILON * real.abs());
        let (eigenvalues, vectors) = if complex_values {
            let eigenvalues = alloc(SexpType::Complex, n)?;
            for (index, value) in complexes_mut(eigenvalues).iter_mut().enumerate() {
                *value = Rcomplex {
                    r: real_parts[index],
                    i: imaginary_parts[index],
                };
            }
            let vectors = if only_values {
                nil()
            } else {
                unscramble(&imaginary_parts, n, &right)?
            };
            (eigenvalues, vectors)
        } else {
            let eigenvalues = values::real_vector(&real_parts)?;
            let vectors = if only_values {
                nil()
            } else {
                let vectors = alloc_matrix(SexpType::Real, n, n)?;
                reals_mut(vectors).copy_from_slice(&right);
                vectors
            };
            (eigenvalues, vectors)
        };
        values::named_list(&[("values", eigenvalues), ("vectors", vectors)])
    }
}

impl LapackScalar for Rcomplex {
    type Aux = f64;
    type AuxBuf = Placed<'static, f64>;
    const KIND: SexpType = SexpType::Complex;
    const PREFIX: char = 'z';
    const TYPE_NAME: &'static str = "complex";
    const ZERO: Self = Rcomplex { r: 0.0, i: 0.0 };
    const ADJOINT: &'static CStr = c"C";
    const ORMQR_NAME: &'static str = "zunmqr";
    const TRCON_WORK_SCALE: usize = 2;
    const TRCON_SQUARE_ERROR: &'static str = "'A' must be a square matrix";

    fn work_len(self) -> i32 {
        self.r as i32
    }

    fn lange_work_len(_letter: u8, rows: usize) -> usize {
        2 * rows.max(1)
    }

    fn alloc_aux(len: usize) -> Placed<'static, f64> {
        Placed::zeroed(len, Allocation::Scratch)
    }

    fn ops(lapack: &Lapack) -> LapackOps<Self, Self::Aux> {
        LapackOps {
            gesv: lapack.zgesv,
            getrf: lapack.zgetrf,
            gecon: lapack.zgecon,
            lange: lapack.zlange,
            trcon: lapack.ztrcon,
            ormqr: lapack.zunmqr,
            trtrs: lapack.ztrtrs,
        }
    }

    unsafe fn slice<'a>(value: Sexp) -> &'a [Self] {
        complexes(value)
    }

    unsafe fn slice_mut<'a>(value: Sexp) -> &'a mut [Self] {
        complexes_mut(value)
    }

    fn gecon(
        lapack: &Lapack,
        kind: Text,
        order: usize,
        matrix: &[Self],
        anorm: f64,
        real_work: &mut [f64],
        _pivots: &mut [i32],
        complex_work_len: usize,
    ) -> (f64, i32) {
        let mut work = Placed::<Rcomplex>::zeroed(complex_work_len, Allocation::Scratch);
        run_gecon(lapack, kind, order, matrix, anorm, &mut work, real_work)
    }

    fn geqp3(
        lapack: &Lapack,
        (rows, cols): (i32, i32),
        factor: &mut [Self],
        pivots: &mut [i32],
        tau: &mut [Self],
        work: &mut [Self],
        lwork: i32,
        real_work: &mut [f64],
    ) -> i32 {
        let mut info = 0;
        // SAFETY: `factor`, `pivots`, `tau`, `work` and `real_work` hold `zgeqp3`'s extents.
        unsafe {
            (lapack.zgeqp3)(
                &rows,
                &cols,
                factor.as_mut_ptr(),
                &rows,
                pivots.as_mut_ptr(),
                tau.as_mut_ptr(),
                work.as_mut_ptr(),
                &lwork,
                real_work.as_mut_ptr(),
                &mut info,
            );
        }
        info
    }

    fn gesdd(
        lapack: &Lapack,
        job: Text,
        args: &SvdArgs,
        (x, d, u, vt): (&mut [Self], &mut [f64], &mut [Self], &mut [Self]),
        (work, lwork, real_work, integer_work): (&mut [Self], i32, &mut [f64], &mut [i32]),
    ) -> i32 {
        let mut info = 0;
        // SAFETY: all slices hold `zgesdd`'s required extents.
        unsafe {
            (lapack.zgesdd)(
                job,
                &args.rows,
                &args.cols,
                x.as_mut_ptr(),
                &args.rows,
                d.as_mut_ptr(),
                u.as_mut_ptr(),
                &args.u_rows,
                vt.as_mut_ptr(),
                &args.vt_rows,
                work.as_mut_ptr(),
                &lwork,
                real_work.as_mut_ptr(),
                integer_work.as_mut_ptr(),
                &mut info,
                1,
            );
        }
        info
    }

    unsafe fn symmetric_eigen(
        lapack: &Lapack,
        x: Sexp,
        n: usize,
        only_values: bool,
        eigenvalues: Sexp,
    ) -> R<Option<Sexp>> {
        let matrix = alloc_matrix(SexpType::Complex, n, n)?;
        complexes_mut(matrix).copy_from_slice(complexes(coerce_vector(x, SexpType::Complex)?));
        let job = if only_values { c"N" } else { c"V" };
        let order = n as i32;
        let mut real_work =
            Placed::<f64>::zeroed((3 * n).saturating_sub(2).max(1), Allocation::Scratch);
        {
            let mut matrix_out = Placed::vector(complexes_mut(matrix));
            let mut values_out = Placed::vector(reals_mut(eigenvalues));
            with_workspace::<Rcomplex>("zheev", false, |work, lwork| {
                let mut info = 0;
                // SAFETY: all buffers hold `zheev`'s required extents.
                unsafe {
                    (lapack.zheev)(
                        job.as_ptr(),
                        c"L".as_ptr(),
                        &order,
                        matrix_out.as_mut_ptr(),
                        &order,
                        values_out.as_mut_ptr(),
                        work.as_mut_ptr(),
                        &lwork,
                        real_work.as_mut_ptr(),
                        &mut info,
                        1,
                        1,
                    );
                }
                info
            })?;
        }
        Ok((!only_values).then_some(matrix))
    }

    unsafe fn general_eigen(lapack: &Lapack, x: Sexp, n: usize, only_values: bool) -> R<Sexp> {
        let mut matrix = placed_copy::<Rcomplex>(x, true)?;
        let vectors = if only_values {
            None
        } else {
            Some(alloc_matrix(SexpType::Complex, n, n)?)
        };
        let job_right = if only_values { c"N" } else { c"V" };
        let eigenvalues = alloc(SexpType::Complex, n)?;
        let mut real_work = Placed::<f64>::zeroed(2 * n, Allocation::Scratch);
        let order = n as i32;
        {
            let mut vectors_out = vectors.map(|vectors| Placed::vector(complexes_mut(vectors)));
            let right_pointer = vectors_out
                .as_deref_mut()
                .map_or(std::ptr::null_mut(), <[Rcomplex]>::as_mut_ptr);
            let mut values_out = Placed::vector(complexes_mut(eigenvalues));
            with_workspace::<Rcomplex>("zgeev", false, |work, lwork| {
                let mut info = 0;
                // SAFETY: all buffers hold `zgeev`'s required extents.
                unsafe {
                    (lapack.zgeev)(
                        c"N".as_ptr(),
                        job_right.as_ptr(),
                        &order,
                        matrix.as_mut_ptr(),
                        &order,
                        values_out.as_mut_ptr(),
                        std::ptr::null_mut(),
                        &order,
                        right_pointer,
                        &order,
                        work.as_mut_ptr(),
                        &lwork,
                        real_work.as_mut_ptr(),
                        &mut info,
                        1,
                        1,
                    );
                }
                info
            })?;
        }
        eigen_result(eigenvalues, vectors)
    }
}

// Buffer placement.
//
// A BLAS kernel's rounding can depend on where its buffer starts. OpenBLAS's SSE2 level-1
// kernels, which it selects on Zen, Sandybridge, Nehalem and the older x86 targets, process the
// first element of a buffer that is not 16-byte aligned on its own. That regroups the partial
// sums of `dasum`, `ddot` and the like, so the last bit of a result depends on the buffer's
// address modulo 16, and LAPACK inherits the dependence through the BLAS it calls. GNU R puts a
// vector's data at 8 modulo 16 when it takes 128 bytes or less, because such a vector comes from
// a small-vector page, and at 0 modulo 16 when `malloc` allocates it. Its `R_alloc` scratch space
// is a raw vector one byte longer than the request. ry's heap puts all vector data at 0 modulo
// 16, so each buffer ry hands to BLAS or LAPACK is a `Placed` buffer at the address modulo 16
// GNU R's buffer has in the same call. Only buffers of 128 bytes or less ever move, so the copy
// costs little, and a large R vector is used in place.

/// How GNU R allocates a buffer it hands to BLAS or LAPACK, which fixes its address modulo 16.
#[derive(Clone, Copy)]
enum Allocation {
    /// An R vector: `allocVector`, `duplicate` or `coerceVector`.
    Vector,
    /// `R_alloc` scratch space.
    Scratch,
}

/// GNU R's address modulo 16 for a buffer of `bytes` allocated as `allocation`.
fn gnu_r_residue(allocation: Allocation, bytes: usize) -> usize {
    let vector_bytes = match allocation {
        Allocation::Vector => bytes,
        Allocation::Scratch => bytes + 1,
    };
    if vector_bytes <= 128 { 8 } else { 0 }
}

/// The element types of BLAS and LAPACK buffers. Each is a whole number of `f64` words with
/// `f64`'s alignment, which lets `Placed` keep any of them in `f64` storage.
trait Element: Copy + 'static {
    fn is_finite(self) -> bool;
    fn pair_sum_finite(self, other: Self) -> bool;
    fn add_to_sum(self, sum: f64) -> f64;
}

impl Element for f64 {
    fn is_finite(self) -> bool {
        f64::is_finite(self)
    }

    fn pair_sum_finite(self, other: Self) -> bool {
        (self + other).is_finite()
    }

    fn add_to_sum(self, sum: f64) -> f64 {
        sum + self
    }
}

impl Element for Rcomplex {
    fn is_finite(self) -> bool {
        self.r.is_finite() && self.i.is_finite()
    }

    fn pair_sum_finite(self, other: Self) -> bool {
        (self.r + self.i + other.r + other.i).is_finite()
    }

    fn add_to_sum(self, sum: f64) -> f64 {
        sum + self.r + self.i
    }
}

/// A mutable buffer at GNU R's address modulo 16 for the same call. It is either an R vector
/// used in place, or a copy at the right address that writes itself back to the R vector it was
/// taken from, if any, when dropped.
struct Placed<'a, T: Element> {
    buffer: Buffer<'a, T>,
}

enum Buffer<'a, T> {
    InPlace(&'a mut [T]),
    Moved {
        storage: Vec<f64>,
        start: usize,
        len: usize,
        home: &'a mut [T],
    },
}

impl<'a, T: Element> Placed<'a, T> {
    /// The R vector `home`.
    fn vector(home: &'a mut [T]) -> Self {
        let len = home.len();
        Placed::vector_prefix(home, len)
    }

    /// The first `len` elements of the R vector `home`, placed by the whole vector's size, as
    /// GNU R allocated it.
    fn vector_prefix(home: &'a mut [T], len: usize) -> Self {
        let residue = gnu_r_residue(Allocation::Vector, size_of_val(home));
        let home = &mut home[..len];
        if home.as_ptr() as usize % 16 == residue {
            return Placed {
                buffer: Buffer::InPlace(home),
            };
        }
        let (mut storage, start) = placed_storage::<T>(len, residue);
        // SAFETY: `storage` holds `len` elements of `T` from word `start` on, and `T` has
        // `f64`'s alignment.
        unsafe {
            std::ptr::copy_nonoverlapping(
                home.as_ptr(),
                storage.as_mut_ptr().add(start).cast::<T>(),
                len,
            );
        }
        Placed {
            buffer: Buffer::Moved {
                storage,
                start,
                len,
                home,
            },
        }
    }
}

impl<T: Element> Placed<'static, T> {
    /// `len` zeroed elements allocated as `allocation`.
    fn zeroed(len: usize, allocation: Allocation) -> Self {
        let residue = gnu_r_residue(allocation, len * size_of::<T>());
        let (storage, start) = placed_storage::<T>(len, residue);
        Placed {
            buffer: Buffer::Moved {
                storage,
                start,
                len,
                home: &mut [],
            },
        }
    }

    /// A copy of `values` allocated as `allocation`.
    fn copy_of(values: &[T], allocation: Allocation) -> Self {
        let mut placed = Placed::zeroed(values.len(), allocation);
        placed.copy_from_slice(values);
        placed
    }
}

/// Zeroed `f64` storage for `len` elements of `T`, and the word at which they start so that the
/// first one lies at `residue` modulo 16.
fn placed_storage<T: Element>(len: usize, residue: usize) -> (Vec<f64>, usize) {
    let words = len * size_of::<T>() / size_of::<f64>();
    let storage = vec![0.0; words + 1];
    let start = if storage.as_ptr() as usize % 16 == residue {
        0
    } else {
        1
    };
    (storage, start)
}

impl<T: Element> Deref for Placed<'_, T> {
    type Target = [T];

    fn deref(&self) -> &[T] {
        match &self.buffer {
            Buffer::InPlace(values) => values,
            // SAFETY: `placed_storage` sized `storage` for `len` elements from word `start`.
            Buffer::Moved {
                storage,
                start,
                len,
                ..
            } => unsafe {
                std::slice::from_raw_parts(storage.as_ptr().add(*start).cast::<T>(), *len)
            },
        }
    }
}

impl<T: Element> DerefMut for Placed<'_, T> {
    fn deref_mut(&mut self) -> &mut [T] {
        match &mut self.buffer {
            Buffer::InPlace(values) => values,
            // SAFETY: as for `deref`.
            Buffer::Moved {
                storage,
                start,
                len,
                ..
            } => unsafe {
                std::slice::from_raw_parts_mut(storage.as_mut_ptr().add(*start).cast::<T>(), *len)
            },
        }
    }
}

impl<T: Element> Drop for Placed<'_, T> {
    fn drop(&mut self) {
        if let Buffer::Moved {
            storage,
            start,
            len,
            home,
        } = &mut self.buffer
        {
            // SAFETY: as for `deref`, and `home` holds `len` elements unless it is empty.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    storage.as_ptr().add(*start).cast::<T>(),
                    home.as_mut_ptr(),
                    home.len().min(*len),
                );
            }
        }
    }
}

/// A read-only R vector at GNU R's address modulo 16: the vector itself when it is already
/// there, otherwise a copy.
enum PlacedInput<'a, T: Element> {
    InPlace(&'a [T]),
    Moved(Placed<'static, T>),
}

impl<'a, T: Element> PlacedInput<'a, T> {
    fn vector(values: &'a [T]) -> Self {
        let residue = gnu_r_residue(Allocation::Vector, size_of_val(values));
        if values.as_ptr() as usize % 16 == residue {
            PlacedInput::InPlace(values)
        } else {
            PlacedInput::Moved(Placed::copy_of(values, Allocation::Vector))
        }
    }
}

impl<T: Element> Deref for PlacedInput<'_, T> {
    type Target = [T];

    fn deref(&self) -> &[T] {
        match self {
            PlacedInput::InPlace(values) => values,
            PlacedInput::Moved(placed) => placed,
        }
    }
}

// The libraries. Each table is opened on first use; a missing library is an error only for the
// operations that need it.

type Integer = *const i32;
type IntegerOut = *mut i32;
type Double = *const f64;
type DoubleOut = *mut f64;
type Complex = *const Rcomplex;
type ComplexOut = *mut Rcomplex;
type Text = *const c_char;
/// The hidden length gfortran passes after the arguments for each character argument.
type TextLength = usize;

macro_rules! fortran_library {
    ($library:ident, $search:expr, {
        $($routine:ident: fn($($argument:ty),*) $(-> $result:ty)?;)*
    }) => {
        struct $library {
            $($routine: unsafe extern "C" fn($($argument),*) $(-> $result)?,)*
        }

        impl $library {
            unsafe fn open() -> Result<$library, String> {
                let candidates = library_candidates(&$search, Path::new(&crate::system::r_home()));
                open_library(&candidates, &$search, |handle| Ok($library {
                    $($routine: std::mem::transmute::<*mut c_void, unsafe extern "C" fn($($argument),*) $(-> $result)?>(
                        library_symbol(handle, concat!(stringify!($routine), "_\0"))?,
                    ),)*
                }))
            }
        }
    };
}

/// Where to look for a BLAS or LAPACK library (see `library_candidates`).
struct LibrarySearch {
    description: &'static str,
    /// The library's name as the linker spells it after `-l`.
    name: &'static str,
    /// Absolute paths that hold the library on macOS.
    macos: &'static [&'static str],
    /// The `Makeconf` variables that name the libraries GNU R links, in the order to try them.
    makeconf: &'static [&'static str],
    /// The library GNU R builds from its own sources when it uses no external one.
    own: &'static str,
}

// macOS has no `libblas.dylib` on the default search path; Accelerate's vecLib carries the
// reference Fortran interface, and it comes before the R installation's libraries (see
// `library_candidates`).
const BLAS_SEARCH: LibrarySearch = LibrarySearch {
    description: "BLAS",
    name: "blas",
    macos: &[
        "/System/Library/Frameworks/Accelerate.framework/Versions/A/Frameworks/vecLib.framework/Versions/A/libBLAS.dylib",
    ],
    makeconf: &["BLAS_LIBS"],
    own: "Rblas",
};

// An R whose BLAS carries LAPACK, as OpenBLAS does, records an empty `LAPACK_LIBS` and takes
// LAPACK from `BLAS_LIBS`, so those are candidates too; a library without every routine is
// passed over.
const LAPACK_SEARCH: LibrarySearch = LibrarySearch {
    description: "LAPACK",
    name: "lapack",
    macos: &[
        "/System/Library/Frameworks/Accelerate.framework/Versions/A/Frameworks/vecLib.framework/Versions/A/libLAPACK.dylib",
    ],
    makeconf: &["LAPACK_LIBS", "BLAS_LIBS"],
    own: "Rlapack",
};

fortran_library!(Blas, BLAS_SEARCH, {
    dtrsm: fn(Text, Text, Text, Text, Integer, Integer, Double, Double, Integer, DoubleOut, Integer, TextLength, TextLength, TextLength, TextLength);
    dgemm: fn(Text, Text, Integer, Integer, Integer, Double, Double, Integer, Double, Integer, Double, DoubleOut, Integer, TextLength, TextLength);
    dgemv: fn(Text, Integer, Integer, Double, Double, Integer, Double, Integer, Double, DoubleOut, Integer, TextLength);
    dsyrk: fn(Text, Text, Integer, Integer, Double, Double, Integer, Double, DoubleOut, Integer, TextLength, TextLength);
    zgemm: fn(Text, Text, Integer, Integer, Integer, Complex, Complex, Integer, Complex, Integer, Complex, ComplexOut, Integer, TextLength, TextLength);
    dnrm2: fn(Integer, Double, Integer) -> f64;
    ddot: fn(Integer, Double, Integer, Double, Integer) -> f64;
    dasum: fn(Integer, Double, Integer) -> f64;
    daxpy: fn(Integer, Double, Double, Integer, DoubleOut, Integer);
    dscal: fn(Integer, Double, DoubleOut, Integer);
});

fortran_library!(Lapack, LAPACK_SEARCH, {
    ilaver: fn(IntegerOut, IntegerOut, IntegerOut);
    dgesv: fn(Integer, Integer, DoubleOut, Integer, IntegerOut, DoubleOut, Integer, IntegerOut);
    dgetrf: fn(Integer, Integer, DoubleOut, Integer, IntegerOut, IntegerOut);
    dgecon: fn(Text, Integer, Double, Integer, Double, DoubleOut, DoubleOut, IntegerOut, IntegerOut, TextLength);
    dlange: fn(Text, Integer, Integer, Double, Integer, DoubleOut, TextLength) -> f64;
    dtrcon: fn(Text, Text, Text, Integer, Double, Integer, DoubleOut, DoubleOut, IntegerOut, IntegerOut, TextLength, TextLength, TextLength);
    dpotrf: fn(Text, Integer, DoubleOut, Integer, IntegerOut, TextLength);
    dpotri: fn(Text, Integer, DoubleOut, Integer, IntegerOut, TextLength);
    dpstrf: fn(Text, Integer, DoubleOut, Integer, IntegerOut, IntegerOut, Double, DoubleOut, IntegerOut, TextLength);
    dgeqp3: fn(Integer, Integer, DoubleOut, Integer, IntegerOut, DoubleOut, DoubleOut, Integer, IntegerOut);
    dormqr: fn(Text, Text, Integer, Integer, Integer, Double, Integer, Double, DoubleOut, Integer, DoubleOut, Integer, IntegerOut, TextLength, TextLength);
    dtrtrs: fn(Text, Text, Text, Integer, Integer, Double, Integer, DoubleOut, Integer, IntegerOut, TextLength, TextLength, TextLength);
    dgesdd: fn(Text, Integer, Integer, DoubleOut, Integer, DoubleOut, DoubleOut, Integer, DoubleOut, Integer, DoubleOut, Integer, IntegerOut, IntegerOut, TextLength);
    dsyevr: fn(Text, Text, Text, Integer, DoubleOut, Integer, Double, Double, Integer, Integer, Double, IntegerOut, DoubleOut, DoubleOut, Integer, IntegerOut, DoubleOut, Integer, IntegerOut, Integer, IntegerOut, TextLength, TextLength, TextLength);
    dgeev: fn(Text, Text, Integer, DoubleOut, Integer, DoubleOut, DoubleOut, DoubleOut, Integer, DoubleOut, Integer, DoubleOut, Integer, IntegerOut, TextLength, TextLength);
    zgesv: fn(Integer, Integer, ComplexOut, Integer, IntegerOut, ComplexOut, Integer, IntegerOut);
    zgetrf: fn(Integer, Integer, ComplexOut, Integer, IntegerOut, IntegerOut);
    zgecon: fn(Text, Integer, Complex, Integer, Double, DoubleOut, ComplexOut, DoubleOut, IntegerOut, TextLength);
    zlange: fn(Text, Integer, Integer, Complex, Integer, DoubleOut, TextLength) -> f64;
    ztrcon: fn(Text, Text, Text, Integer, Complex, Integer, DoubleOut, ComplexOut, DoubleOut, IntegerOut, TextLength, TextLength, TextLength);
    zgeqp3: fn(Integer, Integer, ComplexOut, Integer, IntegerOut, ComplexOut, ComplexOut, Integer, DoubleOut, IntegerOut);
    zunmqr: fn(Text, Text, Integer, Integer, Integer, Complex, Integer, Complex, ComplexOut, Integer, ComplexOut, Integer, IntegerOut, TextLength, TextLength);
    ztrtrs: fn(Text, Text, Text, Integer, Integer, Complex, Integer, ComplexOut, Integer, IntegerOut, TextLength, TextLength, TextLength);
    zgesdd: fn(Text, Integer, Integer, ComplexOut, Integer, DoubleOut, ComplexOut, Integer, ComplexOut, Integer, ComplexOut, Integer, DoubleOut, IntegerOut, IntegerOut, TextLength);
    zheev: fn(Text, Text, Integer, ComplexOut, Integer, DoubleOut, ComplexOut, Integer, DoubleOut, IntegerOut, TextLength, TextLength);
    zgeev: fn(Text, Text, Integer, ComplexOut, Integer, ComplexOut, ComplexOut, Integer, ComplexOut, Integer, ComplexOut, Integer, DoubleOut, IntegerOut, TextLength, TextLength);
});

/// The level 1 routines LINPACK is written in, over whole slices.
impl Blas {
    fn nrm2(&self, x: &[f64]) -> f64 {
        // SAFETY: the routine reads `x.len()` doubles from `x`.
        unsafe { (self.dnrm2)(&(x.len() as i32), x.as_ptr(), &1) }
    }

    fn dot(&self, x: &[f64], y: &[f64]) -> f64 {
        let count = x.len().min(y.len()) as i32;
        // SAFETY: the routine reads `count` doubles from each slice.
        unsafe { (self.ddot)(&count, x.as_ptr(), &1, y.as_ptr(), &1) }
    }

    fn asum(&self, x: &[f64]) -> f64 {
        // SAFETY: the routine reads `x.len()` doubles from `x`.
        unsafe { (self.dasum)(&(x.len() as i32), x.as_ptr(), &1) }
    }

    fn axpy(&self, alpha: f64, x: &[f64], y: &mut [f64]) {
        let count = x.len().min(y.len()) as i32;
        // SAFETY: the routine reads `count` doubles from `x` and updates `count` in `y`.
        unsafe { (self.daxpy)(&count, &alpha, x.as_ptr(), &1, y.as_mut_ptr(), &1) }
    }

    fn scal(&self, alpha: f64, x: &mut [f64]) {
        // SAFETY: the routine scales `x.len()` doubles in place.
        unsafe { (self.dscal)(&(x.len() as i32), &alpha, x.as_mut_ptr(), &1) }
    }
}

static BLAS: OnceLock<Result<Blas, String>> = OnceLock::new();
static LAPACK: OnceLock<Result<Lapack, String>> = OnceLock::new();

fn blas() -> R<DirectFortran<Blas>> {
    // SAFETY: opening a library and reading its symbols has no preconditions.
    let library = BLAS.get_or_init(|| unsafe { Blas::open() });
    library
        .as_ref()
        .map(DirectFortran::new)
        .map_err(|message| error(message.clone()))
}

fn lapack() -> R<DirectFortran<Lapack>> {
    // SAFETY: as for `blas`.
    let library = LAPACK.get_or_init(|| unsafe {
        // A LAPACK needs a BLAS, and the loader satisfies that dependency with a library already
        // loaded under its soname, also where its search path holds none (a LAPACK in a directory
        // of its own beside its BLAS). A BLAS that does not load leaves LAPACK to bring its own;
        // the operations that need BLAS report the failure.
        BLAS.get_or_init(|| Blas::open());
        Lapack::open()
    });
    library
        .as_ref()
        .map(DirectFortran::new)
        .map_err(|message| error(message.clone()))
}

/// The file the BLAS routines came from, as the loader opened it, which `extSoftVersion()`
/// reports as GNU R does. It is `None` when no BLAS loads; the operations that need one report
/// why.
pub fn blas_library_path() -> Option<String> {
    // SAFETY: as for `blas`.
    let library = BLAS.get_or_init(|| unsafe { Blas::open() }).as_ref().ok()?;
    platform::library_path(library.ddot as *const c_void)
}

thread_local! {
    static DIRECT_FORTRAN_DEPTH: Cell<u32> = const { Cell::new(0) };
}

/// A BLAS or LAPACK library in use by Rust code. While one is alive, `xerbla_` (the routines'
/// error handler, which R.dll exports on Windows) returns instead of raising an R error, because
/// raising one would `longjmp` over the Rust frames between here and the innermost native
/// context. Reference LAPACK then returns a negative `info`, which the caller reports itself.
struct DirectFortran<T: 'static> {
    library: &'static T,
}

impl<T> DirectFortran<T> {
    fn new(library: &'static T) -> DirectFortran<T> {
        DIRECT_FORTRAN_DEPTH.with(|depth| depth.set(depth.get() + 1));
        DirectFortran { library }
    }
}

impl<T> Deref for DirectFortran<T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.library
    }
}

impl<T> Drop for DirectFortran<T> {
    fn drop(&mut self) {
        DIRECT_FORTRAN_DEPTH.with(|depth| depth.set(depth.get().saturating_sub(1)));
    }
}

/// Whether Rust code is calling BLAS or LAPACK directly on this thread (see `DirectFortran`).
#[unsafe(no_mangle)]
pub extern "C" fn ry_direct_fortran_active() -> c_int {
    DIRECT_FORTRAN_DEPTH.with(|depth| c_int::from(depth.get() > 0))
}

/// The file names a library called `name` (as `-l` spells it) has on this platform, the
/// runtime soname first. `-l:file` names the file itself.
fn library_files(name: &str) -> Vec<String> {
    if let Some(file) = name.strip_prefix(':') {
        return vec![file.to_owned()];
    }
    let suffixes: &[&str] = if cfg!(target_os = "macos") {
        &[".dylib"]
    } else {
        &[".so.3", ".so"]
    };
    suffixes
        .iter()
        .map(|suffix| format!("lib{name}{suffix}"))
        .collect()
}

/// The files to try for a BLAS or LAPACK library, in order:
///
/// - the library by soname, which the loader looks up on its own search path, so
///   `LD_LIBRARY_PATH` stays the user's override and a distribution's R, which links `-lblas`,
///   gets the very library it links;
/// - Accelerate on macOS;
/// - each library the GNU R installation at `r_home` links, as its `etc/Makeconf` records it:
///   in that line's `-L` directories, which is where an R without a global library path finds
///   it (nixpkgs records `-L/nix/store/...-blas-3/lib -lblas`), then by soname;
/// - the library GNU R builds from its own sources, `R_HOME/lib/libRblas.so` (`.dylib`).
///
/// The installation's libraries come after the system's because the soname on the search path
/// is what a distribution's R links (`-lblas`), and R's own
/// `libRblas` and `libRlapack` are a last resort: they leave the routines' error handler
/// `xerbla_` to GNU R's `libR`, which ry exports only on Windows. On Windows the only candidate is
/// the installation's `Rblas.dll` or `Rlapack.dll` under `bin/x64`.
fn library_candidates(search: &LibrarySearch, r_home: &Path) -> Vec<String> {
    let home = platform::path_text(r_home);
    if cfg!(windows) {
        return vec![format!("{home}/bin/x64/{}.dll", search.own)];
    }
    let mut candidates: Vec<String> = Vec::new();
    let mut add = |candidate: String| {
        if !candidates.contains(&candidate) {
            candidates.push(candidate);
        }
    };
    library_files(search.name).into_iter().for_each(&mut add);
    if cfg!(target_os = "macos") {
        search
            .macos
            .iter()
            .map(|path| (*path).to_owned())
            .for_each(&mut add);
    }
    // An installation without a readable `Makeconf` names no libraries, which leaves the others.
    if let Ok(text) = std::fs::read_to_string(r_home.join("etc").join("Makeconf")) {
        let variables =
            make_assignments(&text, &home, &mut |path| std::fs::read_to_string(path).ok());
        for variable in search.makeconf {
            let value = variables.get(*variable).map_or("", String::as_str);
            let link = link_line(&expand_make(value, &variables));
            link.files.into_iter().for_each(&mut add);
            for library in &link.libraries {
                for directory in &link.directories {
                    for file in library_files(library) {
                        add(format!("{directory}/{file}"));
                    }
                }
                library_files(library).into_iter().for_each(&mut add);
            }
        }
    }
    for file in library_files(search.own) {
        add(format!("{home}/lib/{file}"));
    }
    candidates
}

/// The parts of a link line such as `-L"/opt/R/lib" -lRblas` that say where a library is.
#[derive(Debug, Default, PartialEq)]
struct LinkLine {
    /// The `-L` directories, in order.
    directories: Vec<String>,
    /// The `-l` names, in order.
    libraries: Vec<String>,
    /// Shared libraries named by absolute path.
    files: Vec<String>,
}

/// Splits a link line into words as the shell would for these lines (whitespace outside double
/// quotes separates them, and the quotes go) and keeps the words that locate a library.
fn link_line(line: &str) -> LinkLine {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quoted = false;
    for character in line.chars() {
        match character {
            '"' => quoted = !quoted,
            character if character.is_whitespace() && !quoted => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
            }
            character => word.push(character),
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    let mut link = LinkLine::default();
    let mut words = words.into_iter();
    while let Some(word) = words.next() {
        if let Some(directory) = word.strip_prefix("-L") {
            // The linker also takes the directory as the next word.
            let directory = match directory {
                "" => words.next().unwrap_or_default(),
                directory => directory.to_owned(),
            };
            if !directory.is_empty() {
                link.directories.push(directory);
            }
        } else if let Some(library) = word.strip_prefix("-l") {
            if !library.is_empty() {
                link.libraries.push(library.to_owned());
            }
        } else if Path::new(&word).is_absolute()
            && (word.ends_with(".so") || word.contains(".so.") || word.ends_with(".dylib"))
        {
            link.files.push(word);
        }
    }
    link
}

/// Opens the first candidate that loads and defines every routine `bind` looks up. A library
/// that loads without them, such as a BLAS tried for LAPACK, is passed over.
unsafe fn open_library<T>(
    candidates: &[String],
    search: &LibrarySearch,
    bind: impl Fn(*mut c_void) -> Result<T, String>,
) -> Result<T, String> {
    let mut failures: Vec<String> = Vec::new();
    let mut soname_failed = false;
    for candidate in candidates {
        let path = Path::new(candidate);
        let absolute = path.is_absolute();
        // A path that does not exist says nothing worth reporting; the loader's message for the
        // first soname it cannot find does, because it may name a dependency instead.
        if absolute && !path.exists() {
            continue;
        }
        match platform::open_library(candidate, true) {
            Ok(handle) => match bind(handle) {
                Ok(library) => return Ok(library),
                Err(message) => failures.push(format!("{candidate}: {message}")),
            },
            Err(message) if absolute || !soname_failed => {
                soname_failed |= !absolute;
                failures.push(message);
            }
            Err(_) => {}
        }
    }
    Err(missing_library_message(candidates, search, &failures))
}

/// Why no BLAS or LAPACK loaded: where ry looked, what failed, and what the user can do.
fn missing_library_message(
    candidates: &[String],
    search: &LibrarySearch,
    failures: &[String],
) -> String {
    let description = search.description;
    let fix = if cfg!(windows) {
        format!(
            "set R_HOME to a GNU R installation whose bin/x64 directory holds {}.dll",
            search.own
        )
    } else {
        let soname = library_files(search.name)
            .into_iter()
            .next()
            .unwrap_or_default();
        let variable = if cfg!(target_os = "macos") {
            "DYLD_LIBRARY_PATH"
        } else {
            "LD_LIBRARY_PATH"
        };
        format!(
            "install {description}, or start ry with {variable} set to a directory that holds \
             {soname}"
        )
    };
    let mut message = format!(
        "linear algebra needs a {description} library, and none could be loaded\n  \
         searched: {}",
        candidates.join(", ")
    );
    for failure in failures {
        message.push_str("\n  failed: ");
        message.push_str(failure);
    }
    message.push_str("\n  fix: ");
    message.push_str(&fix);
    message
}

unsafe fn library_symbol(handle: *mut c_void, name: &str) -> Result<*mut c_void, String> {
    let symbol = CStr::from_bytes_with_nul(name.as_bytes()).map_or(std::ptr::null_mut(), |name| {
        platform::library_symbol(handle, name)
    });
    if symbol.is_null() {
        return Err(format!(
            "it has no routine '{}'",
            name.trim_end_matches(['_', '\0'])
        ));
    }
    Ok(symbol)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_lines_keep_directories_libraries_and_files() {
        assert_eq!(
            link_line(r#"-L"/My R/lib" -L /opt/lib -lRblas -lgfortran -framework Accelerate"#),
            LinkLine {
                directories: vec!["/My R/lib".to_owned(), "/opt/lib".to_owned()],
                libraries: vec!["Rblas".to_owned(), "gfortran".to_owned()],
                files: Vec::new(),
            }
        );
        assert_eq!(
            link_line("/usr/lib/libopenblas.so.0 -Wl,-rpath,/x").files,
            vec!["/usr/lib/libopenblas.so.0".to_owned()]
        );
    }

    /// An R home laid out as nixpkgs lays out GNU R: `Makeconf` records where BLAS and LAPACK
    /// are, and nothing is on a global library path.
    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    fn candidates_follow_the_libraries_gnu_r_makeconf_names() {
        let home = std::env::temp_dir().join(format!("ry-linalg-home-{}", std::process::id()));
        std::fs::create_dir_all(home.join("etc")).expect("create etc");
        std::fs::write(
            home.join("etc/Makeconf"),
            "BLAS_LIBS = -L/nix/store/b-blas-3/lib -lblas\n\
             LAPACK_LIBS = -L/nix/store/l-lapack-3/lib \\\n  -llapack\n",
        )
        .expect("write Makeconf");
        let home_text = platform::path_text(&home);
        let blas = library_candidates(&BLAS_SEARCH, &home);
        let lapack = library_candidates(&LAPACK_SEARCH, &home);
        std::fs::remove_dir_all(&home).expect("remove the home");
        assert_eq!(
            blas,
            [
                "libblas.so.3".to_owned(),
                "libblas.so".to_owned(),
                "/nix/store/b-blas-3/lib/libblas.so.3".to_owned(),
                "/nix/store/b-blas-3/lib/libblas.so".to_owned(),
                format!("{home_text}/lib/libRblas.so.3"),
                format!("{home_text}/lib/libRblas.so"),
            ]
        );
        assert_eq!(
            lapack,
            [
                "liblapack.so.3".to_owned(),
                "liblapack.so".to_owned(),
                "/nix/store/l-lapack-3/lib/liblapack.so.3".to_owned(),
                "/nix/store/l-lapack-3/lib/liblapack.so".to_owned(),
                "/nix/store/b-blas-3/lib/libblas.so.3".to_owned(),
                "/nix/store/b-blas-3/lib/libblas.so".to_owned(),
                "libblas.so.3".to_owned(),
                "libblas.so".to_owned(),
                format!("{home_text}/lib/libRlapack.so.3"),
                format!("{home_text}/lib/libRlapack.so"),
            ]
        );
        // Without a `Makeconf`, the system's sonames and R's own library remain.
        assert_eq!(
            library_candidates(&BLAS_SEARCH, &home),
            [
                "libblas.so.3".to_owned(),
                "libblas.so".to_owned(),
                format!("{home_text}/lib/libRblas.so.3"),
                format!("{home_text}/lib/libRblas.so"),
            ]
        );
    }

    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    fn a_missing_library_names_where_ry_looked_and_the_fix() {
        let candidates = [
            "liblapack.so.3".to_owned(),
            "/r/lib/libRlapack.so".to_owned(),
        ];
        let message = missing_library_message(
            &candidates,
            &LAPACK_SEARCH,
            &["liblapack.so.3: cannot open shared object file".to_owned()],
        );
        assert_eq!(
            message,
            "linear algebra needs a LAPACK library, and none could be loaded\n  \
             searched: liblapack.so.3, /r/lib/libRlapack.so\n  \
             failed: liblapack.so.3: cannot open shared object file\n  \
             fix: install LAPACK, or start ry with LD_LIBRARY_PATH set to a directory that \
             holds liblapack.so.3"
        );
    }
}
