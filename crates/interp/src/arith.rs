// SPDX-License-Identifier: GPL-2.0-or-later
//
// Parts of this file are modified translations into Rust of GNU R's C sources, and keep
// their copyright notices:
//
// GNU R: src/main/complex.c (complex_asin, complex_acos, complex_atan)
//     Copyright (C) 2000-2022 The R Core Team
//     Copyright (C) 2005 The R Foundation
//     Copyright (C) 1995-1997 Robert Gentleman and Ross Ihaka
//
// Modifications Copyright (C) 2025-2026 Felix Andreas. This file is free software: you can
// redistribute it and/or modify it under the terms of the GNU General Public License as
// published by the Free Software Foundation, either version 2 of the License, or (at your
// option) any later version. It is distributed in the hope that it will be useful, but WITHOUT
// ANY WARRANTY; without even the implied warranty of MERCHANTABILITY or FITNESS FOR A
// PARTICULAR PURPOSE. See the GNU General Public License in LICENSE at the repository root.

//! Arithmetic, comparison and logic operators, the `Math` and `Summary` groups, NA tests,
//! sequences and repetition.

use {
    crate::{
        AltrepSummary,
        arrays::{self, OperatorClass},
        builtins::{Arg, BuiltinDef, Call, Generic, builtin, internal, present},
        bytecode::Arith,
        coerce::{self, coerce_vector},
        conditions,
        eval::lexical_call,
        handles::{self, Alt, Args, Cx, Gc, Integer, Local, Logical, Raw, Real, dense, safe},
        interp,
        kernels::{self, Comparison, Extremes, Integers, Reals},
        long_double::{self, LongDouble, modulus_loses_accuracy, real_integer_divide, real_modulo},
        rmath,
        system::r_at_least,
        unwind::{ArgumentReader, R, Unwind, error, missing_argument},
        values::{
            self, alloc, get_attr, length, nil, scalar_bool, scalar_integer, scalar_real, symbols,
        },
        vector_math,
    },
    heap::object::{NA_INTEGER, NA_LOGICAL, NA_REAL, Rcomplex, Sexp, SexpType, gp, is_na_real},
    smallvec::SmallVec,
};

unsafe extern "C" {
    fn expm1(x: f64) -> f64;
    fn log1p(x: f64) -> f64;
    // C99's complex functions, which GNU R calls. A `double complex` has the ABI of a struct of
    // two doubles, which `Rcomplex` is.
    fn csqrt(z: Rcomplex) -> Rcomplex;
    fn cexp(z: Rcomplex) -> Rcomplex;
    fn cpow(x: Rcomplex, y: Rcomplex) -> Rcomplex;
    fn ccos(z: Rcomplex) -> Rcomplex;
    fn csin(z: Rcomplex) -> Rcomplex;
    fn ctan(z: Rcomplex) -> Rcomplex;
    fn cacos(z: Rcomplex) -> Rcomplex;
    fn casin(z: Rcomplex) -> Rcomplex;
    fn catan(z: Rcomplex) -> Rcomplex;
    fn clog(z: Rcomplex) -> Rcomplex;
    fn ccosh(z: Rcomplex) -> Rcomplex;
    fn csinh(z: Rcomplex) -> Rcomplex;
    fn ctanh(z: Rcomplex) -> Rcomplex;
}

/// A binary operator's entry: the arity check and strict mode around the kernel for `$operation`.
macro_rules! operator {
    ($name:literal, $class:ident, $kernel:ident, $operation:path) => {
        builtin($name, -1, |call| unsafe {
            strict(call, OperatorClass::$class, |call| {
                $kernel(call, $operation)
            })
        })
        .generic(Generic::Ops)
        .reusing_first_argument()
    };
}

pub const BUILTINS: &[BuiltinDef] = &[
    internal("intToBits", 1, safe!(do_int_to_bits)),
    internal("rawToBits", 1, safe!(do_raw_to_bits)),
    internal("numToBits", 1, safe!(do_num_to_bits)),
    internal("numToInts", 1, safe!(do_num_to_ints)),
    internal("packBits", 2, safe!(do_pack_bits)),
    internal("rawShift", 2, safe!(do_raw_shift)),
    operator!("+", Arithmetic, arithmetic, Op::Add),
    operator!("-", Arithmetic, arithmetic, Op::Subtract).unary(|operand| unsafe {
        // `-1L` in a subscript runs on every iteration of a loop, so the attribute-free numeric
        // scalar negates without the argument list.
        if operand.is_altrep()
            || operand.is_array()
            || operand.length() != 1
            || operand.attrib() != nil()
        {
            return Ok(None);
        }
        match operand.kind() {
            SexpType::Integer => {
                let value = operand.slice::<i32>()[0];
                values::scalar_integer(if value == NA_INTEGER { value } else { -value }).map(Some)
            }
            SexpType::Real => values::scalar_real(-operand.slice::<f64>()[0]).map(Some),
            _ => Ok(None),
        }
    }),
    operator!("*", Arithmetic, arithmetic, Op::Multiply),
    operator!("/", Arithmetic, arithmetic, Op::Divide),
    operator!("^", Arithmetic, arithmetic, Op::Power),
    operator!("%%", Arithmetic, arithmetic, Op::Modulo),
    operator!("%/%", Arithmetic, arithmetic, Op::IntegerDivide),
    operator!("==", Comparison, comparison, Comparison::Equal),
    operator!("!=", Comparison, comparison, Comparison::NotEqual),
    operator!("<", Comparison, comparison, Comparison::Less),
    operator!(">", Comparison, comparison, Comparison::Greater),
    operator!("<=", Comparison, comparison, Comparison::LessEqual),
    operator!(">=", Comparison, comparison, Comparison::GreaterEqual),
    builtin("&", 2, |call| unsafe {
        strict(call, OperatorClass::Logic, |call| logic(call, true))
    })
    .generic(Generic::Ops)
    .reusing_first_argument(),
    builtin("|", 2, |call| unsafe {
        strict(call, OperatorClass::Logic, |call| logic(call, false))
    })
    .generic(Generic::Ops)
    .reusing_first_argument(),
    builtin("!", 1, |call| unsafe {
        strict(call, OperatorClass::Logic, |call| do_not(call))
    })
    .generic(Generic::Ops)
    .reusing_first_argument()
    .unary(|operand| unsafe {
        if operand.kind() != SexpType::Logical
            || operand.is_altrep()
            || operand.is_array()
            || operand.length() != 1
            || operand.attrib() != nil()
        {
            return Ok(None);
        }
        let value = operand.slice::<i32>()[0];
        values::scalar_logical(if value == NA_LOGICAL {
            NA_LOGICAL
        } else {
            1 - value
        })
        .map(Some)
    }),
    builtin("abs", 1, |call| unsafe { math1(call, Math::Abs) })
        .generic(Generic::Math)
        .reusing_first_argument(),
    builtin("sign", 1, |call| unsafe { math1(call, Math::Sign) })
        .generic(Generic::Math)
        .reusing_first_argument(),
    builtin("sqrt", 1, |call| unsafe { math1(call, Math::Sqrt) })
        .generic(Generic::Math)
        .reusing_first_argument(),
    builtin("floor", 1, |call| unsafe { math1(call, Math::Floor) })
        .generic(Generic::Math)
        .reusing_first_argument(),
    builtin("ceiling", 1, |call| unsafe { math1(call, Math::Ceiling) })
        .generic(Generic::Math)
        .reusing_first_argument(),
    builtin("trunc", -1, |call| unsafe { math1(call, Math::Trunc) })
        .generic(Generic::Math)
        .reusing_first_argument(),
    builtin("exp", 1, |call| unsafe { math1(call, Math::Exp) })
        .generic(Generic::Math)
        .reusing_first_argument(),
    builtin("expm1", 1, |call| unsafe { math1(call, Math::Expm1) })
        .generic(Generic::Math)
        .reusing_first_argument(),
    builtin("log1p", 1, |call| unsafe { math1(call, Math::Log1p) })
        .generic(Generic::Math)
        .reusing_first_argument(),
    builtin("log2", 1, |call| unsafe { math1(call, Math::Log2) })
        .generic(Generic::Math)
        .reusing_first_argument(),
    builtin("log10", 1, |call| unsafe { math1(call, Math::Log10) })
        .generic(Generic::Math)
        .reusing_first_argument(),
    builtin("cos", 1, |call| unsafe { math1(call, Math::Cos) })
        .generic(Generic::Math)
        .reusing_first_argument(),
    builtin("sin", 1, |call| unsafe { math1(call, Math::Sin) })
        .generic(Generic::Math)
        .reusing_first_argument(),
    builtin("tan", 1, |call| unsafe { math1(call, Math::Tan) })
        .generic(Generic::Math)
        .reusing_first_argument(),
    builtin("cospi", 1, |call| unsafe { math1(call, Math::Cospi) })
        .generic(Generic::Math)
        .reusing_first_argument(),
    builtin("sinpi", 1, |call| unsafe { math1(call, Math::Sinpi) })
        .generic(Generic::Math)
        .reusing_first_argument(),
    builtin("tanpi", 1, |call| unsafe { math1(call, Math::Tanpi) })
        .generic(Generic::Math)
        .reusing_first_argument(),
    builtin("acos", 1, |call| unsafe { math1(call, Math::Acos) })
        .generic(Generic::Math)
        .reusing_first_argument(),
    builtin("asin", 1, |call| unsafe { math1(call, Math::Asin) })
        .generic(Generic::Math)
        .reusing_first_argument(),
    builtin("atan", 1, |call| unsafe { math1(call, Math::Atan) })
        .generic(Generic::Math)
        .reusing_first_argument(),
    builtin("cosh", 1, |call| unsafe { math1(call, Math::Cosh) })
        .generic(Generic::Math)
        .reusing_first_argument(),
    builtin("sinh", 1, |call| unsafe { math1(call, Math::Sinh) })
        .generic(Generic::Math)
        .reusing_first_argument(),
    builtin("tanh", 1, |call| unsafe { math1(call, Math::Tanh) })
        .generic(Generic::Math)
        .reusing_first_argument(),
    builtin("acosh", 1, |call| unsafe { math1(call, Math::Acosh) })
        .generic(Generic::Math)
        .reusing_first_argument(),
    builtin("asinh", 1, |call| unsafe { math1(call, Math::Asinh) })
        .generic(Generic::Math)
        .reusing_first_argument(),
    builtin("atanh", 1, |call| unsafe { math1(call, Math::Atanh) })
        .generic(Generic::Math)
        .reusing_first_argument(),
    builtin("gamma", 1, |call| unsafe { math1(call, Math::Gamma) })
        .generic(Generic::Math)
        .reusing_first_argument(),
    builtin("lgamma", 1, |call| unsafe { math1(call, Math::Lgamma) })
        .generic(Generic::Math)
        .reusing_first_argument(),
    builtin("digamma", 1, |call| unsafe { math1(call, Math::Digamma) })
        .generic(Generic::Math)
        .reusing_first_argument(),
    builtin("trigamma", 1, |call| unsafe { math1(call, Math::Trigamma) })
        .generic(Generic::Math)
        .reusing_first_argument(),
    builtin("log", -1, do_log)
        .generic(Generic::Math)
        .keep_missing()
        .seen_as(SexpType::Special),
    builtin("round", -1, |call| unsafe { round_like(call, false) })
        .generic(Generic::Math)
        .keep_missing()
        .seen_as(SexpType::Special)
        .direct(direct_round),
    builtin("signif", -1, |call| unsafe { round_like(call, true) })
        .generic(Generic::Math)
        .keep_missing()
        .seen_as(SexpType::Special),
    builtin("cumsum", 1, |call| unsafe {
        cumulative(call, Cumulative::Sum)
    })
    .generic(Generic::Math),
    builtin("cumprod", 1, |call| unsafe {
        cumulative(call, Cumulative::Product)
    })
    .generic(Generic::Math),
    builtin("cummax", 1, |call| unsafe {
        cumulative(call, Cumulative::Max)
    })
    .generic(Generic::Math),
    builtin("cummin", 1, |call| unsafe {
        cumulative(call, Cumulative::Min)
    })
    .generic(Generic::Math),
    builtin("sum", -1, |call| unsafe { summary(call, Summary::Sum) }).generic(Generic::Summary),
    builtin("prod", -1, |call| unsafe {
        summary(call, Summary::Product)
    })
    .generic(Generic::Summary),
    builtin("max", -1, |call| unsafe { summary(call, Summary::Max) }).generic(Generic::Summary),
    builtin("min", -1, |call| unsafe { summary(call, Summary::Min) }).generic(Generic::Summary),
    builtin("range", -1, do_range).generic(Generic::Summary),
    builtin("all", -1, |call| unsafe { all_any(call, true) }).generic(Generic::Summary),
    builtin("any", -1, |call| unsafe { all_any(call, false) }).generic(Generic::Summary),
    internal("mean", 1, do_mean),
    builtin("is.na", 1, |call| unsafe { na_test(call, NaTest::Na) })
        .generic(Generic::Internal)
        .unary(|operand| unsafe {
            if !matches!(
                operand.kind(),
                SexpType::Logical | SexpType::Integer | SexpType::Real | SexpType::String
            ) || operand.is_altrep()
                || operand.is_array()
                || operand.length() != 1
                || operand.attrib() != nil()
            {
                return Ok(None);
            }
            let missing = match operand.kind() {
                SexpType::Logical | SexpType::Integer => operand.slice::<i32>()[0] == NA_INTEGER,
                SexpType::Real => operand.slice::<f64>()[0].is_nan(),
                SexpType::String => operand.slice::<Sexp>()[0] == values::na_string(),
                _ => return Ok(None),
            };
            values::scalar_logical(missing as i32).map(Some)
        }),
    builtin("is.nan", 1, |call| unsafe { na_test(call, NaTest::NaN) }).generic(Generic::Internal),
    builtin("is.finite", 1, |call| unsafe {
        na_test(call, NaTest::Finite)
    })
    .generic(Generic::Internal),
    builtin("is.infinite", 1, |call| unsafe {
        na_test(call, NaTest::Infinite)
    })
    .generic(Generic::Internal),
    builtin("anyNA", -1, do_any_na).generic(Generic::Internal),
    builtin(":", 2, do_colon),
    builtin("seq_len", 1, do_seq_len).unary(handles::safe_unary!(unary_seq_len)),
    builtin("seq_along", 1, do_seq_along),
    builtin("seq.int", -1, do_seq_int).generic(Generic::Internal),
    builtin("rep", -1, do_rep)
        .generic(Generic::Internal)
        .keep_missing()
        .seen_as(SexpType::Special),
    internal("rep.int", 2, do_rep_int).generic(Generic::Internal),
    internal("rep_len", 2, do_rep_len).generic(Generic::Internal),
    internal("atan2", 2, |call| unsafe { do_atan2(call) }),
    internal("choose", 2, |call| unsafe { math2(call, rmath::choose) }),
    internal("lchoose", 2, |call| unsafe { math2(call, rmath::lchoose) }),
    internal("beta", 2, |call| unsafe { math2(call, rmath::beta) }),
    internal("lbeta", 2, |call| unsafe { math2(call, rmath::lbeta) }),
    internal("bitwiseAnd", 2, |call| unsafe {
        bitwise(call, Some("bitwAnd"), |a, b| a & b)
    }),
    internal("bitwiseOr", 2, |call| unsafe {
        bitwise(call, Some("bitwOr"), |a, b| a | b)
    }),
    internal("bitwiseXor", 2, |call| unsafe {
        bitwise(call, Some("bitwXor"), |a, b| a ^ b)
    }),
    internal("bitwiseNot", 1, do_bitw_not),
    internal("bitwiseShiftL", 2, |call| unsafe {
        bitwise(call, None, |a, b| match u32::try_from(b) {
            Ok(shift) if shift <= 31 => ((a as u32) << shift) as i32,
            _ => NA_INTEGER,
        })
    }),
    internal("bitwiseShiftR", 2, |call| unsafe {
        bitwise(call, None, |a, b| match u32::try_from(b) {
            Ok(shift) if shift <= 31 => ((a as u32) >> shift) as i32,
            _ => NA_INTEGER,
        })
    }),
    builtin("xtfrm", 1, |call| unsafe {
        // GNU R's `xtfrm.default` ranks a raw vector, and `rank` refuses a bare one.
        let x = call.arg(0);
        if x.kind() == SexpType::Raw && !x.is_object() {
            return Err(error("raw vectors cannot be sorted"));
        }
        if matches!(x.kind(), SexpType::Integer | SexpType::Real) && !x.is_object() {
            return Ok(x);
        }
        // Without a method, GNU R falls back to the closure `xtfrm.default`, which ranks
        // anything that is not numeric, so character and logical vectors sort by rank.
        let quoted = values::call(symbols().quote, &[x])?;
        let fallback = values::call(values::install("xtfrm.default")?, &[quoted])?;
        crate::eval::eval(fallback, values::base_namespace())
    })
    .generic(Generic::Internal),
    builtin("Re", 1, |call| unsafe { complex_part(call, 0) }).generic(Generic::Complex),
    builtin("Im", 1, |call| unsafe { complex_part(call, 1) }).generic(Generic::Complex),
    builtin("Mod", 1, |call| unsafe { complex_part(call, 2) }).generic(Generic::Complex),
    builtin("Arg", 1, |call| unsafe { complex_part(call, 3) }).generic(Generic::Complex),
    builtin("Conj", 1, |call| unsafe { complex_part(call, 4) }).generic(Generic::Complex),
    internal("complex", 3, do_complex),
    internal("polyroot", 1, do_polyroot),
    internal("pmin", -1, do_parallel_min),
    internal("pmax", -1, do_parallel_max),
    internal("cumall", 1, |call| Ok(call.arg(0))),
    internal("tabulate", 2, do_tabulate),
    internal("which", 1, do_which),
    internal("which.max", 1, |call| unsafe { which_extreme(call, true) }),
    internal("which.min", 1, |call| unsafe { which_extreme(call, false) }),
    internal("trunc", -1, |call| unsafe { math1(call, Math::Trunc) }),
    internal("is.unsorted", 3, do_is_unsorted),
    internal("compareNumericVersion", 2, do_compare_numeric_version),
    internal("colSums", 4, |call| unsafe {
        margin_sums(call, false, false)
    }),
    internal("colMeans", 4, |call| unsafe {
        margin_sums(call, false, true)
    }),
    internal("rowSums", 4, |call| unsafe {
        margin_sums(call, true, false)
    }),
    internal("rowMeans", 4, |call| unsafe {
        margin_sums(call, true, true)
    }),
    internal("findInterval", -1, do_find_interval),
    internal("pretty", 8, do_pretty),
    internal("sequence", -1, do_sequence),
    internal("bincode", 4, do_bincode),
];

fn do_int_to_bits<'s>(context: &mut Cx<'s>, arguments: &Args<'_, 's>) -> R<Local<'s>> {
    let integers = handles::integer_vector(context, arguments.value(0))?;
    let mut result = context.alloc::<Raw>(integers.len() * 32)?;
    let bits = result.as_mut_slice();
    for (index, value) in integers.as_slice(context).iter().enumerate() {
        for bit in 0..32 {
            bits[index * 32 + bit] = ((*value as u32 >> bit) & 1) as u8;
        }
    }
    Ok(result.finish().value())
}

fn do_raw_to_bits<'s>(context: &mut Cx<'s>, arguments: &Args<'_, 's>) -> R<Local<'s>> {
    let Some(raw) = dense::<Raw>(context, arguments.value(0))? else {
        return Err(error("argument 'x' must be a raw vector"));
    };
    let mut result = context.alloc::<Raw>(raw.len() * 8)?;
    let bits = result.as_mut_slice();
    for (index, value) in raw.as_slice(context).iter().enumerate() {
        for bit in 0..8 {
            bits[index * 8 + bit] = (value >> bit) & 1;
        }
    }
    Ok(result.finish().value())
}

fn do_num_to_bits<'s>(context: &mut Cx<'s>, arguments: &Args<'_, 's>) -> R<Local<'s>> {
    let reals = handles::coerce(context, arguments.value(0), SexpType::Real)?;
    let Some(reals) = dense::<Real>(context, reals)? else {
        return Err(error("argument 'x' must be a numeric vector"));
    };
    let mut result = context.alloc::<Raw>(reals.len() * 64)?;
    let bits = result.as_mut_slice();
    for (index, value) in reals.as_slice(context).iter().enumerate() {
        let word = value.to_bits();
        for bit in 0..64 {
            bits[index * 64 + bit] = ((word >> bit) & 1) as u8;
        }
    }
    Ok(result.finish().value())
}

fn do_num_to_ints<'s>(context: &mut Cx<'s>, arguments: &Args<'_, 's>) -> R<Local<'s>> {
    let reals = handles::coerce(context, arguments.value(0), SexpType::Real)?;
    let Some(reals) = dense::<Real>(context, reals)? else {
        return Err(error("argument 'x' must be a numeric vector"));
    };
    let mut result = context.alloc::<Integer>(reals.len() * 2)?;
    let halves = result.as_mut_slice();
    for (index, value) in reals.as_slice(context).iter().enumerate() {
        let word = value.to_bits();
        halves[index * 2] = word as u32 as i32;
        halves[index * 2 + 1] = (word >> 32) as u32 as i32;
    }
    Ok(result.finish().value())
}

fn do_raw_shift<'s>(context: &mut Cx<'s>, arguments: &Args<'_, 's>) -> R<Local<'s>> {
    let shift = handles::integer_scalar_warning(context, arguments.value(1))?;
    let Some(raw) = dense::<Raw>(context, arguments.value(0))? else {
        return Err(error("argument 'x' must be a raw vector"));
    };
    if !(-8..=8).contains(&shift) {
        return Err(error("argument 'n' must be a small integer"));
    }
    // The result is a copy of `x`, so it keeps its names and other attributes.
    let mut result = handles::shallow_duplicate(context, raw)?;
    for value in result.as_mut_slice() {
        *value = if shift >= 0 {
            ((*value as u32) << shift) as u8
        } else {
            *value >> -shift
        };
    }
    Ok(result.finish().value())
}

/// `compareNumericVersion(x, y)`: -1, 0 or 1 per pair of versions, `NA` for an empty one.
unsafe fn do_compare_numeric_version(call: &Call<'_>) -> R<Sexp> {
    let left = call.arg(0);
    let right = call.arg(1);
    let left_count = length(left);
    let right_count = length(right);
    let count = if left_count == 0 || right_count == 0 {
        0
    } else {
        left_count.max(right_count)
    };
    let result = alloc(SexpType::Integer, count)?;
    for index in 0..count {
        let a = coerce_vector(left.element(index % left_count), SexpType::Integer)?;
        let b = coerce_vector(right.element(index % right_count), SexpType::Integer)?;
        let (a, b) = (values::ints(a), values::ints(b));
        values::ints_mut(result)[index] = if a.is_empty() || b.is_empty() {
            NA_INTEGER
        } else {
            match a.cmp(b) {
                std::cmp::Ordering::Less => -1,
                std::cmp::Ordering::Equal => 0,
                std::cmp::Ordering::Greater => 1,
            }
        };
    }
    Ok(result)
}

/// `colSums(x, n, p, na.rm)` and friends over an `n` by `p` matrix.
unsafe fn margin_sums(call: &Call<'_>, rows: bool, mean: bool) -> R<Sexp> {
    let matrix = values::materialize(call.arg(0))?;
    let row_count = crate::random::vector_size(call.arg(1))?;
    if row_count < 0 {
        return Err(error("invalid 'n' argument"));
    }
    let col_count = crate::random::vector_size(call.arg(2))?;
    if col_count < 0 {
        return Err(error("invalid 'p' argument"));
    }
    let na_rm = values::as_logical_scalar(call.arg(3));
    if na_rm == NA_LOGICAL {
        return Err(error("invalid 'na.rm' argument"));
    }
    let (row_count, col_count, na_rm) = (row_count as usize, col_count as usize, na_rm == 1);
    // GNU R 4.6 sums complex matrices too.
    let complex = matrix.kind() == SexpType::Complex && crate::system::r_at_least(4, 6);
    if !complex
        && !matches!(
            matrix.kind(),
            SexpType::Logical | SexpType::Integer | SexpType::Real
        )
    {
        return Err(error(if crate::system::r_at_least(4, 6) {
            "'x' must be numeric or complex"
        } else {
            "'x' must be numeric"
        }));
    }
    if (row_count as f64) * (col_count as f64) > length(matrix) as f64 {
        return Err(error("'x' is too short"));
    }
    let outer = if rows { row_count } else { col_count };
    let inner = if rows { col_count } else { row_count };
    if complex {
        let data = values::complexes(matrix);
        let mut totals = vec![(LongDouble::ZERO, LongDouble::ZERO, 0usize); outer];
        for along in 0..inner {
            for (position, total) in totals.iter_mut().enumerate() {
                let index = if rows {
                    position + along * row_count
                } else {
                    along + position * row_count
                };
                let value = data[index];
                if na_rm && (value.r.is_nan() || value.i.is_nan()) {
                    continue;
                }
                total.0 += value.r;
                total.1 += value.i;
                total.2 += 1;
            }
        }
        let result = alloc(SexpType::Complex, outer)?;
        for (slot, (real, imaginary, counted)) in
            values::complexes_mut(result).iter_mut().zip(totals)
        {
            *slot = if mean {
                Rcomplex {
                    r: (real / counted).to_f64(),
                    i: (imaginary / counted).to_f64(),
                }
            } else {
                Rcomplex {
                    r: real.to_f64(),
                    i: imaginary.to_f64(),
                }
            };
        }
        return Ok(result);
    }
    let result = alloc(SexpType::Real, outer)?;
    let finish = |total: LongDouble, counted: usize| {
        if mean {
            (total / counted).to_f64()
        } else {
            total.to_f64()
        }
    };
    // The x87 kernels give every finite row or column; the loop below redoes the others, whose
    // NaN and infinities follow `na.rm`.
    let mut done = vec![false; outer];
    if matrix.kind() == SexpType::Real && row_count.checked_mul(col_count) == Some(length(matrix)) {
        let data = values::reals(matrix);
        let output = values::reals_mut(result);
        let divisor = if mean { inner } else { 1 };
        if rows {
            done = long_double::finite_row_means(data, row_count, divisor, output);
            done.resize(outer, false);
        } else {
            done = long_double::finite_column_means(data, row_count, divisor, output);
        }
    } else if matches!(matrix.kind(), SexpType::Logical | SexpType::Integer)
        && row_count.checked_mul(col_count) == Some(length(matrix))
    {
        // Integer totals are exact in a 64-bit significand, which is all a long double adds.
        let data = values::ints(matrix);
        let output = values::reals_mut(result);
        let mut totals = vec![0i64; outer];
        let mut missing = vec![false; outer];
        if row_count > 0 {
            for (column, values) in data.chunks_exact(row_count).enumerate() {
                if rows {
                    for (row, &value) in values.iter().enumerate() {
                        if value == NA_INTEGER {
                            missing[row] = true;
                        } else {
                            totals[row] += i64::from(value);
                        }
                    }
                } else {
                    let mut total = 0i64;
                    for &value in values {
                        missing[column] |= value == NA_INTEGER;
                        total += i64::from(value);
                    }
                    totals[column] = total;
                }
            }
        }
        for position in 0..outer {
            if !missing[position] {
                output[position] = finish(LongDouble::from_i64(totals[position]), inner);
                done[position] = true;
            }
        }
    }
    for (position, &finished) in done.iter().enumerate() {
        if finished {
            continue;
        }
        let mut total = LongDouble::ZERO;
        let mut counted = 0usize;
        for along in 0..inner {
            let index = if rows {
                position + along * row_count
            } else {
                along + position * row_count
            };
            let value = real_at(matrix, index);
            if value.is_nan() && na_rm {
                continue;
            }
            total += value;
            counted += 1;
        }
        values::reals_mut(result)[position] = finish(total, counted);
    }
    Ok(result)
}

/// `findInterval(vec, x, rightmost.closed, all.inside, left.open)`, plus `checkNA` from R 4.4 on,
/// which only lets GNU R skip its NA scan, so the answer does not depend on it.
unsafe fn do_find_interval(call: &Call<'_>) -> R<Sexp> {
    let breaks = values::reals(call.arg(0)).to_vec();
    let points = call.arg(1);
    let rightmost_closed = values::strict_flag(call.arg(2), call.call)?;
    let all_inside = values::strict_flag(call.arg(3), call.call)?;
    let left_open = values::strict_flag(call.arg(4), call.call)?;
    let result = alloc(SexpType::Integer, length(points))?;
    for index in 0..length(points) {
        let value = values::reals(points)[index];
        values::ints_mut(result)[index] = if value.is_nan() {
            NA_INTEGER
        } else {
            find_interval(&breaks, value, rightmost_closed, all_inside, left_open).0
        };
    }
    Ok(result)
}

/// The interval of the sorted `knots` holding `x`, shared with the C API's `findInterval2`:
/// the number of knots at or below `x`, or strictly below it when `left_open`, so 0 means left
/// of the knots and `knots.len()` right of them. `rightmost_closed` moves `x` equal to the
/// last knot (the first when `left_open`) into the last (first) interval, and `all_inside`
/// clamps to 1 and `len - 1`. The second value is `mflag`: -1 left of the knots, 1 right of
/// them and 0 inside, before any clamping. An empty `knots` has no inside, so every point
/// stays in interval 0.
pub fn find_interval(
    knots: &[f64],
    x: f64,
    rightmost_closed: bool,
    all_inside: bool,
    left_open: bool,
) -> (i32, i32) {
    let n = knots.len();
    if n == 0 {
        return (0, 0);
    }
    let (first, last) = (knots[0], knots[n - 1]);
    let count = if left_open {
        knots.partition_point(|&knot| knot < x)
    } else {
        knots.partition_point(|&knot| knot <= x)
    } as i32;
    let n = n as i32;
    if count == 0 {
        let inside = all_inside || (left_open && rightmost_closed && x == first);
        return (inside as i32, -1);
    }
    if count == n {
        let inside = all_inside || (!left_open && rightmost_closed && x == last);
        return (if inside { n - 1 } else { n }, 1);
    }
    (count, 0)
}

/// `pretty(lo, up, n, min.n, shrink.sml, c(high.u.bias, u5.bias, f.min), eps.correct, bounds)`:
/// GNU R's rule for round tick values covering `[lo, up]` in about `n` steps.
unsafe fn do_pretty(call: &Call<'_>) -> R<Sexp> {
    let finite = |index: usize, name: &str| -> R<f64> {
        let value = values::as_real_scalar_warning(call.arg(index))?;
        if value.is_finite() {
            Ok(value)
        } else {
            Err(error(format!("invalid '{name}' argument")))
        }
    };
    let low = finite(0, "l")?;
    let high = finite(1, "u")?;
    let count = values::as_integer_scalar_warning(call.arg(2))?;
    if count < 0 {
        return Err(error("invalid 'n' argument"));
    }
    let min_count = values::as_integer_scalar_warning(call.arg(3))?;
    if !(0..=count).contains(&min_count) {
        return Err(error("invalid 'min.n' argument"));
    }
    let shrink = finite(4, "shrink.sml")?;
    if shrink <= 0.0 {
        return Err(error("invalid 'shrink.sml' argument"));
    }
    let biases = coerce_vector(call.arg(5), SexpType::Real)?;
    let bias = |index: usize, name: &str, zero_allowed: bool| -> R<f64> {
        match values::reals(biases).get(index) {
            Some(&value) if value.is_finite() && (value > 0.0 || zero_allowed && value == 0.0) => {
                Ok(value)
            }
            _ => Err(error(format!("invalid '{name}' argument"))),
        }
    };
    let high_bias = bias(0, "high.u.bias", true)?;
    let five_bias = bias(1, "u5.bias", true)?;
    // GNU R before 4.2 passes no smallest factor.
    let smallest_factor = if length(biases) > 2 {
        bias(2, "f.min", false)?
    } else {
        20.0
    };
    let eps_correction = values::as_integer_scalar_warning(call.arg(6))?;
    if !(0..=2).contains(&eps_correction) {
        return Err(error("'eps.correct' must be 0, 1, or 2"));
    }
    let bounds = match values::as_logical_scalar(call.arg(7)) {
        NA_LOGICAL => return Err(error("'bounds' must be TRUE or FALSE")),
        flag => flag != 0,
    };
    let result = pretty(
        low,
        high,
        count,
        min_count,
        shrink,
        [high_bias, five_bias, smallest_factor],
        eps_correction,
        bounds,
    );
    for message in result.warnings {
        crate::conditions::warning(message)?;
    }
    if bounds {
        return values::named_list(&[
            ("l", scalar_real(result.low)?),
            ("u", scalar_real(result.high)?),
            ("n", scalar_integer(result.count)?),
        ]);
    }
    values::named_list(&[
        ("ns", scalar_real(result.low)?),
        ("nu", scalar_real(result.high)?),
        ("n", scalar_integer(result.count)?),
        ("unit", scalar_real(result.unit)?),
    ])
}

/// The outcome of [`pretty`]: with `bounds`, `low` and `high` are the covering bounds, otherwise
/// they are the bounds in units of `unit`.
pub struct Pretty {
    pub low: f64,
    pub high: f64,
    pub count: i32,
    pub unit: f64,
    /// GNU R's warnings about a range it had to clamp into the double range.
    pub warnings: Vec<String>,
}

/// The step size is kept at most this factor below the largest double, so that a few steps
/// beyond the range stay finite.
const LARGEST_CELL_FACTOR: f64 = 1.25;

/// Unit counts within this fraction of an integer count as that integer.
const SNAP: f64 = 1e-10;

/// The rounding behind `pretty()`, axis ticks and the C API's `R_pretty`: about `count`
/// intervals of 1, 2 or 5 times a power of ten that cover `[low, high]`. The step is never below
/// `smallest_factor` times the smallest normal double.
#[allow(clippy::too_many_arguments)]
pub fn pretty(
    low: f64,
    high: f64,
    count: i32,
    min_count: i32,
    shrink: f64,
    [high_bias, five_bias, smallest_factor]: [f64; 3],
    eps_correction: i32,
    bounds: bool,
) -> Pretty {
    let range = high - low;
    let mut warnings = Vec::new();
    let mut cell;
    let small;
    if range == 0.0 && high == 0.0 {
        cell = 1.0;
        small = true;
    } else {
        cell = low.abs().max(high.abs());
        let bias = 1.0
            + if five_bias >= 1.5 * high_bias + 0.5 {
                1.0 / (1.0 + high_bias)
            } else {
                1.5 / (1.0 + five_bias)
            };
        // The tolerance is formed before it scales the range, so a huge range cannot overflow.
        let tolerance = bias * count.max(1) as f64 * f64::EPSILON;
        small = range < cell * tolerance * 3.0;
    }
    if small {
        if cell > 10.0 {
            cell = 9.0 + cell / 10.0;
        }
        cell *= shrink;
        if min_count > 1 {
            cell /= min_count as f64;
        }
    } else {
        cell = range;
        if range.is_finite() {
            if count > 1 {
                cell /= count as f64;
            }
        } else if count < 2 {
            warnings.push(format!(
                "R_pretty(): infinite range; *ndiv={count}, should have ndiv >= 2"
            ));
        } else {
            // The range overflows, so each bound is divided before they are subtracted.
            cell = high / count as f64 - low / count as f64;
        }
    }
    let smallest = match smallest_factor * f64::MIN_POSITIVE {
        0.0 => f64::MIN_POSITIVE,
        smallest => smallest,
    };
    let largest = f64::MAX / LARGEST_CELL_FACTOR;
    if cell < smallest {
        if cell > 0.0 {
            warnings.push(format!(
                "R_pretty(): very small range 'cell'={}, increased to {}",
                crate::format::c_general(cell, 3, false),
                crate::format::format_g(smallest)
            ));
        }
        cell = smallest;
    } else if cell > largest {
        warnings.push(format!(
            "R_pretty(): very large range 'cell'={}, decreased to {}",
            crate::format::c_general(cell, 3, false),
            crate::format::format_g(largest)
        ));
        cell = largest;
    }
    let base = 10f64.powf(cell.log10().floor());
    let mut unit = base;
    if 2.0 * base - cell < high_bias * (cell - unit) {
        unit = 2.0 * base;
        if 5.0 * base - cell < five_bias * (cell - unit) {
            unit = 5.0 * base;
            if 10.0 * base - cell < high_bias * (cell - unit) {
                unit = 10.0 * base;
            }
        }
    }
    let mut start = (low / unit + SNAP).floor();
    let mut end = (high / unit - SNAP).ceil();
    // The eps correction widens the bounds outward by one rounding step, so that a bound a
    // rounding error past a multiple of the unit does not cost a whole extra step.
    let (mut covered_low, mut covered_high) = (low, high);
    if eps_correction != 0 && (eps_correction > 1 || !small) {
        covered_low = if low < 0.0 {
            low * (1.0 + f64::EPSILON)
        } else if low > 0.0 {
            low * (1.0 - f64::EPSILON)
        } else {
            -unit.min(f64::MIN_POSITIVE)
        };
        covered_high = if high < 0.0 {
            high * (1.0 - f64::EPSILON)
        } else if high > 0.0 {
            // Widening the largest doubles would overflow.
            if high < f64::MAX * (1.0 - f64::EPSILON / 2.0) {
                high * (1.0 + f64::EPSILON)
            } else {
                high
            }
        } else {
            unit.min(f64::MIN_POSITIVE)
        };
    }
    while start * unit > covered_low + SNAP * unit {
        start -= 1.0;
    }
    // GNU R loops on these unguarded, so a NaN unit would never leave them.
    while !(start * unit).is_finite() && start < 0.0 {
        start += 1.0;
    }
    while end * unit < covered_high - SNAP * unit {
        end += 1.0;
    }
    while !(end * unit).is_finite() && end > 0.0 {
        end -= 1.0;
    }
    let mut steps = (0.5 + end - start) as i32;
    if steps < min_count {
        let missing = min_count - steps;
        let (half, rest) = ((missing / 2) as f64, (missing % 2) as f64);
        // A range that starts or ends at zero on a whole unit keeps that end and grows away
        // from it.
        if low == 0.0 && start == 0.0 && high != 0.0 {
            end += missing as f64;
        } else if high == 0.0 && end == 0.0 && low != 0.0 {
            start -= missing as f64;
        } else if start >= 0.0 {
            end += half;
            start -= half + rest;
        } else {
            start -= half;
            end += half + rest;
        }
        steps = min_count;
    }
    if !bounds {
        return Pretty {
            low: start,
            high: end,
            count: steps,
            unit,
            warnings,
        };
    }
    if start * unit < covered_low {
        covered_low = start * unit;
    }
    if end * unit > covered_high {
        covered_high = end * unit;
    }
    Pretty {
        low: covered_low,
        high: covered_high,
        count: steps,
        unit,
        warnings,
    }
}

/// `sequence(nvec, from, by)`, plus R 4.4's `recycle`: `TRUE` recycles all three to the longest,
/// and `0L` (the argument was not given) keeps the old behavior, recycling only `from` and `by`
/// to `nvec`, with a warning when that drops elements.
unsafe fn do_sequence(call: &Call<'_>) -> R<Sexp> {
    let integers = |argument: Sexp| {
        let vector = coerce_vector(argument, SexpType::Integer)?;
        crate::heap().root(vector);
        R::Ok(vector)
    };
    let (lengths, from, by) = (
        integers(call.arg(0))?,
        integers(call.arg(1))?,
        integers(call.arg(2))?,
    );
    let recycle_argument = call.arg(3);
    // R 4.6 and later pass `recycle`, as an integer when the caller left it missing.
    let maybe_warn = call.len() > 3 && recycle_argument.kind() != SexpType::Logical;
    let recycle = call.len() > 3
        && recycle_argument.kind() == SexpType::Logical
        && values::as_logical_scalar(recycle_argument) == 1;
    let (lengths, from, by) = (values::ints(lengths), values::ints(from), values::ints(by));
    if lengths.is_empty() {
        return values::integer_vector(&[]);
    }
    for (values, name) in [(from, "from"), (by, "by")] {
        if values.is_empty() {
            if recycle {
                return values::integer_vector(&[]);
            }
            let message = if crate::system::r_at_least(4, 6) {
                format!(
                    "'{name}' has length 0, but not 'nvec'; 'recycle = TRUE' returns empty here"
                )
            } else {
                format!("'{name}' has length 0, but not 'lengths'")
            };
            return Err(crate::unwind::error(message));
        }
    }
    let mut total = lengths.len().max(from.len()).max(by.len());
    if !recycle && lengths.len() < total {
        // GNU R warns about the coming default at most once per session.
        static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if maybe_warn && !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            crate::conditions::warning(format!(
                "length(nvec) {} < {total} = max(length(from), length(by)) -- future R`s \
                 default 'recycle = TRUE' will recycle 'nvec'",
                lengths.len()
            ))?;
        }
        total = lengths.len();
    }
    if lengths
        .iter()
        .any(|&count| count == NA_INTEGER || count < 0)
    {
        let name = if crate::system::r_at_least(4, 6) {
            "nvec"
        } else {
            "lengths"
        };
        return Err(crate::unwind::error(format!(
            "'{name}' must be a vector of non-negative integers"
        )));
    }
    let runs = (0..total).map(|index| {
        (
            lengths[index % lengths.len()],
            from[index % from.len()],
            by[index % by.len()],
        )
    });
    let mut size = 0usize;
    for (count, start, step) in runs.clone() {
        if count != 0 && start == NA_INTEGER {
            return Err(crate::unwind::error("'from' contains NAs"));
        }
        if count >= 2 && step == NA_INTEGER {
            return Err(crate::unwind::error("'by' contains NAs"));
        }
        size += count as usize;
    }
    let result = values::alloc_uninit(SexpType::Integer, size)?;
    let mut rest = values::ints_mut(result);
    for (count, start, step) in runs {
        let (run, after) = rest.split_at_mut(count as usize);
        // C's int arithmetic, as GNU R's loop does it.
        for (slot, position) in run.iter_mut().zip(0i32..) {
            *slot = start.wrapping_add(position.wrapping_mul(step));
        }
        rest = after;
    }
    Ok(result)
}

/// `.bincode(x, breaks, right, include.lowest)`.
/// GNU R's `bincode`: a binary search over sorted breaks, so a value on a break falls in the bin
/// that `right` closes, and only the outer border honours `include.lowest`.
unsafe fn do_bincode(call: &Call<'_>) -> R<Sexp> {
    let points = coerce_vector(call.arg(0), SexpType::Real)?;
    crate::heap().root(points);
    let breaks = coerce_vector(call.arg(1), SexpType::Real)?;
    crate::heap().root(breaks);
    let right = values::as_logical_scalar(call.arg(2));
    let lowest = values::as_logical_scalar(call.arg(3));
    if length(breaks) < 2 {
        return Err(error("invalid 'breaks' argument"));
    }
    if right == NA_LOGICAL {
        return Err(error("invalid 'right' argument"));
    }
    if lowest == NA_LOGICAL {
        return Err(error("invalid 'include.lowest' argument"));
    }
    let breaks = values::reals(breaks);
    if breaks.windows(2).any(|pair| pair[0] > pair[1]) {
        return Err(error("'breaks' is not sorted"));
    }
    let points = values::reals(points);
    let result = values::alloc_uninit(SexpType::Integer, points.len())?;
    let codes = values::ints_mut(result);
    if right == 1 {
        bin_codes::<false>(codes, points, breaks, lowest == 1);
    } else {
        bin_codes::<true>(codes, points, breaks, lowest == 1);
    }
    Ok(result)
}

/// `bincode` on breaks sorted except for NaN: each point's interval, by GNU R's bisection for the
/// last break below the point, where a break equal to the point counts as below when `LEFT`.
fn bin_codes<const LEFT: bool>(
    codes: &mut [i32],
    points: &[f64],
    breaks: &[f64],
    include_border: bool,
) {
    let last = breaks.len() - 1;
    let (first, final_break) = (breaks[0], breaks[last]);
    let border = if LEFT { final_break } else { first };
    let below = |boundary: f64, value: f64| {
        if LEFT {
            boundary <= value
        } else {
            boundary < value
        }
    };
    let outside =
        |value: f64| value < first || final_break < value || (value == border && !include_border);
    if breaks.iter().any(|value| value.is_nan()) {
        for (code, &value) in codes.iter_mut().zip(points) {
            *code = if value.is_nan() || outside(value) {
                NA_INTEGER
            } else {
                let (mut low, mut high) = (0, last);
                while high - low >= 2 {
                    let middle = (high + low) / 2;
                    if below(breaks[middle], value) {
                        low = middle;
                    } else {
                        high = middle;
                    }
                }
                low as i32 + 1
            };
        }
        return;
    }
    // On sorted breaks the bisection finds the last break below the point, which is one less
    // than the number of breaks below it. Counting them for a short vector of breaks, or
    // searching with a fixed number of steps for a long one, takes no branch that depends on
    // the point, so a point's interval is unpredictable at no cost.
    let interval = |count: usize| count.clamp(1, last) as i32;
    if breaks.len() <= 64 {
        for (code, &value) in codes.iter_mut().zip(points) {
            let count = breaks
                .iter()
                .map(|&boundary| usize::from(below(boundary, value)))
                .sum();
            *code = if value.is_nan() || outside(value) {
                NA_INTEGER
            } else {
                interval(count)
            };
        }
        return;
    }
    for (code, &value) in codes.iter_mut().zip(points) {
        let (mut base, mut length) = (0, breaks.len());
        while length > 1 {
            let half = length / 2;
            base += usize::from(below(breaks[base + half], value)) * half;
            length -= half;
        }
        *code = if value.is_nan() || outside(value) {
            NA_INTEGER
        } else {
            interval(base + usize::from(below(breaks[base], value)))
        };
    }
}

// Arithmetic.

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Add,
    Subtract,
    Multiply,
    Divide,
    Power,
    Modulo,
    IntegerDivide,
}

/// Runs an operator, enforcing an Array's strict rules when an operand is one: R's own operator
/// computes the plain result, which then becomes an Array again.
unsafe fn strict(
    call: &Call<'_>,
    class: OperatorClass,
    compute: impl Fn(&Call<'_>) -> R<Sexp>,
) -> R<Sexp> {
    // An `I64` operand, single or a list, has its own vectorized operators (see `numbers`).
    if !call.args.iter().any(|arg| arg.value.is_array())
        || call
            .args
            .iter()
            .any(|arg| arg.value.kind() == SexpType::I64)
    {
        return compute(call);
    }
    let operands: Vec<Sexp> = call.args.iter().map(|arg| arg.value).collect();
    let name = call.name();
    if operands
        .iter()
        .any(|&value| value.is_array() && arrays::items(value) == arrays::Items::RyValues)
    {
        return item_by_item(call, &operands, compute);
    }
    if arrays::check_operands(call.call, name, class, &operands)? {
        let result = compute(call)?;
        return arrays::finish_result(call.call, name, result);
    }
    let result = compute(call)?;
    // R's operator may hand back an operand, which is an Array here and may still be bound to a
    // variable, so unflag a copy rather than the operand itself.
    if result.is_array() {
        let copy = values::shallow_duplicate(result)?;
        copy.set_array(false);
        return Ok(copy);
    }
    Ok(result)
}

/// An operator on a list of ry values, such as nested lists, applied to each pair of items in
/// turn. R's operator knows nothing of ry values, so the scalar operator runs once per item and
/// the results form a new list. Two lists must have one length, because a list is never recycled,
/// and an operand that is not a list stands beside every item.
unsafe fn item_by_item(
    call: &Call<'_>,
    operands: &[Sexp],
    compute: impl Fn(&Call<'_>) -> R<Sexp>,
) -> R<Sexp> {
    let name = call.name();
    let lengths: Vec<usize> = operands
        .iter()
        .filter(|value| value.is_array())
        .map(|&value| length(value))
        .collect();
    let count = lengths.first().copied().unwrap_or(0);
    if let [left, right] = lengths[..]
        && left != right
    {
        return Err(call.error(format!(
            "`{name}` needs lists of the same length, but they have {left} and {right} items; a list is never recycled"
        )));
    }
    let mut results = Vec::with_capacity(count);
    for position in 0..count {
        let mut args = Vec::with_capacity(call.args.len());
        for arg in call.args {
            let value = if arg.value.is_array() {
                let item = arrays::item(arg.value, position)?;
                // No record, tuple, tag, dictionary or set defines an operator other than `==`
                // and `!=`, so one gets the list's own message rather than the boundary error for
                // one item.
                if item.kind() == SexpType::Record && !matches!(name, "==" | "!=") {
                    return Err(call.error(format!(
                        "`{name}` is not defined for a list of ry value items"
                    )));
                }
                crate::heap().root(item);
                item
            } else {
                arg.value
            };
            args.push(Arg {
                tag: arg.tag,
                value,
            });
        }
        let item_call = Call {
            call: call.call,
            op: call.op,
            args: &args,
            rho: call.rho,
            frame: call.frame,
            reusable: None,
        };
        let result = compute(&item_call)?;
        crate::heap().root(result);
        results.push(result);
    }
    arrays::from_items(&results)?.map_err(|message| call.error(message))
}

unsafe fn arithmetic(call: &Call<'_>, op: Op) -> R<Sexp> {
    if call
        .args
        .iter()
        .any(|arg| matches!(arg.value.kind(), SexpType::Record | SexpType::I64))
    {
        return crate::numbers::arithmetic(call, op);
    }
    match call.args {
        [single] => unary_arithmetic(call, op, single.value),
        [left, right] => {
            let operator = match op {
                Op::Add => Arith::Add,
                Op::Subtract => Arith::Subtract,
                Op::Multiply => Arith::Multiply,
                Op::Divide => Arith::Divide,
                Op::Power => Arith::Power,
                Op::Modulo => Arith::Modulo,
                Op::IntegerDivide => Arith::IntegerDivide,
            };
            match kernels::binary(call.call, operator, left.value, right.value, call.reusable)? {
                Some(value) => Ok(value),
                None => binary_arithmetic(call.call, op, left.value, right.value),
            }
        }
        _ => Err(call.error("operator needs one or two arguments".to_string())),
    }
}

unsafe fn unary_arithmetic(call: &Call<'_>, op: Op, operand: Sexp) -> R<Sexp> {
    let operand = values::materialize(operand)?;
    if !matches!(op, Op::Add | Op::Subtract) {
        return Err(call.error(match operand.kind() {
            SexpType::Logical | SexpType::Integer | SexpType::Real => "invalid unary operator",
            SexpType::Complex => "invalid complex unary operator",
            _ => "invalid argument to unary operator",
        }));
    }
    // The usual `-1` or `-x` on a plain scalar, before the vector machinery.
    if op == Op::Subtract && operand.length() == 1 && kernels::plain(operand) {
        match operand.kind() {
            SexpType::Real => return values::scalar_real(-values::reals(operand)[0]),
            SexpType::Integer => {
                let value = values::ints(operand)[0];
                return values::scalar_integer(if value == NA_INTEGER {
                    NA_INTEGER
                } else {
                    -value
                });
            }
            _ => {}
        }
    }
    if op == Op::Subtract
        && call.reusable == Some(operand)
        && kernels::fits(operand, operand.kind(), length(operand))
    {
        match operand.kind() {
            SexpType::Integer => {
                kernels::negate_integers(None, values::ints_mut(operand));
                return Ok(operand);
            }
            SexpType::Real => {
                kernels::negate_reals(None, values::reals_mut(operand));
                return Ok(operand);
            }
            _ => {}
        }
    }
    let result = match operand.kind() {
        SexpType::Logical => {
            // Coercing to integer makes a new kind of value, so like `!` on a number it keeps
            // only the structural attributes: `+x` of a logical time series is no time series.
            let result = alloc(SexpType::Integer, length(operand))?;
            values::ints_mut(result).copy_from_slice(values::ints(operand));
            for symbol in [symbols().names, symbols().dim, symbols().dimnames] {
                let value = get_attr(operand, symbol);
                if value != nil() {
                    values::set_attr(result, symbol, value)?;
                }
            }
            result
        }
        SexpType::Integer | SexpType::Real | SexpType::Complex => {
            if op == Op::Add {
                return Ok(operand);
            }
            values::shallow_duplicate(operand)?
        }
        _ => return Err(call.error("invalid argument to unary operator")),
    };
    if op == Op::Subtract {
        match result.kind() {
            SexpType::Integer => kernels::negate_integers(None, values::ints_mut(result)),
            SexpType::Real => kernels::negate_reals(None, values::reals_mut(result)),
            SexpType::Complex => {
                for value in values::complexes_mut(result) {
                    value.r = -value.r;
                    value.i = -value.i;
                }
            }
            _ => {}
        }
    }
    Ok(result)
}

/// The result attributes of a binary arithmetic operation: dims must agree, names come from the
/// operand as long as the result, and other attributes are copied from both, the first taking
/// precedence. A zero-length result keeps only its names and array structure, because GNU R
/// returns a fresh empty vector before copying the rest.
unsafe fn binary_attributes(left: Sexp, right: Sexp, result: Sexp) -> R<()> {
    check_array_length(left, right, 2)?;
    let result_length = length(result);
    let left_attributes = left.attrib() != nil();
    let right_attributes = right.attrib() != nil();
    if !left_attributes && !right_attributes {
        return Ok(());
    }
    // A zero-length result keeps names only from the left operand, matching GNU R, where
    // `y + 1` keeps the empty names of `y` but `1 + y` and `numeric(0) + y` drop them.
    if result_length == 0 {
        return copy_array_structure(left, right, result, false);
    }
    if right_attributes && length(right) == result_length {
        values::copy_most_attributes(right, result, false)?;
    }
    if left_attributes && length(left) == result_length {
        values::copy_most_attributes(left, result, false)?;
    }
    copy_array_structure(left, right, result, true)
}

/// The attributes a comparison or a binary `&` and `|` keep, which GNU R limits to the
/// operands' names, dimensions and dimension names, plus a time series' `tsp` and class.
unsafe fn relational_attributes(left: Sexp, right: Sexp, result: Sexp) -> R<()> {
    // A zero-length operand makes the result zero-length, so a zero-length array is never too short.
    check_array_length(left, right, 1)?;
    if left.attrib() == nil() && right.attrib() == nil() {
        return Ok(());
    }
    copy_array_structure(left, right, result, true)?;
    let result_length = length(result);
    for operand in [right, left] {
        let tsp = get_attr(operand, symbols().tsp);
        if tsp != nil() && length(operand) == result_length {
            values::set_attr(result, symbols().tsp, tsp)?;
            values::set_attr(result, symbols().class, get_attr(operand, symbols().class))?;
        }
    }
    Ok(())
}

/// Whether two arrays have the same dimensions, checked before the lengths are compared, so a
/// mismatch is reported without a recycling warning.
unsafe fn check_conformable(left: Sexp, right: Sexp, call: Sexp) -> R<()> {
    let left_dims = get_attr(left, symbols().dim);
    let right_dims = get_attr(right, symbols().dim);
    if left_dims != nil() && right_dims != nil() {
        let equal = length(left_dims) == length(right_dims)
            && (0..length(left_dims))
                .all(|index| real_at(left_dims, index) == real_at(right_dims, index));
        if !equal {
            return Err(crate::unwind::error_in(call, "non-conformable arrays"));
        }
    }
    Ok(())
}

/// GNU R recycles a one-element array in arithmetic, with a deprecation warning.
unsafe fn warn_recycled_array(left: Sexp, right: Sexp, call: Sexp) -> R<()> {
    let is_array = |operand: Sexp| get_attr(operand, symbols().dim) != nil();
    let order = match (length(left), length(right)) {
        (1, 2..) if is_array(left) && !is_array(right) => "array-vector",
        (2.., 1) if is_array(right) && !is_array(left) => "vector-array",
        _ => return Ok(()),
    };
    crate::conditions::warning_call(
        call,
        format!(
            "Recycling array of length 1 in {order} arithmetic is deprecated.\n  Use c() or as.vector() instead."
        ),
    )
}

/// A vector longer than the array beside it is an error, which GNU R reports from the attribute
/// setter, after the recycling warning and against the closure rather than the operator. Arrays
/// below `shortest` elements are exempt, because arithmetic recycles a one-element array.
unsafe fn check_array_length(left: Sexp, right: Sexp, shortest: usize) -> R<()> {
    for (array, other) in [(left, right), (right, left)] {
        if length(array) >= shortest
            && length(other) > length(array)
            && get_attr(array, symbols().dim) != nil()
        {
            return Err(error(format!(
                "dims [product {}] do not match the length of object [{}]",
                length(array),
                length(other)
            )));
        }
    }
    Ok(())
}

/// Dimensions, dimension names and names from the operand of the result's length, the left
/// one first.
unsafe fn copy_array_structure(
    left: Sexp,
    right: Sexp,
    result: Sexp,
    names_from_right: bool,
) -> R<()> {
    let result_length = length(result);
    for symbol in [symbols().dim, symbols().dimnames] {
        let from_left = get_attr(left, symbol);
        let from_right = get_attr(right, symbol);
        if from_left != nil() && length(left) == result_length {
            values::set_attr(result, symbol, from_left)?;
        } else if from_right != nil() && length(right) == result_length {
            values::set_attr(result, symbol, from_right)?;
        }
    }
    // GNU R copies names only when neither operand is an array, a recycled one-element array
    // included.
    if get_attr(left, symbols().dim) != nil() || get_attr(right, symbols().dim) != nil() {
        return Ok(());
    }
    let left_names = get_attr(left, symbols().names);
    let right_name_values = get_attr(right, symbols().names);
    if left_names != nil() && length(left) == result_length {
        values::set_attr(result, symbols().names, left_names)?;
    } else if names_from_right && right_name_values != nil() && length(right) == result_length {
        values::set_attr(result, symbols().names, right_name_values)?;
    }
    Ok(())
}

unsafe fn recycled_length(call: Sexp, left: usize, right: usize) -> R<usize> {
    if left == 0 || right == 0 {
        return Ok(0);
    }
    let longer = left.max(right);
    if !longer.is_multiple_of(left.min(right)) {
        conditions::warning_call(
            call,
            "longer object length is not a multiple of shorter object length",
        )?;
    }
    Ok(longer)
}

fn is_arithmetic_type(kind: SexpType) -> bool {
    matches!(
        kind,
        SexpType::Logical | SexpType::Integer | SexpType::Real | SexpType::Complex
    )
}

pub unsafe fn binary_arithmetic(call: Sexp, op: Op, left: Sexp, right: Sexp) -> R<Sexp> {
    let left = values::materialize(left)?;
    let right = values::materialize(right)?;
    let left_kind = if left == nil() {
        SexpType::Integer
    } else {
        left.kind()
    };
    let right_kind = if right == nil() {
        SexpType::Integer
    } else {
        right.kind()
    };
    if !is_arithmetic_type(left_kind) || !is_arithmetic_type(right_kind) {
        return Err(crate::unwind::error_in(
            call,
            "non-numeric argument to binary operator",
        ));
    }
    check_conformable(left, right, call)?;
    warn_recycled_array(left, right, call)?;
    let left_length = length(left);
    let right_length = length(right);
    let count = recycled_length(call, left_length, right_length)?;
    let result = if left_kind == SexpType::Complex || right_kind == SexpType::Complex {
        complex_arithmetic(op, left, right, count)?
    } else if left_kind == SexpType::Real
        || right_kind == SexpType::Real
        || matches!(op, Op::Divide | Op::Power)
    {
        let result = real_arithmetic(op, left, right, count)?;
        if op == Op::Modulo
            && (0..count).any(|index| {
                modulus_loses_accuracy(
                    real_at(left, index % left_length),
                    real_at(right, index % right_length),
                )
            })
        {
            conditions::warning("probable complete loss of accuracy in modulus")?;
        }
        result
    } else {
        integer_arithmetic(call, op, left, right, count)?
    };
    binary_attributes(left, right, result)?;
    Ok(result)
}

/// Element `index` of a numeric vector as a double.
#[inline]
pub unsafe fn real_at(vector: Sexp, index: usize) -> f64 {
    match vector.kind() {
        SexpType::Real => values::reals(vector)[index],
        SexpType::Integer | SexpType::Logical => {
            let value = values::ints(vector)[index];
            if value == NA_INTEGER {
                NA_REAL
            } else {
                value as f64
            }
        }
        SexpType::Raw => f64::from(values::raws(vector)[index]),
        _ => NA_REAL,
    }
}

unsafe fn real_arithmetic(op: Op, left: Sexp, right: Sexp, count: usize) -> R<Sexp> {
    let result = values::alloc_uninit(SexpType::Real, count)?;
    if count > 0 {
        let has_integer = left.kind() == SexpType::Integer || right.kind() == SexpType::Integer;
        // Swapping the operands of `+` or `*` changes nothing but which NaN payload wins.
        let (left, right) =
            if kernels::payload_from_right(op, has_integer, length(left), length(right)) {
                (right, left)
            } else {
                (left, right)
            };
        kernels::real_arithmetic(
            op,
            Some(numbers(left)),
            Some(numbers(right)),
            values::reals_mut(result),
        );
    }
    Ok(result)
}

/// A numeric vector's elements as a kernel operand.
unsafe fn numbers<'a>(vector: Sexp) -> Reals<'a> {
    match vector.kind() {
        SexpType::Real => Reals::Doubles(values::reals(vector)),
        _ => Reals::Integers(values::ints(vector)),
    }
}

#[inline]
pub fn real_op(op: Op, a: f64, b: f64) -> f64 {
    match op {
        Op::Add => add(a, b),
        Op::Subtract => a - b,
        Op::Multiply => multiply(a, b),
        Op::Divide => a / b,
        Op::Power => power(a, b),
        Op::Modulo => real_modulo(a, b),
        Op::IntegerDivide => real_integer_divide(a, b),
    }
}

/// `a + b` where a `NaN` first operand's payload wins, as with x86's `addsd`, which is what GNU R
/// gives: `NaN + NA` is `NaN` and `NA + NaN` is `NA`. Plain `+` lets the compiler swap the
/// operands of a commutative operation, and LLVM treats any `NaN` result's payload as free, so it
/// also folds `a + a` back into `a + b`. Building the result from `a`'s bits keeps the payload,
/// and computing the sum before the test leaves a select, which vectorizes, instead of a branch.
#[inline(always)]
pub fn add(a: f64, b: f64) -> f64 {
    let sum = a + b;
    if a.is_nan() { quiet(a) } else { sum }
}

/// `a * b` where a `NaN` first operand's payload wins, as for [`add`].
#[inline(always)]
pub fn multiply(a: f64, b: f64) -> f64 {
    let product = a * b;
    if a.is_nan() { quiet(a) } else { product }
}

/// `a - b` where a `NaN` first operand's payload wins, as for [`add`]. Subtraction does not
/// commute, but LLVM still rewrites it (into an add of the negation, say) when it may pick any
/// payload for a `NaN` result.
#[inline(always)]
pub fn subtract(a: f64, b: f64) -> f64 {
    let difference = a - b;
    if a.is_nan() { quiet(a) } else { difference }
}

/// `a` with the quiet bit set, which is what the hardware returns for a `NaN` operand. R's `NA` is
/// a signalling `NaN` whose low word marks it, and setting the quiet bit leaves that mark intact.
#[inline(always)]
fn quiet(a: f64) -> f64 {
    f64::from_bits(a.to_bits() | 0x0008_0000_0000_0000)
}

/// `^` with R's special cases, which C's `pow` leaves to the platform: `1^y` and `x^0` are 1
/// even for `NA`, and an infinite operand gives a defined limit or `NaN` (`(-Inf)^0.5`).
pub fn power(base: f64, exponent: f64) -> f64 {
    if base == 1.0 || exponent == 0.0 {
        return 1.0;
    }
    // GNU R squares with `x * x` before any other case (`R_POW`), which also quiets `NA`.
    if exponent == 2.0 {
        return base * base;
    }
    if base == 0.0 {
        return if exponent > 0.0 {
            0.0
        } else if exponent < 0.0 {
            f64::INFINITY
        } else {
            exponent
        };
    }
    if base.is_finite() && exponent.is_finite() {
        return if let Some(product) = rmath::small_power_product(base, exponent) {
            product
        } else {
            base.powf(exponent)
        };
    }
    if base.is_nan() || exponent.is_nan() {
        // GNU R's result carries the exponent's payload when both are NaN, so `NA^NaN` is
        // `NaN` and `NaN^NA` is `NA`. Choosing explicitly keeps that independent of which
        // payload the compiled addition happens to propagate.
        // GNU R returns `x + y`, which also quiets a signalling NaN such as `NA`.
        let nan = if exponent.is_nan() { exponent } else { base };
        return f64::from_bits(nan.to_bits() | 1 << 51);
    }
    if base.is_infinite() {
        if base > 0.0 {
            return if exponent < 0.0 { 0.0 } else { f64::INFINITY };
        }
        if exponent.is_finite() && exponent == exponent.floor() {
            return if exponent < 0.0 {
                0.0
            } else if exponent % 2.0 != 0.0 {
                base
            } else {
                -base
            };
        }
    }
    if exponent.is_infinite() && base >= 0.0 {
        let grows = if exponent > 0.0 {
            base >= 1.0
        } else {
            base < 1.0
        };
        return if grows { f64::INFINITY } else { 0.0 };
    }
    f64::NAN
}

/// `a %% b` on integers: `NA` for an `NA` operand or a zero divisor, and otherwise a remainder
/// whose sign follows the divisor.
pub fn integer_modulo(a: i32, b: i32) -> i32 {
    if a == NA_INTEGER || b == NA_INTEGER || b == 0 {
        return NA_INTEGER;
    }
    let remainder = a.rem_euclid(b);
    if b < 0 && remainder != 0 {
        remainder + b
    } else {
        remainder
    }
}

/// `a %/% b` on integers, with `integer_modulo`'s `NA` cases. The quotient of two non-`NA`
/// integers always fits, since `NA` is the only one whose negation does not.
pub fn integer_divide(a: i32, b: i32) -> i32 {
    if a == NA_INTEGER || b == NA_INTEGER || b == 0 {
        return NA_INTEGER;
    }
    floored_quotient(a, b)
}

/// `floor(a / b)` as GNU R computes it, in doubles. A quotient of two `int`s is never within
/// rounding of an integer it does not equal (it is at least `1 / |b|` from one), so the
/// truncated quotient, one lower when it lies above, is the floor; unlike `f64::floor`, which
/// is a libm call on baseline x86-64, it vectorizes. A zero `b` gives a meaningless value but
/// no overflow: a negative `a` makes the quotient `-Inf`, which saturates to `i32::MIN` and then
/// lies above it, so the subtraction wraps.
#[inline(always)]
pub fn floored_quotient(a: i32, b: i32) -> i32 {
    let quotient = f64::from(a) / f64::from(b);
    let truncated = quotient as i32;
    truncated.wrapping_sub(i32::from(f64::from(truncated) > quotient))
}

unsafe fn integer_arithmetic(call: Sexp, op: Op, left: Sexp, right: Sexp, count: usize) -> R<Sexp> {
    let result = values::alloc_uninit(SexpType::Integer, count)?;
    if count == 0 {
        return Ok(result);
    }
    let overflowed = kernels::integer_arithmetic(
        op,
        Some(Integers::Values(values::ints(left))),
        Some(Integers::Values(values::ints(right))),
        values::ints_mut(result),
    );
    if overflowed {
        conditions::warning_call(call, "NAs produced by integer overflow")?;
    }
    Ok(result)
}

/// C99 complex division as GCC compiles it for GNU R: libgcc's `__divdc3`, Smith's algorithm
/// with scaling against overflow and underflow and the recovery of infinite and zero quotients.
/// Rust's runtime links compiler-rt's `__divdc3` instead, which scales differently, so this is a
/// port.
pub fn complex_divide(x: Rcomplex, y: Rcomplex) -> Rcomplex {
    const BIG: f64 = f64::MAX / 2.0;
    const SMALLEST: f64 = f64::MIN_POSITIVE;
    const EPSILON: f64 = f64::EPSILON;
    const SCALE: f64 = 1.0 / f64::EPSILON;
    const LARGE: f64 = BIG * EPSILON;
    let (mut a, mut b, mut c, mut d) = (x.r, x.i, y.r, y.i);
    // Scale by the larger part of the divisor, so the denominator neither overflows nor, for
    // tiny operands, underflows.
    let by_imaginary = c.abs() < d.abs();
    let larger = |c: f64, d: f64| if by_imaginary { d.abs() } else { c.abs() };
    if larger(c, d) >= BIG {
        (a, b, c, d) = (a / 2.0, b / 2.0, c / 2.0, d / 2.0);
    }
    let key = larger(c, d);
    if key < EPSILON
        || (a.abs() < SMALLEST && b.abs() < LARGE && key < LARGE)
        || (b.abs() < SMALLEST && a.abs() < LARGE && key < LARGE)
    {
        (a, b, c, d) = (a * SCALE, b * SCALE, c * SCALE, d * SCALE);
    }
    // The operand order of each step is the compiled `__divdc3`'s, through `add` and `multiply`
    // where the compiler could swap them, because it decides which NaN payload wins. A NaN ratio
    // fails the subnormal test, so NaN operands take the second order.
    let (real, imaginary) = if by_imaginary {
        let ratio = c / d;
        let denominator = add(multiply(c, ratio), d);
        // A subnormal ratio loses digits, so the other order of operations is taken.
        if ratio.abs() > SMALLEST {
            (
                add(multiply(a, ratio), b) / denominator,
                subtract(multiply(ratio, b), a) / denominator,
            )
        } else {
            (
                add(multiply(a / d, c), b) / denominator,
                subtract(multiply(b / d, c), a) / denominator,
            )
        }
    } else {
        let ratio = d / c;
        let denominator = add(multiply(d, ratio), c);
        if ratio.abs() > SMALLEST {
            (
                add(multiply(b, ratio), a) / denominator,
                subtract(b, multiply(ratio, a)) / denominator,
            )
        } else {
            (
                add(multiply(b / c, d), a) / denominator,
                subtract(b, multiply(a / c, d)) / denominator,
            )
        }
    };
    if !(real.is_nan() && imaginary.is_nan()) {
        return Rcomplex {
            r: real,
            i: imaginary,
        };
    }
    let boxed = |value: f64| (if value.is_infinite() { 1.0f64 } else { 0.0 }).copysign(value);
    if c == 0.0 && d == 0.0 && (!a.is_nan() || !b.is_nan()) {
        let infinity = f64::INFINITY.copysign(c);
        Rcomplex {
            r: infinity * a,
            i: infinity * b,
        }
    } else if (a.is_infinite() || b.is_infinite()) && c.is_finite() && d.is_finite() {
        let (a, b) = (boxed(a), boxed(b));
        Rcomplex {
            r: f64::INFINITY * (a * c + b * d),
            i: f64::INFINITY * (b * c - a * d),
        }
    } else if (c.is_infinite() || d.is_infinite()) && a.is_finite() && b.is_finite() {
        let (c, d) = (boxed(c), boxed(d));
        Rcomplex {
            r: 0.0 * (a * c + b * d),
            i: 0.0 * (b * c - a * d),
        }
    } else {
        Rcomplex {
            r: real,
            i: imaginary,
        }
    }
}

/// C99 complex multiplication as GCC compiles it for GNU R: the plain formula, and libgcc's
/// `__muldc3` where that gave NaN in both parts, which recovers an infinite product (C11 Annex
/// G.5.1), so `1i * complex(real = NaN, imaginary = Inf)` is `-Inf+NaNi`. The operand order of
/// each operation is GCC's, which decides which NaN payload wins: `NA_complex_ * NaN` is `NA`.
/// Only a NaN part depends on that order, so the plain formula, which vectorizes, serves every
/// product without one and the ordered one is recomputed out of line.
#[inline(always)]
pub fn complex_multiply(x: Rcomplex, y: Rcomplex) -> Rcomplex {
    let real = y.r * x.r - y.i * x.i;
    let imaginary = y.r * x.i + x.r * y.i;
    if real.is_nan() || imaginary.is_nan() {
        nan_product(x, y, real.is_nan() && imaginary.is_nan())
    } else {
        Rcomplex {
            r: real,
            i: imaginary,
        }
    }
}

/// [`complex_multiply`] for a product with a NaN part. Whether a part is NaN does not depend on
/// the operand order, so a recovered infinity is decided first; a NaN part that remains is the
/// hardware's default NaN unless an operand is NaN, and only then is the payload order computed.
#[cold]
#[inline(never)]
fn nan_product(x: Rcomplex, y: Rcomplex, both_nan: bool) -> Rcomplex {
    if both_nan && let Some(product) = infinite_product(x.r, x.i, y.r, y.i) {
        return product;
    }
    if x.r.is_nan() || x.i.is_nan() || y.r.is_nan() || y.i.is_nan() {
        Rcomplex {
            r: subtract(multiply(y.r, x.r), multiply(y.i, x.i)),
            i: add(multiply(y.r, x.i), multiply(x.r, y.i)),
        }
    } else {
        Rcomplex {
            r: y.r * x.r - y.i * x.i,
            i: y.r * x.i + x.r * y.i,
        }
    }
}

/// libgcc's `__muldc3` past its plain formula, for `(a + bi) * (c + di)` whose plain product is
/// NaN in both parts: the infinite product it recovers, or `None` where it keeps the plain one.
/// Rust's runtime links compiler-rt's `__muldc3` instead, whose recovery differs, so this is a
/// port.
#[inline(always)]
fn infinite_product(mut a: f64, mut b: f64, mut c: f64, mut d: f64) -> Option<Rcomplex> {
    let boxed = |value: f64| (if value.is_infinite() { 1.0f64 } else { 0.0 }).copysign(value);
    let zeroed = |value: f64| {
        if value.is_nan() {
            0.0f64.copysign(value)
        } else {
            value
        }
    };
    let mut recalculate = false;
    if a.is_infinite() || b.is_infinite() {
        (a, b, c, d) = (boxed(a), boxed(b), zeroed(c), zeroed(d));
        recalculate = true;
    }
    if c.is_infinite() || d.is_infinite() {
        (a, b, c, d) = (zeroed(a), zeroed(b), boxed(c), boxed(d));
        recalculate = true;
    }
    if !recalculate
        && ((a * c).is_infinite()
            || (b * d).is_infinite()
            || (a * d).is_infinite()
            || (b * c).is_infinite())
    {
        (a, b, c, d) = (zeroed(a), zeroed(b), zeroed(c), zeroed(d));
        recalculate = true;
    }
    recalculate.then_some(Rcomplex {
        r: f64::INFINITY * (a * c - b * d),
        i: f64::INFINITY * (a * d + b * c),
    })
}

/// `x ^ y` as GNU R's `mycpow`: a power of zero is real (or NaN for a complex exponent), an
/// integer exponent up to 65536 in size is repeated C99 multiplication (`R_cpow_n`), so
/// `(1+2i)^2` is exact, and any other power is the C library's `cpow`.
pub fn complex_power(x: Rcomplex, y: Rcomplex) -> Rcomplex {
    let one = Rcomplex { r: 1.0, i: 0.0 };
    if x.r == 0.0 && x.i == 0.0 {
        return if y.i == 0.0 {
            Rcomplex {
                r: power(0.0, y.r),
                i: 0.0,
            }
        } else {
            Rcomplex {
                r: f64::NAN,
                i: f64::NAN,
            }
        };
    }
    let exponent = y.r as i32;
    if y.i == 0.0 && y.r == exponent as f64 && exponent.unsigned_abs() <= 65536 {
        let mut count = exponent.unsigned_abs();
        let result = match count {
            0 => return one,
            1 => x,
            _ => {
                let (mut base, mut result) = (x, one);
                loop {
                    if count & 1 == 1 {
                        result = complex_multiply(result, base);
                    }
                    if count == 1 {
                        break result;
                    }
                    count >>= 1;
                    base = complex_multiply(base, base);
                }
            }
        };
        return if exponent < 0 {
            complex_divide(one, result)
        } else {
            result
        };
    }
    // SAFETY: a pure function of two complex values.
    unsafe { cpow(x, y) }
}

unsafe fn complex_at(vector: Sexp, index: usize) -> Rcomplex {
    match vector.kind() {
        SexpType::Complex => values::complexes(vector)[index],
        _ => Rcomplex {
            r: real_at(vector, index),
            i: 0.0,
        },
    }
}

unsafe fn complex_arithmetic(op: Op, left: Sexp, right: Sexp, count: usize) -> R<Sexp> {
    // Before R 4.4.0 an integer or logical NA became NA in both parts, which the kernels' lift
    // of a widened integer does not give, so such an operand is coerced first.
    let lifted = |value: Sexp| -> R<Sexp> {
        match value.kind() {
            SexpType::Integer | SexpType::Logical if !r_at_least(4, 4) => {
                let lifted = coerce_vector(value, SexpType::Complex)?;
                crate::heap().root(lifted);
                Ok(lifted)
            }
            _ => Ok(value),
        }
    };
    let (left, right) = (lifted(left)?, lifted(right)?);
    let result = values::alloc_uninit(SexpType::Complex, count)?;
    if count > 0
        && !kernels::complex_arithmetic(
            op,
            Some(kernels::complexes(left)),
            Some(kernels::complexes(right)),
            values::complexes_mut(result),
        )
    {
        return Err(error("unimplemented complex operation"));
    }
    Ok(result)
}

// Comparison.

/// A language object as the string comparison sees it.
unsafe fn comparable(value: Sexp) -> R<Sexp> {
    match value.kind() {
        SexpType::Symbol => values::scalar_string_charsxp(value.car()),
        SexpType::Language => values::scalar_string(&crate::deparse::deparse_one_line(value)),
        _ => Ok(value),
    }
}

unsafe fn comparison(call: &Call<'_>, comparison: Comparison) -> R<Sexp> {
    // `==` on records, tuples and tags compares them structurally: two values are equal when
    // they are the same value, as `identical` decides, so a field holding `NaN` equals `NaN`.
    if let [left, right] = call.args
        && matches!(comparison, Comparison::Equal | Comparison::NotEqual)
        && (left.value.kind() == SexpType::Record || right.value.kind() == SexpType::Record)
    {
        let equal = left.value.kind() == right.value.kind()
            && crate::sort::identical(
                left.value,
                right.value,
                &crate::sort::IdenticalFlags::default(),
            );
        return values::scalar_bool(equal == (comparison == Comparison::Equal));
    }
    if call
        .args
        .iter()
        .any(|arg| matches!(arg.value.kind(), SexpType::Record | SexpType::I64))
    {
        return crate::numbers::comparison(call, |ordering| comparison.holds(ordering));
    }
    if call.len() != 2 {
        return Err(error("operator needs two arguments"));
    }
    if !matches!(comparison, Comparison::Equal | Comparison::NotEqual)
        && call
            .args
            .iter()
            .any(|arg| matches!(arg.value.kind(), SexpType::Symbol | SexpType::Language))
    {
        return Err(call.error(format!(
            "comparison ({}) is not possible for language types",
            call.name()
        )));
    }
    let left = values::materialize(comparable(call.arg(0))?)?;
    let right = values::materialize(comparable(call.arg(1))?)?;
    let operator = match comparison {
        Comparison::Equal => Arith::Equal,
        Comparison::NotEqual => Arith::NotEqual,
        Comparison::Less => Arith::Less,
        Comparison::Greater => Arith::Greater,
        Comparison::LessEqual => Arith::LessEqual,
        Comparison::GreaterEqual => Arith::GreaterEqual,
    };
    if let Some(value) = kernels::binary(call.call, operator, left, right, call.reusable)? {
        return Ok(value);
    }
    let allowed = |value: Sexp| {
        value.kind().is_atomic()
            || matches!(value.kind(), SexpType::List | SexpType::Expression)
            || value == nil()
    };
    if !allowed(left) || !allowed(right) {
        return Err(call.error(format!(
            "comparison ({}) is possible only for atomic and list types",
            call.name()
        )));
    }
    check_conformable(left, right, call.call)?;
    let left_length = length(left);
    let right_length = length(right);
    let count = recycled_length(call.call, left_length, right_length)?;
    let result = values::alloc_uninit(SexpType::Logical, count)?;
    // A list operand takes the other operand's type, element by element, as GNU R's `relop`
    // coerces it; two lists have no common type.
    let operand_kind = |value: Sexp| match value.kind() {
        SexpType::Nil => SexpType::Logical,
        SexpType::Expression => SexpType::List,
        kind => kind,
    };
    let kind = match (operand_kind(left), operand_kind(right)) {
        _ if count == 0 => SexpType::Logical,
        (SexpType::List, SexpType::List) => {
            return Err(call.error("comparison of these types is not implemented"));
        }
        // GNU R's `isInteger` is false for a factor, which leaves it no type to share with a
        // list or another factor either.
        (SexpType::List, SexpType::Integer) if values::inherits(right, "factor") => {
            return Err(call.error("comparison of these types is not implemented"));
        }
        (SexpType::Integer, SexpType::List) if values::inherits(left, "factor") => {
            return Err(call.error("comparison of these types is not implemented"));
        }
        (SexpType::Integer, SexpType::Integer)
            if values::inherits(left, "factor") && values::inherits(right, "factor") =>
        {
            return Err(call.error("comparison of these types is not implemented"));
        }
        (SexpType::List, other) | (other, SexpType::List) => other,
        (left, right) => coerce::higher_type(left, right),
    };
    let (left, right) = if count > 0
        && (operand_kind(left) == SexpType::List || operand_kind(right) == SexpType::List)
    {
        // Only a list's elements convert to numbers; an expression vector's convert to strings.
        if kind != SexpType::String
            && (left.kind() == SexpType::Expression || right.kind() == SexpType::Expression)
        {
            return Err(error(format!(
                "'list' object cannot be coerced to type '{}'",
                kind.name()
            )));
        }
        (coerce_vector(left, kind)?, coerce_vector(right, kind)?)
    } else {
        (left, right)
    };
    match kind {
        SexpType::String => {
            let left = coerce_vector(left, SexpType::String)?;
            let right = coerce_vector(right, SexpType::String)?;
            for index in 0..count {
                let a = left.element(index % left_length);
                let b = right.element(index % right_length);
                values::ints_mut(result)[index] = if a == values::na_string()
                    || b == values::na_string()
                {
                    NA_LOGICAL
                } else if matches!(comparison, Comparison::Equal | Comparison::NotEqual) {
                    comparison.holds(
                        if handles::equal_strings(handles::Gc::adopt(a), handles::Gc::adopt(b)) {
                            std::cmp::Ordering::Equal
                        } else {
                            std::cmp::Ordering::Less
                        },
                    ) as i32
                } else {
                    let ordering = crate::sort::collate(&values::char_str(a), &values::char_str(b));
                    comparison.holds(ordering) as i32
                };
            }
        }
        SexpType::Complex => {
            if !matches!(comparison, Comparison::Equal | Comparison::NotEqual) {
                return Err(call.error("invalid comparison with complex values"));
            }
            for index in 0..count {
                let a = complex_at(left, index % left_length);
                let b = complex_at(right, index % right_length);
                values::ints_mut(result)[index] =
                    if a.r.is_nan() || a.i.is_nan() || b.r.is_nan() || b.i.is_nan() {
                        NA_LOGICAL
                    } else {
                        let equal = a.r == b.r && a.i == b.i;
                        (equal == (comparison == Comparison::Equal)) as i32
                    };
            }
        }
        SexpType::Raw if left.kind() == SexpType::Raw && right.kind() == SexpType::Raw => {
            for index in 0..count {
                let a = values::raws(left)[index % left_length];
                let b = values::raws(right)[index % right_length];
                values::ints_mut(result)[index] = comparison.holds(a.cmp(&b)) as i32;
            }
        }
        _ if count == 0 => {}
        SexpType::Integer | SexpType::Logical
            if matches!(left.kind(), SexpType::Integer | SexpType::Logical)
                && matches!(right.kind(), SexpType::Integer | SexpType::Logical) =>
        {
            kernels::compare_integers(
                comparison,
                Some(Integers::Values(values::ints(left))),
                Some(Integers::Values(values::ints(right))),
                values::ints_mut(result),
            );
        }
        // A raw converts to logical beside a logical, so every nonzero byte equals `TRUE`.
        SexpType::Logical => {
            let left = coerce_vector(left, SexpType::Logical)?;
            let right = coerce_vector(right, SexpType::Logical)?;
            kernels::compare_integers(
                comparison,
                Some(Integers::Values(values::ints(left))),
                Some(Integers::Values(values::ints(right))),
                values::ints_mut(result),
            );
        }
        _ => {
            let numeric = |value: Sexp| {
                matches!(
                    value.kind(),
                    SexpType::Integer | SexpType::Logical | SexpType::Real
                )
            };
            let (left, right) = if numeric(left) && numeric(right) {
                (left, right)
            } else {
                (
                    coerce_vector(left, SexpType::Real)?,
                    coerce_vector(right, SexpType::Real)?,
                )
            };
            kernels::compare_reals(
                comparison,
                numbers(left),
                numbers(right),
                values::ints_mut(result),
            );
        }
    }
    relational_attributes(call.arg(0), call.arg(1), result)?;
    // GNU R answers a comparison of two plain scalars with its shared `TRUE`, `FALSE` or `NA`,
    // and packages compare against those addresses (data.table's `setattr` does).
    if count == 1 && result.attrib() == nil() {
        return values::scalar_logical(values::ints(result)[0]);
    }
    Ok(result)
}

// Logic.

unsafe fn logical_at(vector: Sexp, index: usize) -> i32 {
    match vector.kind() {
        SexpType::Logical => values::ints(vector)[index],
        SexpType::Integer => {
            let value = values::ints(vector)[index];
            if value == NA_INTEGER {
                NA_LOGICAL
            } else {
                (value != 0) as i32
            }
        }
        SexpType::Real => {
            let value = values::reals(vector)[index];
            if value.is_nan() {
                NA_LOGICAL
            } else {
                (value != 0.0) as i32
            }
        }
        SexpType::Complex => {
            let value = values::complexes(vector)[index];
            if value.r.is_nan() {
                NA_LOGICAL
            } else {
                (value.r != 0.0 || value.i != 0.0) as i32
            }
        }
        _ => NA_LOGICAL,
    }
}

/// A vector's elements as logicals, borrowed when it already is one.
unsafe fn logical_view<'a>(vector: Sexp) -> std::borrow::Cow<'a, [i32]> {
    if vector.kind() == SexpType::Logical {
        std::borrow::Cow::Borrowed(values::ints(vector))
    } else {
        std::borrow::Cow::Owned(
            (0..length(vector))
                .map(|index| logical_at(vector, index))
                .collect(),
        )
    }
}

unsafe fn logic(call: &Call<'_>, is_and: bool) -> R<Sexp> {
    let left = values::materialize(call.arg(0))?;
    let right = values::materialize(call.arg(1))?;
    if left.kind() == SexpType::Raw && right.kind() == SexpType::Raw {
        check_conformable(left, right, call.call)?;
        let left_length = length(left);
        let right_length = length(right);
        let count = recycled_length(call.call, left_length, right_length)?;
        let result = alloc(SexpType::Raw, count)?;
        for index in 0..count {
            let a = values::raws(left)[index % left_length];
            let b = values::raws(right)[index % right_length];
            values::raws_mut(result)[index] = if is_and { a & b } else { a | b };
        }
        relational_attributes(left, right, result)?;
        return Ok(result);
    }
    let valid = |value: Sexp| match value.kind() {
        SexpType::Integer => !values::inherits(value, "factor"),
        SexpType::Nil | SexpType::Logical | SexpType::Real | SexpType::Complex => true,
        _ => false,
    };
    if !valid(left) || !valid(right) {
        return Err(call.error(
            "operations are possible only for numeric, logical or complex types".to_string(),
        ));
    }
    check_conformable(left, right, call.call)?;
    let left_length = length(left);
    let right_length = length(right);
    let count = recycled_length(call.call, left_length, right_length)?;
    if call.reusable == Some(left)
        && kernels::fits(left, SexpType::Logical, count)
        && kernels::plain(right)
    {
        let right_values = logical_view(right);
        kernels::logic(
            is_and,
            None,
            Some(Integers::Values(right_values.as_ref())),
            values::ints_mut(left),
        );
        return Ok(left);
    }
    let result = values::alloc_uninit(SexpType::Logical, count)?;
    if count > 0 {
        let (left_values, right_values) = (logical_view(left), logical_view(right));
        let (a, b) = (left_values.as_ref(), right_values.as_ref());
        kernels::logic(
            is_and,
            Some(Integers::Values(a)),
            Some(Integers::Values(b)),
            values::ints_mut(result),
        );
    }
    relational_attributes(left, right, result)?;
    Ok(result)
}

unsafe fn do_not(call: &Call<'_>) -> R<Sexp> {
    let operand = call.arg(0);
    // A plain scalar flag (the usual `!is.null(x)`) answers with a shared constant.
    if operand.kind() == SexpType::Logical
        && !operand.is_altrep()
        && operand.length() == 1
        && operand.attrib() == nil()
    {
        let value = *operand.slice::<i32>().get_unchecked(0);
        return values::scalar_logical(if value == NA_LOGICAL {
            NA_LOGICAL
        } else {
            1 - value
        });
    }
    let operand = values::materialize(operand)?;
    let count = length(operand);
    match operand.kind() {
        SexpType::Raw => {
            let result = alloc(SexpType::Raw, count)?;
            for index in 0..count {
                values::raws_mut(result)[index] = !values::raws(operand)[index];
            }
            values::copy_most_attributes(operand, result, true)?;
            Ok(result)
        }
        SexpType::Logical
            if call.reusable == Some(operand)
                && kernels::fits(operand, SexpType::Logical, count) =>
        {
            kernels::not(None, values::ints_mut(operand));
            Ok(operand)
        }
        SexpType::Logical | SexpType::Integer | SexpType::Real | SexpType::Complex => {
            let result = values::alloc_uninit(SexpType::Logical, count)?;
            let flags = values::ints_mut(result);
            match operand.kind() {
                SexpType::Logical => kernels::not(Some(values::ints(operand)), flags),
                SexpType::Integer => {
                    for (flag, &value) in flags.iter_mut().zip(values::ints(operand)) {
                        *flag = if value == NA_INTEGER {
                            NA_LOGICAL
                        } else {
                            i32::from(value == 0)
                        };
                    }
                }
                SexpType::Real => {
                    for (flag, &value) in flags.iter_mut().zip(values::reals(operand)) {
                        *flag = if value.is_nan() {
                            NA_LOGICAL
                        } else {
                            i32::from(value == 0.0)
                        };
                    }
                }
                _ => {
                    for (index, flag) in flags.iter_mut().enumerate() {
                        *flag = logical_at(operand, index);
                    }
                    kernels::not(None, flags);
                }
            }
            for symbol in [symbols().names, symbols().dim, symbols().dimnames] {
                let value = get_attr(operand, symbol);
                if value != nil() {
                    values::set_attr(result, symbol, value)?;
                }
            }
            if operand.kind() == SexpType::Logical {
                values::copy_most_attributes(operand, result, true)?;
            }
            Ok(result)
        }
        // GNU R negates any empty vector, so `!character()` is `logical(0)`, but `!NULL` is
        // an error because NULL is not a vector there.
        _ if count == 0 && operand != nil() => alloc(SexpType::Logical, 0),
        _ => Err(call.error("invalid argument type")),
    }
}

// The Math group.

macro_rules! math_functions {
    ($($variant:ident = $name:literal),* $(,)?) => {
        /// The math functions an element-wise tree can apply, by their base names. A function's
        /// position here is its index in a fusion program.
        pub const MATHS: [(Math, &str); [$(Math::$variant),*].len()] = [$((Math::$variant, $name)),*];

        #[derive(Clone, Copy, PartialEq, Eq)]
        pub enum Math {
            $($variant),*
        }

        /// The position in [`MATHS`] of the math function called `name`. A `match` on the name
        /// rather than a scan of the table, since the compiler asks this of every call it sees.
        pub fn math_index(name: &str) -> Option<usize> {
            match name {
                $($name => Some(Math::$variant as usize),)*
                _ => None,
            }
        }
    };
}

math_functions! {
    Abs = "abs",
    Sign = "sign",
    Sqrt = "sqrt",
    Floor = "floor",
    Ceiling = "ceiling",
    Trunc = "trunc",
    Exp = "exp",
    Expm1 = "expm1",
    Log1p = "log1p",
    Log2 = "log2",
    Log10 = "log10",
    Cos = "cos",
    Sin = "sin",
    Tan = "tan",
    Cospi = "cospi",
    Sinpi = "sinpi",
    Tanpi = "tanpi",
    Acos = "acos",
    Asin = "asin",
    Atan = "atan",
    Cosh = "cosh",
    Sinh = "sinh",
    Tanh = "tanh",
    Acosh = "acosh",
    Asinh = "asinh",
    Atanh = "atanh",
    Gamma = "gamma",
    Lgamma = "lgamma",
    Digamma = "digamma",
    Trigamma = "trigamma",
}

pub fn math_value(function: Math, x: f64) -> f64 {
    math_value_at(function, x, x == 0.0 && r_at_least(4, 6))
}

/// [`math_value`] with the release test hoisted out: `unsigned_zero` is whether the emulated
/// GNU R answers a zero argument with a positive zero, so a loop asks once per vector.
#[inline(always)]
pub fn math_value_at(function: Math, x: f64, unsigned_zero: bool) -> f64 {
    use std::f64::consts::PI;
    // GNU R 4.6's `math1_ari` answers these functions at a zero argument with a positive zero,
    // so a negative zero loses its sign.
    if unsigned_zero
        && x == 0.0
        && matches!(
            function,
            Math::Expm1
                | Math::Log1p
                | Math::Sin
                | Math::Asin
                | Math::Tan
                | Math::Atan
                | Math::Sinh
                | Math::Tanh
                | Math::Asinh
                | Math::Atanh
        )
    {
        return 0.0;
    }
    match function {
        Math::Abs => x.abs(),
        Math::Sign => {
            if x.is_nan() {
                x
            } else if x > 0.0 {
                1.0
            } else if x < 0.0 {
                -1.0
            } else {
                0.0
            }
        }
        Math::Sqrt => x.sqrt(),
        Math::Floor => x.floor(),
        Math::Ceiling => x.ceil(),
        Math::Trunc => x.trunc(),
        Math::Exp => x.exp(),
        // SAFETY: pure libm functions.
        Math::Expm1 => unsafe { expm1(x) },
        Math::Log1p => unsafe { log1p(x) },
        Math::Log2 => x.log2(),
        Math::Log10 => x.log10(),
        Math::Cos => x.cos(),
        Math::Sin => x.sin(),
        Math::Tan => x.tan(),
        Math::Cospi => {
            let reduced = periodic_remainder(x.abs(), 2.0);
            if reduced == 0.5 || reduced == 1.5 {
                0.0
            } else if reduced == 1.0 {
                -1.0
            } else if reduced == 0.0 {
                1.0
            } else {
                (PI * reduced).cos()
            }
        }
        Math::Sinpi => {
            let mut reduced = periodic_remainder(x, 2.0);
            if reduced <= -1.0 {
                reduced += 2.0;
            } else if reduced > 1.0 {
                reduced -= 2.0;
            }
            if reduced == 0.0 || reduced == 1.0 {
                0.0
            } else if reduced == 0.5 {
                1.0
            } else if reduced == -0.5 {
                -1.0
            } else {
                (PI * reduced).sin()
            }
        }
        Math::Tanpi => {
            // Reducing into (-1/2, 1/2] is exact, so values one period apart agree exactly.
            let mut reduced = periodic_remainder(x, 1.0);
            if reduced > 0.5 {
                reduced -= 1.0;
            } else if reduced <= -0.5 {
                reduced += 1.0;
            }
            if reduced == 0.0 {
                0.0
            } else if reduced == 0.5 {
                f64::NAN
            } else if reduced == 0.25 || reduced == -0.25 {
                reduced * 4.0
            } else {
                (PI * reduced).tan()
            }
        }
        Math::Acos => x.acos(),
        Math::Asin => x.asin(),
        Math::Atan => x.atan(),
        Math::Cosh => x.cosh(),
        Math::Sinh => x.sinh(),
        Math::Tanh => x.tanh(),
        Math::Acosh => x.acosh(),
        Math::Asinh => x.asinh(),
        Math::Atanh => x.atanh(),
        Math::Gamma => rmath::gammafn(x),
        Math::Lgamma => rmath::lgammafn(x),
        Math::Digamma => rmath::psigamma(x, 0.0),
        Math::Trigamma => rmath::psigamma(x, 1.0),
    }
}

/// `fmod(x, period)` for a power-of-two `period`: `x / period`, its truncation and the
/// product are exact, and so is the difference, whose bits are the low bits of `x`. It is
/// `fmod`'s value without `fmod`'s bit-by-bit loop, except that an exact multiple of a negative
/// `x` gives a positive zero.
#[inline(always)]
fn periodic_remainder(x: f64, period: f64) -> f64 {
    x - period * (x / period).trunc()
}

unsafe fn math1(call: &Call<'_>, function: Math) -> R<Sexp> {
    let operand = values::materialize(call.arg(0))?;
    if let Some(value) = kernels::unary(call.call, function, operand, call.reusable)? {
        return Ok(value);
    }
    let count = length(operand);
    match operand.kind() {
        // GNU R's `abs` keeps integers and turns logicals into integers, unlike the other math
        // functions, which give doubles.
        SexpType::Integer | SexpType::Logical if matches!(function, Math::Abs) => {
            let result = alloc(SexpType::Integer, count)?;
            kernels::abs_integers(Some(values::ints(operand)), values::ints_mut(result));
            values::copy_most_attributes(operand, result, true)?;
            Ok(result)
        }
        SexpType::Real | SexpType::Integer | SexpType::Logical => {
            let result = values::alloc_uninit(SexpType::Real, count)?;
            let produced_nan =
                kernels::math(function, Some(numbers(operand)), values::reals_mut(result));
            values::copy_most_attributes(operand, result, true)?;
            if produced_nan {
                warn_of_nan(function, call.call)?;
            }
            Ok(result)
        }
        SexpType::Complex => complex_math(call, function, operand),
        _ => Err(call.error("non-numeric argument to mathematical function")),
    }
}

/// The warning of a math function that made a NaN from a number, against its own `call`. GNU R's
/// `log2` and `log10` alone name the closure that called them.
pub unsafe fn warn_of_nan(function: Math, call: Sexp) -> R<()> {
    match function {
        Math::Log2 | Math::Log10 => conditions::warning("NaNs produced"),
        _ => conditions::warning_call(call, "NaNs produced"),
    }
}

/// A math function of a complex vector, as GNU R's `complex_math1` and `do_cmathfuns` compute
/// it: `abs` is the modulus, `NA` in either part gives `NA`, and a NaN from numbers warns.
unsafe fn complex_math(call: &Call<'_>, function: Math, operand: Sexp) -> R<Sexp> {
    let count = length(operand);
    if function == Math::Abs {
        let result = values::alloc_uninit(SexpType::Real, count)?;
        for (slot, value) in values::reals_mut(result)
            .iter_mut()
            .zip(values::complexes(operand))
        {
            *slot = value.r.hypot(value.i);
        }
        values::copy_most_attributes(operand, result, true)?;
        return Ok(result);
    }
    // GNU R names an unimplemented function before it reads any element, so an empty vector
    // fails too.
    match function {
        Math::Log2 => return complex_log(operand, "log2", Some(2.0)),
        Math::Log10 => return complex_log(operand, "log10", Some(10.0)),
        Math::Sqrt
        | Math::Exp
        | Math::Cos
        | Math::Sin
        | Math::Tan
        | Math::Acos
        | Math::Asin
        | Math::Atan
        | Math::Cosh
        | Math::Sinh
        | Math::Tanh
        | Math::Acosh
        | Math::Asinh
        | Math::Atanh => {}
        _ => return Err(call.error("unimplemented complex function")),
    }
    let result = values::alloc_uninit(SexpType::Complex, count)?;
    let mut produced_nan = false;
    for index in 0..count {
        let z = values::complexes(operand)[index];
        if is_na_real(z.r) || is_na_real(z.i) {
            values::complexes_mut(result)[index] = Rcomplex {
                r: NA_REAL,
                i: NA_REAL,
            };
            continue;
        }
        let value = match function {
            Math::Sqrt => csqrt(z),
            Math::Exp => cexp(z),
            Math::Cos => ccos(z),
            Math::Sin => csin(z),
            Math::Tan => complex_tan(z),
            Math::Tanh => ctanh(z),
            Math::Acos => complex_acos(z),
            Math::Asin => complex_asin(z),
            Math::Atan => complex_atan(z),
            Math::Cosh => ccosh(z),
            Math::Sinh => csinh(z),
            Math::Acosh => times_i(complex_acos(z)),
            Math::Asinh => times_minus_i(complex_asin(times_i(z))),
            Math::Atanh => times_minus_i(complex_atan(times_i(z))),
            _ => return Err(call.error("unimplemented complex function")),
        };
        produced_nan |= (value.r.is_nan() || value.i.is_nan()) && !(z.r.is_nan() || z.i.is_nan());
        values::complexes_mut(result)[index] = value;
    }
    values::copy_most_attributes(operand, result, true)?;
    if produced_nan {
        conditions::warning_call(
            call.call,
            format!(
                "NaNs produced in function \"{}\"",
                MATHS[function as usize].1
            ),
        )?;
    }
    Ok(result)
}

// GNU R's corrections of the C99 complex functions, from its `complex.c`.

/// `z * I` as the full complex product, which decides the sign of a zero part and makes the
/// other part of an infinite one NaN.
fn times_i(z: Rcomplex) -> Rcomplex {
    complex_multiply(z, Rcomplex { r: 0.0, i: 1.0 })
}

fn times_minus_i(z: Rcomplex) -> Rcomplex {
    complex_multiply(Rcomplex { r: -0.0, i: -1.0 }, z)
}

/// Far from the real axis the imaginary part of the tangent is `±1`, which some C libraries
/// return as NaN. The tiny real part stays as the library computed it.
unsafe fn complex_tan(z: Rcomplex) -> Rcomplex {
    let result = ctan(z);
    if z.i.is_finite() && z.i.abs() > 25.0 {
        return Rcomplex {
            r: result.r,
            i: if z.i < 0.0 { -1.0 } else { 1.0 },
        };
    }
    result
}

/// On the real axis beyond ±1, continuous from below for `x >= 1` and from above for `x <= -1`.
unsafe fn complex_asin(z: Rcomplex) -> Rcomplex {
    if z.i == 0.0 && z.r.abs() > 1.0 {
        let x = z.r;
        let t1 = 0.5 * (x + 1.0).abs();
        let t2 = 0.5 * (x - 1.0).abs();
        let alpha = t1 + t2;
        let mut imaginary = (alpha + (alpha * alpha - 1.0).sqrt()).ln();
        if x > 1.0 {
            imaginary = -imaginary;
        }
        return Rcomplex {
            r: (t1 - t2).asin(),
            i: imaginary,
        };
    }
    casin(z)
}

unsafe fn complex_acos(z: Rcomplex) -> Rcomplex {
    if z.i == 0.0 && z.r.abs() > 1.0 {
        let asin = complex_asin(z);
        return Rcomplex {
            r: std::f64::consts::FRAC_PI_2 - asin.r,
            i: -asin.i,
        };
    }
    cacos(z)
}

unsafe fn complex_atan(z: Rcomplex) -> Rcomplex {
    if z.r == 0.0 && z.i.abs() > 1.0 {
        let y = z.i;
        let real = if y > 0.0 {
            std::f64::consts::FRAC_PI_2
        } else {
            -std::f64::consts::FRAC_PI_2
        };
        let imaginary = 0.25 * (((1.0 + y) * (1.0 + y)) / ((1.0 - y) * (1.0 - y))).ln();
        // GNU R returns `real + imaginary * I`, a full complex product, so the real part picks up
        // `imaginary * 0`: an infinite `y` makes the imaginary part NaN, and then both are NaN.
        return Rcomplex {
            r: real + imaginary * 0.0,
            i: imaginary,
        };
    }
    catan(z)
}

unsafe fn do_log(call: &Call<'_>) -> R<Sexp> {
    let (matched, _) = call.match_args(&["x", "base"])?;
    // GNU R's class for the error says how many arguments the call wrote.
    let reader = if call.len() == 1 {
        ArgumentReader::Log1
    } else {
        ArgumentReader::Log2
    };
    let operand = present(matched[0]).ok_or_else(|| missing_argument(call.call, "x", reader))?;
    let operand = values::materialize(operand)?;
    if let Some(base) = present(matched[1]) {
        let base = values::materialize(base)?;
        if operand.kind() == SexpType::Complex || base.kind() == SexpType::Complex {
            return complex_log_base(operand, base);
        }
        return math2_values(operand, base, Some(call.call), log_base);
    }
    match operand.kind() {
        SexpType::Integer | SexpType::Logical | SexpType::Real => {
            let count = length(operand);
            let result = alloc(SexpType::Real, count)?;
            if operand.kind() == SexpType::Real {
                let source = Reals::Doubles(values::reals(operand));
                let output = values::reals_mut(result);
                if let Some(produced_nan) =
                    kernels::vector_lanes(vector_math::log, Some(source), output, f64::ln)
                {
                    values::copy_most_attributes(operand, result, true)?;
                    if produced_nan {
                        conditions::warning_call(call.call, "NaNs produced")?;
                    }
                    return Ok(result);
                }
            }
            let mut produced_nan = false;
            for index in 0..count {
                let x = real_at(operand, index);
                let value = if is_na_real(x) { NA_REAL } else { x.ln() };
                if value.is_nan() && !x.is_nan() {
                    produced_nan = true;
                }
                values::reals_mut(result)[index] = value;
            }
            values::copy_most_attributes(operand, result, true)?;
            if produced_nan {
                conditions::warning_call(call.call, "NaNs produced")?;
            }
            Ok(result)
        }
        SexpType::Complex => complex_log(operand, "log", None),
        _ => Err(call.error("non-numeric argument to mathematical function")),
    }
}

/// GNU R's `logbase`: bases 10 and 2 take the exact `log10` and `log2`, and any other base
/// divides logarithms that are `-Inf` at zero and `NaN` below it.
fn log_base(x: f64, base: f64) -> f64 {
    let log = |value: f64| {
        if value > 0.0 {
            value.ln()
        } else if value == 0.0 {
            f64::NEG_INFINITY
        } else {
            f64::NAN
        }
    };
    if base == 10.0 && x > 0.0 {
        x.log10()
    } else if base == 2.0 && x > 0.0 {
        x.log2()
    } else if base == 10.0 || base == 2.0 {
        log(x)
    } else {
        log(x) / log(base)
    }
}

/// `log(x, base)` when either operand is complex, GNU R's `complex_math2`: both are recycled
/// and divided as `clog(x) / clog(base)`, and only a pair of complex `NA`s gives `NA`.
unsafe fn complex_log_base(operand: Sexp, base: Sexp) -> R<Sexp> {
    let left = coerce_vector(operand, SexpType::Complex)?;
    crate::heap().root(left);
    let right = coerce_vector(base, SexpType::Complex)?;
    crate::heap().root(right);
    let (left_length, right_length) = (length(left), length(right));
    if left_length == 0 || right_length == 0 {
        return alloc(SexpType::Complex, 0);
    }
    let count = left_length.max(right_length);
    let result = values::alloc_uninit(SexpType::Complex, count)?;
    let mut produced_nan = false;
    let is_na = |z: Rcomplex| is_na_real(z.r) && is_na_real(z.i);
    let is_nan = |z: Rcomplex| z.r.is_nan() || z.i.is_nan();
    for index in 0..count {
        let z = values::complexes(left)[index % left_length];
        let b = values::complexes(right)[index % right_length];
        let value = if is_na(z) && is_na(b) {
            Rcomplex {
                r: NA_REAL,
                i: NA_REAL,
            }
        } else {
            let value = complex_divide(clog(z), clog(b));
            produced_nan |= is_nan(value) && !(is_nan(z) || is_nan(b));
            value
        };
        values::complexes_mut(result)[index] = value;
    }
    if produced_nan {
        conditions::warning("NaNs produced in function \"log\"")?;
    }
    let source = if count == left_length { left } else { right };
    values::copy_most_attributes(source, result, true)?;
    Ok(result)
}

/// `log` of a complex vector: GNU R takes `clog` for one argument and `clog(x) / clog(base)`
/// for two, and only the first passes `NA` through. `log2` and `log10` are the second.
unsafe fn complex_log(operand: Sexp, name: &str, base: Option<f64>) -> R<Sexp> {
    let count = length(operand);
    let result = values::alloc_uninit(SexpType::Complex, count)?;
    let divisor = base.map(|base| clog(Rcomplex { r: base, i: 0.0 }));
    let mut produced_nan = false;
    for index in 0..count {
        let z = values::complexes(operand)[index];
        if divisor.is_none() && (is_na_real(z.r) || is_na_real(z.i)) {
            values::complexes_mut(result)[index] = Rcomplex {
                r: NA_REAL,
                i: NA_REAL,
            };
            continue;
        }
        let value = match divisor {
            Some(divisor) => complex_divide(clog(z), divisor),
            None => clog(z),
        };
        produced_nan |= (value.r.is_nan() || value.i.is_nan()) && !(z.r.is_nan() || z.i.is_nan());
        values::complexes_mut(result)[index] = value;
    }
    values::copy_most_attributes(operand, result, true)?;
    if produced_nan {
        conditions::warning(format!("NaNs produced in function \"{name}\""))?;
    }
    Ok(result)
}

/// `signif` of a complex number, GNU R's `z_prec_r`: both parts are rounded to the same
/// decimal place, the one that leaves the larger finite part `digits` significant digits, so
/// the smaller part keeps only the decimals the larger one has.
fn signif_complex(z: Rcomplex, digits: f64) -> Rcomplex {
    const MAX_DIGITS: i32 = 22;
    let larger = [z.r.abs(), z.i.abs()]
        .into_iter()
        .filter(|part| part.is_finite())
        .fold(0.0, f64::max);
    if larger == 0.0 {
        return z;
    }
    if !digits.is_finite() {
        return if digits > 0.0 {
            z
        } else {
            Rcomplex { r: 0.0, i: 0.0 }
        };
    }
    let dig = rmath::c_int_cast((digits + 0.5).floor()).max(1);
    if dig > MAX_DIGITS {
        return z;
    }
    let decimals = dig - larger.log10().floor() as i32 - 1;
    if decimals > 306 {
        // 10^decimals would overflow, so the parts are scaled up first.
        let pow10 = 1.0e4;
        let digits = (decimals - 4) as f64;
        return Rcomplex {
            r: rmath::fround(pow10 * z.r, digits) / pow10,
            i: rmath::fround(pow10 * z.i, digits) / pow10,
        };
    }
    let digits = decimals as f64;
    Rcomplex {
        r: rmath::fround(z.r, digits),
        i: rmath::fround(z.i, digits),
    }
}

unsafe fn round_like(call: &Call<'_>, significant: bool) -> R<Sexp> {
    // Through R 4.3, GNU R counts the arguments before matching them, and blames the calling
    // closure for a wrong count or a lone argument that is not `x`. From R 4.4 on, matching
    // against `x` and `digits` alone reports what does not fit as an unused argument.
    let counts_first = !crate::system::r_at_least(4, 4);
    if counts_first && (call.is_empty() || call.len() > 2) {
        let name = if significant { "signif" } else { "round" };
        return Err(error(format!(
            "{} arguments passed to '{name}' which requires 1 or 2 arguments",
            call.len()
        )));
    }
    let missing_operand = "argument \"x\" is missing, with no default";
    if counts_first
        && let [only] = call.args
        && only.tag != nil()
        && values::symbol_name(only.tag) != "x"
    {
        return Err(error(missing_operand));
    }
    let (matched, _) = call.match_args(&["x", "digits"])?;
    let operand = present(matched[0])
        .ok_or_else(|| missing_argument(call.call, "x", ArgumentReader::Math))?;
    let digits = present(matched[1]);
    if digits.is_some_and(|digits| length(digits) == 0) {
        return Err(call.error("invalid second argument of length 0"));
    }
    // GNU R coerces the digits of a complex `x`, so text parses with a warning.
    if let Some(digits) = digits
        && !(operand.kind() == SexpType::Complex && digits.kind() == SexpType::String)
        && (!matches!(
            digits.kind(),
            SexpType::Integer | SexpType::Logical | SexpType::Real | SexpType::Complex
        ) || operand.kind() != SexpType::Complex && values::inherits(digits, "factor"))
    {
        return Err(call.error("non-numeric argument to mathematical function"));
    }
    if operand.kind() == SexpType::Complex {
        return round_complex(call, operand, digits, significant);
    }
    if digits.is_some_and(|digits| digits.kind() == SexpType::Complex) {
        return Err(call.error("non-numeric argument to mathematical function"));
    }
    let digits = match digits {
        // `NaN` digits give `NaN` where the value is not `NA`, which only the elementwise path
        // tells apart from `NA` digits.
        Some(digits)
            if (length(digits) > 1
                || length(digits) == 1 && values::as_real_scalar(digits).is_nan())
                && matches!(
                    operand.kind(),
                    SexpType::Integer | SexpType::Logical | SexpType::Real
                ) =>
        {
            return round_recycled(operand, digits, significant);
        }
        Some(digits) => values::as_real_scalar(digits),
        None => {
            if significant {
                6.0
            } else {
                0.0
            }
        }
    };
    let operand = values::materialize(operand)?;
    let round = if significant {
        rmath::fprec
    } else {
        rmath::fround
    };
    match operand.kind() {
        SexpType::Real if !significant => round_reals(operand, digits),
        SexpType::Integer | SexpType::Logical | SexpType::Real => {
            let count = length(operand);
            let result = alloc(SexpType::Real, count)?;
            for index in 0..count {
                let x = real_at(operand, index);
                values::reals_mut(result)[index] = if is_na_real(x) {
                    NA_REAL
                } else {
                    round(x, digits)
                };
            }
            values::copy_most_attributes(operand, result, true)?;
            Ok(result)
        }
        _ => Err(call.error("non-numeric argument to mathematical function")),
    }
}

/// `round` or `signif` of a complex `x`; the real parts of complex `digits` count. As in GNU R's
/// `complex_math2`, an empty `x` gives a plain empty vector.
unsafe fn round_complex(
    call: &Call<'_>,
    operand: Sexp,
    digits: Option<Sexp>,
    significant: bool,
) -> R<Sexp> {
    let operand = coerce_vector(operand, SexpType::Complex)?;
    crate::heap().root(operand);
    let digits = match digits {
        Some(digits) if length(digits) == 0 => {
            return Err(call.error("invalid second argument of length 0"));
        }
        Some(digits) => digits,
        None => values::scalar_real(if significant { 6.0 } else { 0.0 })?,
    };
    let digits = coerce_vector(digits, SexpType::Complex)?;
    crate::heap().root(digits);
    let (operand_count, digits_count) = (length(operand), length(digits));
    if operand_count == 0 {
        return alloc(SexpType::Complex, 0);
    }
    let count = operand_count.max(digits_count);
    let result = alloc(SexpType::Complex, count)?;
    for index in 0..count {
        let z = values::complexes(operand)[index % operand_count];
        let digits = values::complexes(digits)[index % digits_count].r;
        values::complexes_mut(result)[index] = if significant {
            signif_complex(z, digits)
        } else {
            Rcomplex {
                r: rmath::fround(z.r, digits),
                i: rmath::fround(z.i, digits),
            }
        };
    }
    let source = if operand_count >= digits_count {
        operand
    } else {
        digits
    };
    values::copy_most_attributes(source, result, true)?;
    Ok(result)
}

/// `round(x)` or `round(x, digits)` with positional arguments, `x` a double, integer or logical
/// vector that does not dispatch and `digits` one number that is not `NaN`.
unsafe fn direct_round(_call: Sexp, args: &[Sexp]) -> R<Option<Sexp>> {
    let (operand, digits) = match *args {
        [operand] => (operand, 0.0),
        [operand, digits] => {
            if !matches!(
                digits.kind(),
                SexpType::Real | SexpType::Integer | SexpType::Logical
            ) || length(digits) != 1
                || digits.is_object()
            {
                return Ok(None);
            }
            let digits = values::as_real_scalar(digits);
            if digits.is_nan() {
                return Ok(None);
            }
            (operand, digits)
        }
        _ => return Ok(None),
    };
    if operand.is_object() || operand.is_altrep() {
        return Ok(None);
    }
    match operand.kind() {
        SexpType::Real => round_reals(operand, digits).map(Some),
        SexpType::Integer | SexpType::Logical => {
            let count = length(operand);
            let result = alloc(SexpType::Real, count)?;
            for (out, &value) in values::reals_mut(result)
                .iter_mut()
                .zip(values::ints(operand))
            {
                *out = if value == NA_INTEGER {
                    NA_REAL
                } else {
                    rmath::fround(value as f64, digits)
                };
            }
            values::copy_most_attributes(operand, result, true)?;
            Ok(Some(result))
        }
        _ => Ok(None),
    }
}

/// `round(x, digits)` of a materialized double vector, keeping its attributes.
unsafe fn round_reals(operand: Sexp, digits: f64) -> R<Sexp> {
    let result = alloc(SexpType::Real, length(operand))?;
    rmath::fround_slice(values::reals(operand), digits, values::reals_mut(result));
    if operand.attrib() != nil() {
        values::copy_most_attributes(operand, result, true)?;
    }
    Ok(result)
}

/// `round` or `signif` with several `digits`, recycled against `x` as GNU R's `math2` recycles
/// them; the attributes come from the longer argument.
unsafe fn round_recycled(operand: Sexp, digits: Sexp, significant: bool) -> R<Sexp> {
    let operand = values::materialize(operand)?;
    let digits = coerce_vector(digits, SexpType::Real)?;
    let (operand_count, digits_count) = (length(operand), length(digits));
    let count = if operand_count == 0 {
        0
    } else {
        operand_count.max(digits_count)
    };
    let result = alloc(SexpType::Real, count)?;
    let round = if significant {
        rmath::fprec
    } else {
        rmath::fround
    };
    for index in 0..count {
        let x = real_at(operand, index % operand_count);
        let digit = values::reals(digits)[index % digits_count];
        // GNU R's `math2`: `NA` in either argument gives `NA`, and otherwise `NaN` gives `NaN`.
        values::reals_mut(result)[index] = if is_na_real(x) || is_na_real(digit) {
            NA_REAL
        } else if x.is_nan() || digit.is_nan() {
            f64::NAN
        } else {
            round(x, digit)
        };
    }
    // An empty `x` gives an empty result, which keeps its attributes.
    let source = if operand_count == count {
        operand
    } else {
        digits
    };
    values::copy_most_attributes(source, result, true)?;
    Ok(result)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Cumulative {
    Sum,
    Product,
    Max,
    Min,
}

unsafe fn cumulative(call: &Call<'_>, kind: Cumulative) -> R<Sexp> {
    let operand = values::materialize(call.arg(0))?;
    if operand.kind() == SexpType::Expression {
        return Err(error("'list' object cannot be coerced to type 'double'"));
    }
    let count = length(operand);
    let names = values::names(operand);
    let result = match (operand.kind(), kind) {
        (
            SexpType::Integer | SexpType::Logical,
            Cumulative::Sum | Cumulative::Max | Cumulative::Min,
        ) => {
            // Every slot is written below, so the result skips zeroing, which costs as much as the
            // loop on a long vector.
            let result = values::alloc_uninit(SexpType::Integer, count)?;
            let mut accumulator: Option<i64> = None;
            let mut overflow = false;
            for index in 0..count {
                let value = values::ints(operand)[index];
                if value == NA_INTEGER {
                    for slot in &mut values::ints_mut(result)[index..] {
                        *slot = NA_INTEGER;
                    }
                    break;
                }
                let next = match (accumulator, kind) {
                    (None, _) => value as i64,
                    (Some(total), Cumulative::Sum) => total + value as i64,
                    (Some(total), Cumulative::Max) => total.max(value as i64),
                    (Some(total), _) => total.min(value as i64),
                };
                if next > i32::MAX as i64 || next < -(i32::MAX as i64) {
                    overflow = true;
                    for slot in &mut values::ints_mut(result)[index..] {
                        *slot = NA_INTEGER;
                    }
                    break;
                }
                accumulator = Some(next);
                values::ints_mut(result)[index] = next as i32;
            }
            if overflow {
                conditions::warning("integer overflow in 'cumsum'; use 'cumsum(as.numeric(.))'")?;
            }
            result
        }
        (SexpType::Real, Cumulative::Sum | Cumulative::Product) => {
            let result = values::alloc_uninit(SexpType::Real, count)?;
            let out = values::reals_mut(result);
            if kind == Cumulative::Sum {
                long_double::running_sums(values::reals(operand), out);
            } else {
                long_double::running_products(values::reals(operand), out);
            }
            // GNU R marks every total from the first NA on as NA, whatever NaN came before it.
            if out.last().is_some_and(|total| total.is_nan())
                && let Some(first) = values::reals(operand)
                    .iter()
                    .position(|&value| is_na_real(value))
            {
                out[first..].fill(NA_REAL);
            }
            result
        }
        (SexpType::Real, Cumulative::Max | Cumulative::Min) => {
            let result = values::alloc_uninit(SexpType::Real, count)?;
            let data = values::reals(operand);
            let out = values::reals_mut(result);
            let mut accumulator = if kind == Cumulative::Max {
                f64::NEG_INFINITY
            } else {
                f64::INFINITY
            };
            // The comparisons are GNU R's, which keep the new element on a tie, so a signed zero
            // follows it on every target. The loop only tests for NaN, and the first one hands
            // over to the tail below.
            let mut first_nan = data.len();
            for (index, (&value, out)) in data.iter().zip(out.iter_mut()).enumerate() {
                if value.is_nan() {
                    first_nan = index;
                    break;
                }
                accumulator = if kind == Cumulative::Max {
                    if accumulator > value {
                        accumulator
                    } else {
                        value
                    }
                } else if accumulator < value {
                    accumulator
                } else {
                    value
                };
                *out = accumulator;
            }
            // From the first NaN on every result is NaN, and from the first NA on it is NA.
            let mut seen_na = false;
            for (&value, out) in data[first_nan..].iter().zip(&mut out[first_nan..]) {
                seen_na |= is_na_real(value);
                *out = if seen_na { NA_REAL } else { f64::NAN };
            }
            result
        }
        // Everything else is the product of integers or logicals, which GNU R widens to double
        // before it multiplies in long double.
        (SexpType::Integer | SexpType::Logical, _) => {
            let widened = alloc(SexpType::Real, count)?;
            for index in 0..count {
                values::reals_mut(widened)[index] = real_at(operand, index);
            }
            let result = alloc(SexpType::Real, count)?;
            long_double::running_products(values::reals(widened), values::reals_mut(result));
            if values::reals(result)
                .last()
                .is_some_and(|total| total.is_nan())
                && let Some(first) = values::reals(widened)
                    .iter()
                    .position(|&value| is_na_real(value))
            {
                values::reals_mut(result)[first..].fill(NA_REAL);
            }
            result
        }
        (SexpType::Complex, Cumulative::Sum | Cumulative::Product) => {
            let result = alloc(SexpType::Complex, count)?;
            let mut accumulator = match kind {
                Cumulative::Sum => Rcomplex { r: 0.0, i: 0.0 },
                _ => Rcomplex { r: 1.0, i: 0.0 },
            };
            for index in 0..count {
                let z = values::complexes(operand)[index];
                accumulator = match kind {
                    Cumulative::Sum => Rcomplex {
                        r: accumulator.r + z.r,
                        i: accumulator.i + z.i,
                    },
                    // The plain formula, without the recovery of infinite products.
                    _ => Rcomplex {
                        r: accumulator.r * z.r - accumulator.i * z.i,
                        i: accumulator.r * z.i + accumulator.i * z.r,
                    },
                };
                values::complexes_mut(result)[index] = accumulator;
            }
            result
        }
        (SexpType::Complex, _) => {
            if count == 0 {
                alloc(SexpType::Complex, 0)?
            } else {
                return Err(
                    call.error(format!("'{}' not defined for complex numbers", call.name()))
                );
            }
        }
        (SexpType::Nil, _) => return alloc(SexpType::Real, 0),
        // GNU R coerces anything but integers and complexes to double first, so a list of
        // numbers (`cumprod(lapply(x, length))`) or raw bytes work.
        _ => {
            let converted = coerce_vector(operand, SexpType::Real)?;
            let args = [Arg {
                tag: nil(),
                value: converted,
            }];
            let inner = Call {
                call: call.call,
                op: call.op,
                args: &args,
                rho: call.rho,
                frame: call.frame,
                reusable: None,
            };
            return cumulative(&inner, kind);
        }
    };
    if names != nil() {
        values::set_attr(result, symbols().names, names)?;
    }
    Ok(result)
}

// The Summary group.

#[derive(Clone, Copy, PartialEq, Eq)]
enum Summary {
    Sum,
    Product,
    Max,
    Min,
}

/// The answer of an integer or double ALTREP vector's class when the vector is the only value
/// summarized, as GNU R asks the class before it reads any element; `None` when the class has
/// none and the elements must be read.
unsafe fn altrep_summary(call: &Call<'_>, function: Summary) -> R<Option<Sexp>> {
    let which = match function {
        Summary::Sum => AltrepSummary::Sum,
        Summary::Min => AltrepSummary::Min,
        Summary::Max => AltrepSummary::Max,
        Summary::Product => return Ok(None),
    };
    let na_rm = symbols().na_rm;
    let mut values = call.args.iter().filter(|arg| arg.tag != na_rm);
    let (Some(only), None) = (values.next(), values.next()) else {
        return Ok(None);
    };
    let x = only.value;
    if !x.is_altrep() || !matches!(x.kind(), SexpType::Integer | SexpType::Real) {
        return Ok(None);
    }
    let remove_na = summary_na_rm(call)?;
    handles::with_result(|context| {
        let x = context.root(Gc::<Alt>::adopt(x));
        let answer = (interp().hooks.altrep_summary)(context, x, which, remove_na)?;
        Ok(answer.map(|answer| answer.raw()))
    })
}

/// How a summary reads a compact sequence. GNU R's `sum`, `min`, `max` and `prod` read one by
/// region, which leaves it compact, while `range` combines its arguments with `c()` first,
/// which expands it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SequenceRead {
    /// Only the two ends matter, as for `min` and `max`.
    Ends,
    /// Every element, read into a fresh vector.
    Contents,
    /// Every element, through the sequence's own expansion.
    Expand,
}

/// The values a summary function reduces, and whether `na.rm` was set.
unsafe fn summary_args(call: &Call<'_>, read: SequenceRead) -> R<SmallVec<[Sexp; 4]>> {
    let mut items = SmallVec::new();
    for value in summary_values(call) {
        let item = match values::compact_sequence(value) {
            _ if read == SequenceRead::Expand => values::materialize(value)?,
            Some((count, first, increment)) if count > 0 && read == SequenceRead::Ends => {
                let ends = values::alloc_uninit(value.kind(), 2)?;
                let last = first + increment * (count - 1) as f64;
                if value.kind() == SexpType::Integer {
                    ends.slice_mut::<i32>()
                        .copy_from_slice(&[first as i32, last as i32]);
                } else {
                    ends.slice_mut::<f64>().copy_from_slice(&[first, last]);
                }
                crate::heap().root(ends);
                ends
            }
            Some(_) => {
                let contents = values::read_contents(value)?;
                crate::heap().root(contents);
                contents
            }
            None => values::materialize(value)?,
        };
        items.push(item);
    }
    Ok(items)
}

unsafe fn summary_na_rm(call: &Call<'_>) -> R<bool> {
    call.args
        .iter()
        .rfind(|arg| arg.tag == symbols().na_rm)
        .map_or(Ok(false), |arg| values::strict_flag(arg.value, call.call))
}

/// The arguments a summary function reduces. NULL holds no values, and reading its elements
/// as integers would see garbage.
fn summary_values<'a>(call: &'a Call<'_>) -> impl Iterator<Item = Sexp> + 'a {
    call.args
        .iter()
        .filter(|arg| arg.tag != symbols().na_rm && arg.value != nil())
        .map(|arg| arg.value)
}

unsafe fn summary(call: &Call<'_>, function: Summary) -> R<Sexp> {
    if let Some(answer) = altrep_summary(call, function)? {
        return Ok(answer);
    }
    let items = summary_args(
        call,
        match function {
            Summary::Min | Summary::Max => SequenceRead::Ends,
            Summary::Sum | Summary::Product => SequenceRead::Contents,
        },
    )?;
    let na_rm = summary_na_rm(call)?;
    for item in &items {
        // GNU R's types: `sum` and `prod` take complex but not character, `min` and `max` the
        // reverse, and none takes raw.
        let valid = match item.kind() {
            SexpType::Logical | SexpType::Integer | SexpType::Real => true,
            SexpType::Complex => matches!(function, Summary::Sum | Summary::Product),
            SexpType::String => matches!(function, Summary::Max | Summary::Min),
            _ => false,
        };
        if !valid {
            return Err(call.error(format!(
                "invalid 'type' ({}) of argument",
                crate::coerce::type_name(*item)
            )));
        }
    }
    let kind = items.iter().fold(SexpType::Logical, |kind, item| {
        coerce::higher_type(kind, item.kind())
    });
    match function {
        Summary::Sum => {
            if kind == SexpType::Complex {
                // Each argument totals in long double and is rounded to double before it joins
                // the running total, which is a double.
                let mut total = Rcomplex { r: 0.0, i: 0.0 };
                for &item in &items {
                    let part = if item.kind() == SexpType::Complex {
                        complex_total(values::complexes(item), na_rm)
                    } else {
                        let mut reals = Vec::with_capacity(length(item));
                        for index in 0..length(item) {
                            let value = real_at(item, index);
                            if !(na_rm && value.is_nan()) {
                                reals.push(value);
                            }
                        }
                        Rcomplex {
                            r: long_double::add_all(LongDouble::ZERO, &reals).to_f64(),
                            i: 0.0,
                        }
                    };
                    total.r += part.r;
                    total.i += part.i;
                }
                return values::scalar_complex(total);
            }
            if kind == SexpType::Real {
                // Within one argument the first NaN or NA wins, as GNU R's long double loop gives;
                // each argument's sum is rounded to double and added in double, so
                // `sum(1e308, 1e308, -1e308)` overflows where one argument would not, and across
                // arguments NA outranks NaN.
                let mut total = 0.0;
                let mut na = false;
                for &item in &items {
                    // An integer or logical argument's total is exact in i64, as it is in GNU R's
                    // long double, so both round to double once.
                    if matches!(item.kind(), SexpType::Integer | SexpType::Logical) {
                        let item_sum = match kernels::sum_integers(values::ints(item), na_rm) {
                            Some(item_total) => item_total as f64,
                            None => NA_REAL,
                        };
                        na |= is_na_real(item_sum);
                        total += item_sum;
                        continue;
                    }
                    // The x87 unit is never handed a NaN: an operation on one takes a microcode
                    // assist of about 150 cycles.
                    let item_sum = if item.kind() == SexpType::Real {
                        let reals = values::reals(values::materialize(item)?);
                        if na_rm {
                            long_double::add_all_numbers(LongDouble::ZERO, reals).to_f64()
                        } else {
                            // The first NaN the running sum meets is the answer, whether an
                            // input or one `Inf + -Inf` made. A chunk is searched only once its
                            // sum is NaN, so the x87 unit meets one chunk's NaN operands at most.
                            let mut total = LongDouble::ZERO;
                            let mut answer = None;
                            for chunk in reals.chunks(512) {
                                let before = total;
                                total = long_double::add_all(total, chunk);
                                if !total.to_f64().is_nan() {
                                    continue;
                                }
                                let made = match chunk.iter().position(|value| value.is_nan()) {
                                    Some(index) => {
                                        long_double::add_all(before, &chunk[..index]).to_f64()
                                    }
                                    None => total.to_f64(),
                                };
                                answer = Some(match chunk.iter().find(|value| value.is_nan()) {
                                    Some(&input) if !made.is_nan() => input,
                                    _ => made,
                                });
                                break;
                            }
                            answer.unwrap_or_else(|| total.to_f64())
                        }
                    } else {
                        let mut item_total = LongDouble::ZERO;
                        let mut first_nan = None;
                        for index in 0..length(item) {
                            let value = real_at(item, index);
                            if value.is_nan() {
                                if na_rm {
                                    continue;
                                }
                                first_nan = Some(value);
                                break;
                            }
                            item_total += value;
                        }
                        first_nan.unwrap_or_else(|| item_total.to_f64())
                    };
                    na |= is_na_real(item_sum);
                    total += item_sum;
                }
                return scalar_real(if na { NA_REAL } else { total });
            }
            let mut total: i64 = 0;
            for &item in &items {
                match kernels::sum_integers(values::ints(item), na_rm) {
                    Some(item_total) => total += item_total,
                    None => return scalar_integer(NA_INTEGER),
                }
            }
            // An integer sum too large for an integer is a double, as in R 4.3.
            if total > i32::MAX as i64 || total < -(i32::MAX as i64) {
                return scalar_real(total as f64);
            }
            scalar_integer(total as i32)
        }
        Summary::Product if kind == SexpType::Complex => {
            let mut total = Rcomplex { r: 1.0, i: 0.0 };
            for &item in &items {
                if item.kind() == SexpType::Complex {
                    let part = complex_product_total(values::complexes(item), na_rm);
                    total = Rcomplex {
                        r: total.r * part.r - total.i * part.i,
                        i: total.r * part.i + total.i * part.r,
                    };
                } else {
                    let mut product = LongDouble::from(1.0);
                    for index in 0..length(item) {
                        let value = real_at(item, index);
                        if !(na_rm && value.is_nan()) {
                            product = product * LongDouble::from(value);
                        }
                    }
                    let factor = product.to_f64();
                    total.r *= factor;
                    total.i *= factor;
                }
            }
            values::scalar_complex(total)
        }
        Summary::Product => {
            // Each argument's product accumulates in x87 long double, as GNU R's does, and the
            // arguments' products then multiply as doubles. The first NaN wins, within an
            // argument and across them, so `prod(NaN, NA)` is NaN.
            let mut total: f64 = 1.0;
            for &item in &items {
                let one = LongDouble::from(1.0);
                // As for `sum`, the x87 unit is never handed a NaN.
                let item_product = if item.kind() == SexpType::Real {
                    let reals = values::reals(values::materialize(item)?);
                    if na_rm {
                        long_double::multiply_all_numbers(one, reals).to_f64()
                    } else {
                        long_double::multiply_all(one, reals)
                            .map_or_else(|nan| nan, LongDouble::to_f64)
                    }
                } else {
                    let mut product = one;
                    let mut nan = None;
                    for index in 0..length(item) {
                        let value = real_at(item, index);
                        if na_rm && value.is_nan() {
                            continue;
                        }
                        if value.is_nan() {
                            nan = Some(value);
                            break;
                        }
                        product = product * LongDouble::from(value);
                    }
                    nan.unwrap_or_else(|| product.to_f64())
                };
                if !total.is_nan() {
                    total = if item_product.is_nan() {
                        item_product
                    } else {
                        total * item_product
                    };
                }
            }
            scalar_real(total)
        }
        Summary::Max | Summary::Min => {
            let is_max = function == Summary::Max;
            if kind == SexpType::String {
                return match extreme_text(&items, na_rm, is_max)? {
                    Some(text) => values::scalar_string_charsxp(text),
                    None => {
                        conditions::warning_call(
                            call.call,
                            "no non-missing arguments, returning NA",
                        )?;
                        values::scalar_string_charsxp(values::na_string())
                    }
                };
            }
            extreme(call.call, &numeric_extremes(&items, kind)?, na_rm, is_max)
        }
    }
}

/// The string that `max` (`is_max`) or `min` finds among items of which at least one is a
/// character vector, or `None` without a non-missing element. As in GNU R, the numbers before
/// the first string are compared as numbers, and so are those within one later item, before
/// their extreme becomes a string: `max(c(9, 10), "1")` is `"10"`.
unsafe fn extreme_text(items: &[Sexp], na_rm: bool, is_max: bool) -> R<Option<Sexp>> {
    let numbers = items
        .iter()
        .position(|item| item.kind() == SexpType::String)
        .unwrap_or(items.len());
    let (leading, rest) = items.split_at(numbers);
    let groups = std::iter::once(leading).chain(rest.chunks(1));
    let mut best: Option<Sexp> = None;
    for group in groups {
        let strings = if let [item] = group
            && item.kind() == SexpType::String
        {
            *item
        } else {
            let kind = match group.iter().any(|item| item.kind() == SexpType::Real) {
                true => SexpType::Real,
                false => SexpType::Integer,
            };
            let extremes = numeric_extremes(group, kind)?;
            let Some(value) = extreme_number(&extremes, na_rm, is_max)? else {
                continue;
            };
            values::scalar_string_charsxp(crate::coerce::displayed_element(value, 0)?)?
        };
        crate::heap().root(strings);
        for index in 0..length(strings) {
            let text = values::string_elt(strings, index);
            if text == values::na_string() {
                if na_rm {
                    continue;
                }
                return Ok(Some(text));
            }
            let better = best.is_none_or(|best| {
                let ordering =
                    crate::sort::collate(&values::char_str(text), &values::char_str(best));
                if is_max {
                    ordering.is_gt()
                } else {
                    ordering.is_lt()
                }
            });
            if better {
                best = Some(text);
            }
        }
    }
    Ok(best)
}

/// The extremes of the numeric items of `min`, `max` or `range`, which make one pass over each.
enum NumericExtremes {
    Integer(Extremes<i32>),
    Real(Extremes<f64>),
}

/// [`NumericExtremes`] for items whose highest type is `kind`; anything but a logical or an
/// integer is read as doubles.
unsafe fn numeric_extremes(items: &[Sexp], kind: SexpType) -> R<NumericExtremes> {
    let integral = matches!(kind, SexpType::Integer | SexpType::Logical);
    let mut low_high: Option<(f64, f64)> = None;
    let mut integer: Extremes<i32> = Extremes {
        bounds: None,
        na: false,
        nan: false,
    };
    let mut real: Extremes<f64> = Extremes {
        bounds: None,
        na: false,
        nan: false,
    };
    for &item in items {
        if item == nil() {
            continue;
        }
        let item_extremes = match item.kind() {
            SexpType::Integer | SexpType::Logical => {
                let found = kernels::integer_extremes(values::ints(item));
                if integral {
                    integer.na |= found.na;
                    integer.bounds = match (integer.bounds, found.bounds) {
                        (Some((low, high)), Some((item_low, item_high))) => {
                            Some((low.min(item_low), high.max(item_high)))
                        }
                        (bounds, None) | (None, bounds) => bounds,
                    };
                    continue;
                }
                Extremes {
                    bounds: found
                        .bounds
                        .map(|(low, high)| (f64::from(low), f64::from(high))),
                    na: found.na,
                    nan: false,
                }
            }
            SexpType::Real => kernels::real_extremes(values::reals(values::materialize(item)?)),
            _ => {
                let reals: Vec<f64> = (0..length(item))
                    .map(|index| real_at(item, index))
                    .collect();
                kernels::real_extremes(&reals)
            }
        };
        real.na |= item_extremes.na;
        real.nan |= item_extremes.nan;
        // The earlier of two equal bounds stays, so the first of `0` and `-0` wins.
        low_high = match (low_high, item_extremes.bounds) {
            (Some((low, high)), Some((item_low, item_high))) => Some((
                if item_low < low { item_low } else { low },
                if item_high > high { item_high } else { high },
            )),
            (bounds, None) | (None, bounds) => bounds,
        };
    }
    real.bounds = low_high;
    Ok(if integral {
        NumericExtremes::Integer(integer)
    } else {
        NumericExtremes::Real(real)
    })
}

/// The value of `max` (`is_max`) or `min` for numeric items, or `None` without a non-missing one.
unsafe fn extreme_number(extremes: &NumericExtremes, na_rm: bool, is_max: bool) -> R<Option<Sexp>> {
    match extremes {
        NumericExtremes::Integer(found) if found.na && !na_rm => {
            scalar_integer(NA_INTEGER).map(Some)
        }
        NumericExtremes::Integer(found) => found
            .bounds
            .map(|(low, high)| scalar_integer(if is_max { high } else { low }))
            .transpose(),
        NumericExtremes::Real(found) if found.na && !na_rm => scalar_real(NA_REAL).map(Some),
        NumericExtremes::Real(found) if found.nan && !na_rm => scalar_real(f64::NAN).map(Some),
        NumericExtremes::Real(found) => found
            .bounds
            .map(|(low, high)| scalar_real(if is_max { high } else { low }))
            .transpose(),
    }
}

/// `max` (`is_max`) or `min` of numeric items from their [`NumericExtremes`].
unsafe fn extreme(call: Sexp, extremes: &NumericExtremes, na_rm: bool, is_max: bool) -> R<Sexp> {
    if let Some(value) = extreme_number(extremes, na_rm, is_max)? {
        return Ok(value);
    }
    conditions::warning_call(
        call,
        format!(
            "no non-missing arguments to {}; returning {}",
            if is_max { "max" } else { "min" },
            if is_max { "-Inf" } else { "Inf" }
        ),
    )?;
    scalar_real(if is_max {
        f64::NEG_INFINITY
    } else {
        f64::INFINITY
    })
}

unsafe fn do_range(call: &Call<'_>) -> R<Sexp> {
    // `range.default` tests its flags with `if`, so it words the errors of any but a plain one.
    let plain = |flag: Sexp| {
        matches!(
            flag.kind(),
            SexpType::Logical | SexpType::Integer | SexpType::Real
        ) && length(flag) == 1
            && values::as_logical_scalar(flag) != NA_LOGICAL
    };
    let is_flag = |tag: Sexp| {
        tag == symbols().na_rm || (tag != nil() && values::symbol_name(tag) == "finite")
    };
    if call
        .args
        .iter()
        .any(|arg| is_flag(arg.tag) && !plain(arg.value))
    {
        let default = values::install("range.default")?;
        let function = crate::eval::find_fun(default, values::base_env())?;
        return crate::eval::apply_closure(call.call, function, call.args, call.rho, None);
    }
    let mut items: Vec<Arg> = Vec::new();
    let mut na_rm = None;
    let mut finite = false;
    for arg in call.args {
        if arg.tag != nil() && values::symbol_name(arg.tag) == "finite" {
            finite = values::as_logical_scalar(arg.value) == 1;
        } else if arg.tag == symbols().na_rm {
            na_rm = Some(*arg);
        } else {
            items.push(*arg);
        }
    }
    // `range.default` starts from `c(..., recursive = TRUE)`, which flattens lists and gives
    // mixed arguments one type (`range(TRUE, "a")` compares "TRUE"). Numeric arguments alone
    // skip the copy, as min and max of each give the same answer.
    let mut args = if items.iter().any(|arg| {
        !matches!(
            arg.value.kind(),
            SexpType::Logical | SexpType::Integer | SexpType::Real | SexpType::Nil
        )
    }) {
        vec![Arg {
            tag: nil(),
            value: crate::combine::combine_args(&items, true, false)?,
        }]
    } else {
        items
    };
    args.extend(na_rm);
    if finite {
        let mut filtered = Vec::new();
        for arg in &args {
            if arg.tag == symbols().na_rm {
                continue;
            }
            let value = values::materialize(arg.value)?;
            if matches!(value.kind(), SexpType::Real) {
                let kept: Vec<f64> = values::reals(value)
                    .iter()
                    .copied()
                    .filter(|value| value.is_finite())
                    .collect();
                filtered.push(Arg {
                    tag: nil(),
                    value: values::real_vector(&kept)?,
                });
            } else {
                filtered.push(*arg);
            }
        }
        filtered.push(Arg {
            tag: symbols().na_rm,
            value: values::scalar_bool(true)?,
        });
        args = filtered;
    }
    let inner = Call {
        call: call.call,
        op: call.op,
        args: &args,
        rho: call.rho,
        frame: call.frame,
        reusable: None,
    };
    let items = summary_args(&inner, SequenceRead::Expand)?;
    let na_rm = summary_na_rm(&inner)?;
    let numeric = items.iter().all(|item| {
        *item == nil()
            || matches!(
                item.kind(),
                SexpType::Logical | SexpType::Integer | SexpType::Real
            )
    });
    let (minimum, maximum) = if numeric {
        let kind = items.iter().fold(SexpType::Logical, |kind, item| {
            coerce::higher_type(kind, item.kind())
        });
        let extremes = numeric_extremes(&items, kind)?;
        let empty = match &extremes {
            NumericExtremes::Integer(found) => found.bounds.is_none(),
            NumericExtremes::Real(found) => found.bounds.is_none(),
        };
        let [minimum_call, maximum_call] = if empty {
            let logical = items
                .iter()
                .all(|item| matches!(item.kind(), SexpType::Logical | SexpType::Nil));
            range_calls(logical)?
        } else {
            [call.call; 2]
        };
        (
            extreme(minimum_call, &extremes, na_rm, false)?,
            extreme(maximum_call, &extremes, na_rm, true)?,
        )
    } else {
        let [minimum_call, maximum_call] = range_calls(true)?;
        (
            summary(
                &Call {
                    call: minimum_call,
                    ..inner
                },
                Summary::Min,
            )?,
            summary(
                &Call {
                    call: maximum_call,
                    ..inner
                },
                Summary::Max,
            )?,
        )
    };
    crate::combine::combine(&[minimum, maximum])
}

/// The calls of `min` and `max` in GNU R's `range.default`, which its warnings and errors name:
/// `min(x)` for numbers and `min(x, na.rm = na.rm)` for anything else.
unsafe fn range_calls(passes_na_rm: bool) -> R<[Sexp; 2]> {
    let mut arguments = nil();
    if passes_na_rm {
        arguments = values::cons(symbols().na_rm, arguments)?;
        crate::heap().set_tag(arguments, symbols().na_rm);
    }
    let arguments = values::cons(values::install("x")?, arguments)?;
    let minimum = values::lcons(values::install("min")?, arguments)?;
    let maximum = values::lcons(values::install("max")?, arguments)?;
    crate::heap().root(minimum);
    crate::heap().root(maximum);
    Ok([minimum, maximum])
}

unsafe fn all_any(call: &Call<'_>, is_all: bool) -> R<Sexp> {
    let items = summary_args(call, SequenceRead::Contents)?;
    // A missing `na.rm` drops missing values, but one of several elements is an error.
    let na_rm = match call.args.iter().rfind(|arg| arg.tag == symbols().na_rm) {
        Some(flag) if flag.value.kind().is_atomic() && length(flag.value) > 1 => {
            values::strict_flag(flag.value, call.call)?
        }
        Some(flag) => values::as_logical_scalar(flag.value) != 0,
        None => false,
    };
    let mut saw_na = false;
    for item in items {
        // GNU R skips every empty argument, so `any(character())` and `all(list())` neither
        // warn nor fail.
        if length(item) == 0 {
            continue;
        }
        // Anything but a logical or an integer is coerced as `as.logical` would, after a
        // warning: a string reads "TRUE" or "T", a raw byte any nonzero value.
        let flags = if matches!(item.kind(), SexpType::Logical | SexpType::Integer) {
            item
        } else {
            conditions::warning_call(
                call.call,
                format!(
                    "coercing argument of type '{}' to logical",
                    crate::coerce::type_name(item)
                ),
            )?;
            if item.kind() == SexpType::Expression {
                return Err(error("'list' object cannot be coerced to type 'logical'"));
            }
            let flags = coerce_vector(item, SexpType::Logical)?;
            crate::heap().root(flags);
            flags
        };
        // One pass over the slice, without converting each element through `logical_at`; any
        // nonzero integer counts as TRUE.
        match kernels::any_all(!is_all, values::ints(flags)) {
            NA_LOGICAL => saw_na = true,
            decided if decided == i32::from(!is_all) => return scalar_bool(!is_all),
            _ => {}
        }
    }
    if saw_na && !na_rm {
        return values::scalar_logical(NA_LOGICAL);
    }
    scalar_bool(is_all)
}

unsafe fn do_mean(call: &Call<'_>) -> R<Sexp> {
    // GNU R's mean reads a compact sequence by region, leaving it compact.
    let operand = values::read_contents(call.arg(0))?;
    let count = length(operand);
    match operand.kind() {
        SexpType::Logical | SexpType::Integer => {
            // GNU R divides the long double total, so the quotient rounds once, to double.
            match kernels::sum_integers(values::ints(operand), false) {
                Some(total) => scalar_real((LongDouble::from_i64(total) / count).to_f64()),
                None => scalar_real(NA_REAL),
            }
        }
        SexpType::Real => {
            let data = values::reals(operand);
            if let Some(total) = long_double::add_all(LongDouble::ZERO, data).finite() {
                return scalar_real(long_double_mean_from_total(data, total).to_f64());
            }
            // GNU R sums in x87 long double, where NA's payload outranks a plain NaN's.
            if data.iter().any(|&value| is_na_real(value)) {
                return scalar_real(NA_REAL);
            }
            scalar_real(long_double_mean(data).to_f64())
        }
        SexpType::Complex => values::scalar_complex(complex_mean(values::complexes(operand))),
        _ => Err(call.error(format!(
            "invalid 'type' ({}) of argument",
            crate::coerce::type_name(operand)
        ))),
    }
}

/// GNU R's `csum`: the real and imaginary parts total separately in long double, skipping an
/// element with a NaN in either part when `na_rm`.
fn complex_total(values: &[Rcomplex], na_rm: bool) -> Rcomplex {
    let (reals, imaginaries) = complex_parts(values, na_rm);
    Rcomplex {
        r: long_double::add_all(LongDouble::ZERO, &reals).to_f64(),
        i: long_double::add_all(LongDouble::ZERO, &imaginaries).to_f64(),
    }
}

/// GNU R's `cprod`: the running product is a pair of long doubles.
fn complex_product_total(values: &[Rcomplex], na_rm: bool) -> Rcomplex {
    let mut real = LongDouble::from(1.0);
    let mut imaginary = LongDouble::ZERO;
    for value in values {
        if na_rm && (value.r.is_nan() || value.i.is_nan()) {
            continue;
        }
        let (re, im) = (LongDouble::from(value.r), LongDouble::from(value.i));
        let next_real = real * re - imaginary * im;
        imaginary = real * im + imaginary * re;
        real = next_real;
    }
    Rcomplex {
        r: real.to_f64(),
        i: imaginary.to_f64(),
    }
}

fn complex_parts(values: &[Rcomplex], na_rm: bool) -> (Vec<f64>, Vec<f64>) {
    values
        .iter()
        .filter(|value| !(na_rm && (value.r.is_nan() || value.i.is_nan())))
        .map(|value| (value.r, value.i))
        .unzip()
}

/// GNU R's complex mean: long double totals divided by the count, refined by the mean of the
/// deviations unless a total is not finite.
fn complex_mean(values: &[Rcomplex]) -> Rcomplex {
    let (reals, imaginaries) = complex_parts(values, false);
    let count = values.len();
    let mut real = long_double::add_all(LongDouble::ZERO, &reals) / count;
    let mut imaginary = long_double::add_all(LongDouble::ZERO, &imaginaries) / count;
    if real.to_f64().is_finite() && imaginary.to_f64().is_finite() {
        real = real + long_double::add_differences(LongDouble::ZERO, &reals, real) / count;
        imaginary = imaginary
            + long_double::add_differences(LongDouble::ZERO, &imaginaries, imaginary) / count;
    }
    Rcomplex {
        r: real.to_f64(),
        i: imaginary.to_f64(),
    }
}

/// The mean of `data` from its long double `total`, which must be finite.
pub fn long_double_mean_from_total(data: &[f64], total: LongDouble) -> LongDouble {
    let mean = total / data.len();
    if !mean.is_finite() {
        return mean;
    }
    mean + long_double::add_differences(LongDouble::ZERO, data, mean) / data.len()
}

/// GNU R's mean of doubles: the `long double` sum divided by the count, refined by the mean of
/// the deviations from it unless it overflowed.
pub fn long_double_mean(data: &[f64]) -> LongDouble {
    long_double_mean_from_total(data, long_double::add_all(LongDouble::ZERO, data))
}

// NA tests.

#[derive(Clone, Copy, PartialEq, Eq)]
enum NaTest {
    Na,
    NaN,
    Finite,
    Infinite,
}

/// Writes `test` of each element of `source` into `target` as a logical, choosing the test once
/// for the whole loop.
fn map_flags<T: Copy>(source: &[T], target: &mut [i32], test: impl Fn(T) -> bool) {
    for (slot, &value) in target.iter_mut().zip(source) {
        *slot = test(value) as i32;
    }
}

unsafe fn na_test(call: &Call<'_>, test: NaTest) -> R<Sexp> {
    let operand = values::materialize(call.arg(0))?;
    // GNU R tests a pairlist's elements like a list's, but drops the tags.
    let operand = if operand.kind() == SexpType::Pairlist && test == NaTest::Na {
        let items: Vec<Sexp> = values::pairlist_items(operand)
            .into_iter()
            .map(|(_, value)| value)
            .collect();
        values::list_vector(&items)?
    } else {
        operand
    };
    let count = length(operand);
    let result = alloc(SexpType::Logical, count)?;
    match operand.kind() {
        SexpType::Logical | SexpType::Integer => {
            let target = values::ints_mut(result);
            let source = values::ints(operand);
            match test {
                NaTest::Na => map_flags(source, target, |value| value == NA_INTEGER),
                NaTest::NaN | NaTest::Infinite => target.fill(0),
                NaTest::Finite => map_flags(source, target, |value| value != NA_INTEGER),
            }
        }
        SexpType::Real => {
            let target = values::ints_mut(result);
            let source = values::reals(operand);
            match test {
                NaTest::Na => map_flags(source, target, f64::is_nan),
                NaTest::NaN => {
                    map_flags(source, target, |value| value.is_nan() && !is_na_real(value))
                }
                NaTest::Finite => map_flags(source, target, f64::is_finite),
                NaTest::Infinite => map_flags(source, target, f64::is_infinite),
            }
        }
        SexpType::Complex => {
            for index in 0..count {
                let z = values::complexes(operand)[index];
                values::ints_mut(result)[index] = match test {
                    NaTest::Na => (z.r.is_nan() || z.i.is_nan()) as i32,
                    NaTest::NaN => {
                        ((z.r.is_nan() && !is_na_real(z.r)) || (z.i.is_nan() && !is_na_real(z.i)))
                            as i32
                    }
                    NaTest::Finite => (z.r.is_finite() && z.i.is_finite()) as i32,
                    NaTest::Infinite => (z.r.is_infinite() || z.i.is_infinite()) as i32,
                };
            }
        }
        SexpType::String => {
            for index in 0..count {
                values::ints_mut(result)[index] = match test {
                    NaTest::Na => (operand.element(index) == values::na_string()) as i32,
                    _ => 0,
                };
            }
        }
        SexpType::List if test != NaTest::Na => {
            return Err(call.error("default method not implemented for type 'list'"));
        }
        SexpType::List => {
            for index in 0..count {
                let element = operand.element(index);
                values::ints_mut(result)[index] = match test {
                    NaTest::Na => {
                        (element.kind().is_atomic()
                            && length(element) == 1
                            && values::as_logical_scalar(is_na_scalar(element)?) == 1)
                            as i32
                    }
                    _ => 0,
                };
            }
        }
        SexpType::Raw | SexpType::Nil => {}
        _ => {
            if test == NaTest::Na {
                conditions::warning_call(
                    call.call,
                    format!(
                        "is.na() applied to non-(list or vector) of type '{}'",
                        crate::coerce::type_name(operand)
                    ),
                )?;
                // GNU R answers FALSE once per element of `length(x)`, so an environment
                // gives one FALSE per binding.
                values::ints_mut(result).fill(0);
                return Ok(result);
            }
            return Err(call.error(format!(
                "default method not implemented for type '{}'",
                crate::coerce::type_name(operand)
            )));
        }
    }
    for symbol in [symbols().names, symbols().dim, symbols().dimnames] {
        let value = get_attr(operand, symbol);
        if value != nil() {
            values::set_attr(result, symbol, value)?;
        }
    }
    Ok(result)
}

unsafe fn is_na_scalar(value: Sexp) -> R<Sexp> {
    let na = match value.kind() {
        SexpType::Logical | SexpType::Integer => values::ints(value)[0] == NA_INTEGER,
        SexpType::Real => values::reals(value)[0].is_nan(),
        SexpType::String => value.element(0) == values::na_string(),
        SexpType::Complex => values::complexes(value)[0].r.is_nan(),
        _ => false,
    };
    scalar_bool(na)
}

unsafe fn do_any_na(call: &Call<'_>) -> R<Sexp> {
    let (x, flag) = match call.args {
        [x] => {
            let name = values::symbol_name(x.tag);
            if x.tag != nil() && !"x".starts_with(name.as_ref()) {
                return Err(call.error(format!(
                    "supplied argument name '{name}' does not match 'x'"
                )));
            }
            (x.value, None)
        }
        [_, _] => {
            let (matched, unused) = call.match_args(&["x", "recursive"])?;
            if let [argument, ..] = &unused[..] {
                let name = values::symbol_name(argument.tag);
                return Err(call.error(format!(
                    "unused argument {}",
                    crate::deparse::unused_arguments(&[(Some(&name), argument.value)])
                )));
            }
            (matched[0].unwrap_or(nil()), matched[1])
        }
        _ => return Err(call.error("anyNA takes 1 or 2 arguments")),
    };
    let operand = values::materialize(x)?;
    // Only a list that is not a data frame has elements to go into, so only it reads the flag.
    let recursive = match flag {
        Some(flag)
            if matches!(operand.kind(), SexpType::List | SexpType::Pairlist)
                && !values::inherits(operand, "data.frame") =>
        {
            values::strict_flag(flag, call.call)?
        }
        _ => false,
    };
    scalar_bool(any_na(operand, recursive)?)
}

unsafe fn any_na(operand: Sexp, recursive: bool) -> R<bool> {
    Ok(match operand.kind() {
        SexpType::Logical | SexpType::Integer => values::ints(operand).contains(&NA_INTEGER),
        SexpType::Real => values::reals(operand).iter().any(|value| value.is_nan()),
        SexpType::Complex => values::complexes(operand)
            .iter()
            .any(|value| value.r.is_nan() || value.i.is_nan()),
        SexpType::String => {
            (0..length(operand)).any(|index| operand.element(index) == values::na_string())
        }
        SexpType::List | SexpType::Pairlist => {
            let elements = if operand.kind() == SexpType::List {
                values::list_items(operand)
            } else {
                values::pairlist_items(operand)
                    .into_iter()
                    .map(|(_, value)| value)
                    .collect()
            };
            for element in elements {
                let na = if recursive || (element.kind().is_atomic() && length(element) == 1) {
                    any_na(element, recursive)?
                } else {
                    false
                };
                if na {
                    return Ok(true);
                }
            }
            false
        }
        SexpType::Raw | SexpType::Nil => false,
        kind => {
            return Err(error(format!(
                "anyNA() applied to non-(list or vector) of type '{}'",
                kind.name()
            )));
        }
    })
}

// Sequences.

unsafe fn do_colon(call: &Call<'_>) -> R<Sexp> {
    let from = call.arg(0);
    let to = call.arg(1);
    if values::inherits(from, "factor") && values::inherits(to, "factor") {
        return factor_interaction(call, from, to);
    }
    if length(from) == 0 || length(to) == 0 {
        return Err(call.error("argument of length 0"));
    }
    // GNU R warns about the first operand with several elements only.
    if let Some(operand) = [from, to].into_iter().find(|operand| length(*operand) > 1) {
        // GNU R reads the variable on every such call, so a script can switch the check on
        // and off; reading it only here keeps the common scalar call free of the lookup.
        let strict = std::env::var("_R_CHECK_LENGTH_COLON_")
            .is_ok_and(|value| matches!(value.as_str(), "TRUE" | "true" | "True" | "T"));
        if strict {
            return Err(call.error("numerical expression has length > 1"));
        }
        conditions::warning_call(
            call.call,
            format!(
                "numerical expression has {} elements: only the first used",
                length(operand)
            ),
        )?;
    }
    let mut ends = [0.0; 2];
    for (end, operand) in ends.iter_mut().zip([from, to]) {
        *end = values::as_real_scalar_warning(operand)?;
    }
    let [start, end] = ends;
    if start.is_nan() || end.is_nan() {
        return Err(call.error("NA/NaN argument"));
    }
    if (end - start).abs() >= heap::MAX_VECTOR_LENGTH as f64 {
        return Err(call.error("result would be too long a vector"));
    }
    colon(start, end)
}

/// `f:g` for two factors: the factor of their level pairs, levels ordered by `f` first.
unsafe fn factor_interaction(call: &Call<'_>, left: Sexp, right: Sexp) -> R<Sexp> {
    let count = length(left);
    if length(right) != count {
        return Err(call.error("unequal factor lengths"));
    }
    let left_levels = get_attr(left, symbols().levels);
    let right_levels = get_attr(right, symbols().levels);
    let right_count = length(right_levels);
    let left_codes = coerce_vector(left, SexpType::Integer)?;
    let right_codes = coerce_vector(right, SexpType::Integer)?;
    let result = alloc(SexpType::Integer, count)?;
    for index in 0..count {
        let (a, b) = (
            values::ints(left_codes)[index],
            values::ints(right_codes)[index],
        );
        values::ints_mut(result)[index] = if a == NA_INTEGER || b == NA_INTEGER {
            NA_INTEGER
        } else {
            (a - 1) * right_count as i32 + b
        };
    }
    let mut labels = Vec::with_capacity(length(left_levels) * right_count);
    for a in 0..length(left_levels) {
        for b in 0..right_count {
            labels.push(format!(
                "{}:{}",
                values::char_str(left_levels.element(a)),
                values::char_str(right_levels.element(b))
            ));
        }
    }
    let levels = values::string_vector(&labels)?;
    values::set_attr(result, symbols().levels, levels)?;
    values::set_attr(result, symbols().class, values::scalar_string("factor")?)?;
    Ok(result)
}

/// `from:to`: integers when `from` is a whole number and the sequence fits, doubles otherwise.
pub unsafe fn colon(start: f64, end: f64) -> R<Sexp> {
    let count = ((end - start).abs() + 1e-10).floor() as usize + 1;
    let use_integer = start == start.floor()
        && start.abs() <= i32::MAX as f64
        && (start + (count as f64 - 1.0) * if start <= end { 1.0 } else { -1.0 }).abs()
            <= i32::MAX as f64;
    if use_integer {
        let increment = if end >= start { 1.0 } else { -1.0 };
        return sequence(SexpType::Integer, count, start, increment);
    }
    let result = alloc(SexpType::Real, count)?;
    let step = if start <= end { 1.0 } else { -1.0 };
    for (index, slot) in values::reals_mut(result).iter_mut().enumerate() {
        *slot = start + index as f64 * step;
    }
    Ok(result)
}

unsafe fn do_seq_len(call: &Call<'_>) -> R<Sexp> {
    let value = call.arg(0);
    if length(value) != 1 {
        conditions::warning_call(call.call, "first element used of 'length.out' argument")?;
    }
    let count = values::as_real_scalar_warning(value)?;
    if !count.is_finite() || count < 0.0 {
        return Err(call.error("argument must be coercible to non-negative integer"));
    }
    if count >= heap::MAX_VECTOR_LENGTH as f64 {
        return Err(call.error("result would be too long a vector"));
    }
    // Past the integer range the sequence is doubles, as GNU R's is.
    let kind = if count > i32::MAX as f64 {
        SexpType::Real
    } else {
        SexpType::Integer
    };
    sequence(kind, count as usize, 1.0, 1.0)
}

/// `seq_len(n)` for one plain integer or double count in the integer range. `None` for any
/// other value, which the full call coerces, warns about or refuses.
fn unary_seq_len<'a, 's>(context: &'a mut Cx<'s>, value: Local<'s>) -> R<Option<Gc<'a>>> {
    if handles::is_array(value) || value.attributes(context).r_type() != SexpType::Nil {
        return Ok(None);
    }
    let count = if let Some(integer) = value.standard::<Integer>() {
        match integer.as_slice(context) {
            &[count] if count >= 0 => count as usize,
            _ => return Ok(None),
        }
    } else if let Some(real) = value.standard::<Real>() {
        match real.as_slice(context) {
            &[count] if (0.0..=f64::from(i32::MAX)).contains(&count) => count as usize,
            _ => return Ok(None),
        }
    } else {
        return Ok(None);
    };
    let sequence = match count {
        0 => context
            .alloc_unfilled::<Integer>(0)?
            .fill(std::iter::empty())
            .finish()
            .value(),
        1 => context.scalar::<Integer>(1)?.finish().value(),
        _ => match handles::integer_sequence(context, count)? {
            Some(sequence) => sequence,
            None => return Ok(None),
        },
    };
    Ok(Some(sequence.read(context)))
}

/// The integers or doubles `first`, `first + increment`, ... of length `count`, for an
/// increment of 1 or -1, which the caller keeps in the kind's range. From two elements the
/// sequence is a compact ALTREP object when the host provides the class, as GNU R makes every
/// `1:n`, so `seq_len(2^31 - 1)` costs nothing until its elements are read and
/// `.Internal(inspect())` reports what GNU R reports.
unsafe fn sequence(kind: SexpType, count: usize, first: f64, increment: f64) -> R<Sexp> {
    if count >= 2
        && let Some(sequence) = values::compact_sequence_of(kind, count, first, increment)?
    {
        return Ok(sequence);
    }
    let result = alloc(kind, count)?;
    if kind == SexpType::Integer {
        for (index, slot) in values::ints_mut(result).iter_mut().enumerate() {
            *slot = (first + increment * index as f64) as i32;
        }
    } else {
        for (index, slot) in values::reals_mut(result).iter_mut().enumerate() {
            *slot = first + increment * index as f64;
        }
    }
    Ok(result)
}

unsafe fn do_seq_along(call: &Call<'_>) -> R<Sexp> {
    let object = call.arg(0);
    let count = if object.is_object() {
        crate::subset::dispatch_length(object, call.env()?)?
    } else {
        length(object)
    };
    sequence(SexpType::Integer, count, 1.0, 1.0)
}

/// `seq.int(from, to, by, length.out, along.with, ...)`.
unsafe fn do_seq_int(call: &Call<'_>) -> R<Sexp> {
    let (matched, _) = call.match_args(&["from", "to", "by", "length.out", "along.with", "..."])?;
    let from = present(matched[0]);
    let to = present(matched[1]);
    let by = present(matched[2]);
    let along = present(matched[4]);
    let length_out = present(matched[3]);
    let has_length = along.is_some() || length_out.is_some();
    let length_out = length_out.filter(|value| *value != nil());
    if let (Some(value), None, None, false) = (from, to, by, has_length) {
        let numeric = matches!(value.kind(), SexpType::Integer | SexpType::Real);
        if numeric && length(value) == 1 {
            return colon(1.0, finite_endpoint(call, value, "from")?);
        }
        return sequence(SexpType::Integer, length(value), 1.0, 1.0);
    }
    let count = match (along, length_out) {
        (Some(along), _) => length(along),
        (None, Some(value)) => {
            let number = finite_endpoint(call, value, "length.out")?.ceil();
            if number < 0.0 {
                return Err(call.error("'length.out' must be a non-negative number"));
            }
            if length(value) != 1 {
                crate::conditions::warning_call(
                    call.call,
                    "first element used of 'length.out' argument",
                )?;
            }
            number as usize
        }
        (None, None) => return sequence_by(call, from, to, by),
    };
    if count == 0 {
        return sequence(SexpType::Integer, 0, 1.0, 1.0);
    }
    if from.is_some() && to.is_some() && by.is_some() {
        return Err(call.error("too many arguments"));
    }
    // GNU R computes a missing `from` out of the others before it checks either end, so a bad
    // `to` is blamed on `from`.
    let end_name = if from.is_none() && by.is_none() {
        "from"
    } else {
        "to"
    };
    if from.is_none() && to.is_none() && by.is_none() && along.is_some() && length_out.is_some() {
        return Err(call.error("'from' must be a finite number"));
    }
    let intervals = count as f64 - 1.0;
    let from = from
        .map(|value| finite_endpoint(call, value, "from"))
        .transpose()?;
    let to = to
        .map(|value| finite_endpoint(call, value, end_name))
        .transpose()?;
    let by = by
        .map(|value| finite_endpoint(call, value, "by"))
        .transpose()?;
    match (from, to, by) {
        (Some(_), Some(_), Some(_)) => Err(call.error("too many arguments")),
        (Some(from), Some(to), None) => {
            if count == 1 {
                return whole_sequence(1, |_| from);
            }
            let by = (to - from) / intervals;
            // When `to - from` overflows, the half-size step still exists.
            let half_by = to / (2.0 * intervals) - from / (2.0 * intervals);
            whole_sequence(count, |index| {
                if index == count - 1 {
                    to
                } else if by.is_finite() {
                    from + index as f64 * by
                } else {
                    2.0 * (from / 2.0 + index as f64 * half_by)
                }
            })
        }
        (None, Some(to), by) => {
            let by = by.unwrap_or(1.0);
            let from = to - intervals * by;
            whole_sequence(count, |index| from + index as f64 * by)
        }
        (from, None, by) => {
            let from = from.unwrap_or(1.0);
            let by = by.unwrap_or(1.0);
            whole_sequence(count, |index| from + index as f64 * by)
        }
    }
}

/// The number an argument of `seq.int` holds, which is the first element of a longer one.
unsafe fn finite_endpoint(call: &Call<'_>, value: Sexp, name: &str) -> R<f64> {
    let number = values::as_real_scalar_warning(value)?;
    if !number.is_finite() {
        return Err(call.error(format!("'{name}' must be a finite number")));
    }
    Ok(number)
}

/// `seq.int(from, to, by)` without a length.
unsafe fn sequence_by(
    call: &Call<'_>,
    from: Option<Sexp>,
    to: Option<Sexp>,
    by: Option<Sexp>,
) -> R<Sexp> {
    let single = |value: Sexp, name: &str| -> R<Sexp> {
        if length(value) != 1 {
            return Err(call.error(format!("'{name}' must be of length 1")));
        }
        Ok(value)
    };
    let start = match from {
        Some(value) => finite_endpoint(call, single(value, "from")?, "from")?,
        None => 1.0,
    };
    let end = match to {
        Some(value) => finite_endpoint(call, single(value, "to")?, "to")?,
        None => 1.0,
    };
    let Some(by) = by else {
        return colon(start, end);
    };
    let step = values::as_real_scalar_warning(single(by, "by")?)?;
    let span = end - start;
    if span == 0.0
        && end == 0.0
        && let Some(to) = to
    {
        return Ok(to);
    }
    // `to - from` overflows for endpoints near the double range, while the quotient taken term
    // by term stays finite.
    let quotient = if span.is_finite() {
        span / step
    } else {
        end / step - start / step
    };
    // Endpoints that agree to within rounding are one element: `from` itself, with its type,
    // names and class.
    let only_from = || match from {
        Some(from) => Ok(from),
        None => values::real_vector(&[start]),
    };
    if !quotient.is_finite() {
        if span == 0.0 && step == 0.0 {
            return only_from();
        }
        return Err(call.error("invalid '(to - from)/by'"));
    }
    if span.abs() / start.abs().max(end.abs()) < 100.0 * f64::EPSILON {
        return only_from();
    }
    if quotient > 4_503_599_627_370_496.0 {
        return Err(call.error("'by' argument is much too small"));
    }
    if quotient < 0.0 {
        return Err(call.error("wrong sign in 'by' argument"));
    }
    // A unit step is `from:to`, so whole endpoints in integer range give an integer vector
    // whatever the types of the arguments.
    if step.abs() == 1.0 {
        return colon(start, end);
    }
    let steps = (quotient + 1e-10).floor() as usize;
    let integer = |value: Option<Sexp>| value.is_none_or(|value| value.kind() == SexpType::Integer);
    if integer(from) && integer(to) && integer(Some(by)) {
        let result = values::alloc_uninit(SexpType::Integer, steps + 1)?;
        for (index, slot) in values::ints_mut(result).iter_mut().enumerate() {
            *slot = (start + index as f64 * step) as i32;
        }
        return Ok(result);
    }
    let result = values::alloc_uninit(SexpType::Real, steps + 1)?;
    for (index, slot) in values::reals_mut(result).iter_mut().enumerate() {
        *slot = finite_term(start, index as f64, step);
    }
    Ok(result)
}

/// The `length.out` sequence of `count` terms `term(index)`, which is integer whenever every
/// term is a whole number in integer range, whatever the types of `from`, `to` and `by`, as in
/// GNU R. The terms are computed twice, which is cheaper than holding them while deciding.
unsafe fn whole_sequence(count: usize, term: impl Fn(usize) -> f64) -> R<Sexp> {
    if (0..count).all(|index| {
        let value = term(index);
        value.fract() == 0.0 && value.abs() <= i32::MAX as f64
    }) {
        let result = values::alloc_uninit(SexpType::Integer, count)?;
        for (index, slot) in values::ints_mut(result).iter_mut().enumerate() {
            *slot = term(index) as i32;
        }
        return Ok(result);
    }
    let result = values::alloc_uninit(SexpType::Real, count)?;
    for (index, slot) in values::reals_mut(result).iter_mut().enumerate() {
        *slot = term(index);
    }
    Ok(result)
}

/// A classed `x` that has no `rep.int` or `rep_len` method of its own repeats through its
/// class's `rep` method when there is one, as in GNU R: that is how a `Date` or a `difftime`
/// keeps its class. A factor repeats in the internal code, whatever its `rep` method does.
unsafe fn rep_classed(call: &Call<'_>, count: &str, tagged: bool) -> R<Option<Sexp>> {
    if values::inherits(call.arg(0), "factor") {
        return Ok(None);
    }
    let classes = values::class_attr(call.arg(0));
    let mut has_method = false;
    for index in 0..length(classes) {
        let class = values::string_at(classes, index).unwrap_or_default();
        let name = values::install(&format!("rep.{class}"))?;
        if crate::dispatch::lookup_method(name, call.env()?, values::base_namespace())?.is_some() {
            has_method = true;
            break;
        }
    }
    if !has_method {
        return Ok(None);
    }
    // The call carries the argument values rather than the internal's parameter names,
    // because the caller's environment need not bind `x` or `times`.
    let object = crate::eval::quote_value(call.arg(0))?;
    let times = crate::eval::quote_value(call.arg(1))?;
    let expression = values::call(values::install("rep")?, &[object, times])?;
    if tagged {
        crate::heap().set_tag(expression.cdr().cdr(), values::install(count)?);
    }
    crate::eval::eval(expression, call.env()?).map(Some)
}

/// The internal code keeps a factor a factor, and drops every other attribute.
unsafe fn keep_factor(object: Sexp, result: Sexp) -> R<Sexp> {
    if values::inherits(object, "factor") {
        values::set_attr(result, symbols().class, values::class_attr(object))?;
        values::set_attr(result, symbols().levels, get_attr(object, symbols().levels))?;
    }
    Ok(result)
}

/// `from + index * by`, which can overflow midway even when the term itself is finite, as for
/// a sequence from `-1.5e308` to `1e308`. Halving every part keeps the arithmetic in range.
fn finite_term(from: f64, index: f64, by: f64) -> f64 {
    let term = from + index * by;
    if term.is_finite() {
        term
    } else {
        2.0 * (from / 2.0 + index * (by / 2.0))
    }
}

/// `rep(x, times, each, length.out)`.
unsafe fn do_rep(call: &Call<'_>) -> R<Sexp> {
    let (matched, _) = call.match_args(&["x", "times", "length.out", "each", "..."])?;
    // GNU R evaluates the call's first argument before it matches any, so a name there that is
    // bound to no argument is the caller's error. Any other missing `x` (one matched from a
    // later position, or the empty symbol as a call's value) reaches the type check.
    let arguments = call.call.cdr();
    if arguments.kind() == SexpType::Pairlist
        && arguments.car().kind() == SexpType::Symbol
        && call
            .args
            .first()
            .is_some_and(|first| first.value == values::missing_arg())
    {
        let first = arguments.car();
        let name = if first == symbols().dots {
            "".into()
        } else {
            values::symbol_name(first)
        };
        return Err(missing_argument(
            lexical_call(call.env()?),
            &name,
            ArgumentReader::Eval,
        ));
    }
    let object = match present(matched[0]) {
        Some(object) => object,
        None if call.args.is_empty() => nil(),
        None => return Err(call.error("attempt to replicate an object of type 'symbol'")),
    };
    let times = match present(matched[1]) {
        // A list of counts works like the vector of them, as in GNU R.
        Some(times) if times.kind() == SexpType::List => {
            Some(coerce_vector(times, SexpType::Real)?)
        }
        other => other,
    };
    if object.kind() == SexpType::Pairlist {
        return Err(call.error("replication of pairlists is defunct"));
    }
    let length_out = match present(matched[2]) {
        Some(value) => {
            let length_out = values::as_real_scalar_warning(value)?;
            if length_out <= -1.0 {
                return Err(call.error("invalid 'length.out' argument"));
            }
            if length(value) != 1 {
                let message = "first element used of 'length.out' argument";
                crate::conditions::warning_call(call.call, message)?;
            }
            Some(length_out).filter(|out| out.is_finite())
        }
        None => None,
    };
    let each = match present(matched[3]) {
        Some(value) => {
            if length(value) != 1 {
                let message = "first element used of 'each' argument";
                crate::conditions::warning_call(call.call, message)?;
            }
            // `each` is a double truncated toward zero: a non-finite count is 1, and one
            // below -1 or above the longest vector is an error.
            let each = values::as_real_scalar_warning(value)?;
            if !each.is_finite() {
                1
            } else if each <= -1.0 || each > LONGEST_REPETITION as f64 {
                return Err(call.error("invalid 'each' argument"));
            } else {
                each as usize
            }
        }
        None => 1,
    };
    // GNU R returns an empty `x` before it checks the type, so `rep(new.env(), 2)` is the
    // environment itself.
    if !is_replicable(object) && object != nil() && length(object) == 0 {
        if length_out.is_some_and(|out| out > 0.0) {
            return Err(call.error("cannot set length of non-(vector or list)"));
        }
        return Ok(object);
    }
    if !is_replicable(object) && object != nil() {
        return Err(call.error(format!(
            "attempt to replicate an object of type '{}'",
            crate::coerce::type_name(object)
        )));
    }
    let object = values::materialize(object)?;
    if !replicable(object) && object.kind() != SexpType::Pairlist {
        return Err(call.error(format!(
            "attempt to replicate an object of type '{}'",
            crate::coerce::type_name(object)
        )));
    }
    let count = length(object);
    // An empty `x` returns before `times` is checked, as in GNU R, so `rep(NULL, c(1, 1))` is
    // NULL; only `length.out` can lengthen a non-NULL empty vector, with NAs.
    if object == nil() {
        if length_out.is_some_and(|out| out > 0.0) {
            crate::conditions::warning_call(call.call, "'x' is NULL so the result will be NULL")?;
        }
        return Ok(nil());
    }
    if !object.kind().is_vector() && object.kind() != SexpType::Pairlist {
        return Err(call.error(format!(
            "attempt to replicate an object of type '{}'",
            crate::coerce::type_name(object)
        )));
    }
    if count == 0 && length_out.is_none() {
        return values::duplicate(object);
    }
    let too_long = || call.error("invalid 'times' argument");
    let base_count = count.checked_mul(each).ok_or_else(too_long)?;
    let plan = match (length_out, times) {
        (Some(out), _) => RepPlan::Cycle {
            total: out as usize,
        },
        (None, Some(times)) => {
            // A count is a double truncated toward zero; anything else is read as integers,
            // with the warnings of that coercion.
            let times = if times.kind() == SexpType::Real {
                times
            } else {
                let integers = coerce_vector(times, SexpType::Integer)?;
                crate::heap().root(integers);
                integers
            };
            let invalid = |repeat: f64| repeat.is_nan() || repeat <= -1.0;
            let times_count = length(times);
            if times_count == 1 {
                let repeat = values::as_real_scalar(times);
                if invalid(repeat) {
                    return Err(call.error("invalid 'times' argument"));
                }
                RepPlan::Cycle {
                    total: base_count
                        .checked_mul(repeat as usize)
                        .filter(|&total| total <= LONGEST_REPETITION)
                        .ok_or_else(too_long)?,
                }
            } else if times_count == base_count {
                let mut counts = Vec::with_capacity(base_count);
                let mut total = 0usize;
                for position in 0..base_count {
                    let repeat = crate::arith::real_at(times, position);
                    if invalid(repeat) {
                        return Err(call.error("invalid 'times' argument"));
                    }
                    total = total
                        .checked_add(repeat as usize)
                        .filter(|&total| total <= LONGEST_REPETITION)
                        .ok_or_else(too_long)?;
                    counts.push(repeat as usize);
                }
                RepPlan::Counts { counts, total }
            } else {
                return Err(call.error("invalid 'times' argument"));
            }
        }
        (None, None) => RepPlan::Cycle { total: base_count },
    };
    let result = match plan {
        RepPlan::Cycle { total } if each == 1 => match repeat_plain(object, total)? {
            Some(result) => result,
            None => select_repeated(object, &plan, base_count, each)?,
        },
        _ => select_repeated(object, &plan, base_count, each)?,
    };
    let names = values::names(object);
    if names != nil() {
        crate::heap().root(result);
        let new_names = select_repeated(names, &plan, base_count, each)?;
        values::set_attr(result, symbols().names, new_names)?;
    }
    // GNU R keeps the class of an S4 object that extends a basic type, such as
    // `setClass("SQL", contains = "character")`, so the repeated value is still that class.
    if object.has_gp(gp::S4_OBJECT) {
        values::set_attr(
            result,
            symbols().class,
            values::get_attr(object, symbols().class),
        )?;
        result.set_gp_bits(gp::S4_OBJECT, true);
    }
    Ok(result)
}

/// Which element of `x` each element of `rep`'s result repeats, before `each` is applied:
/// `Cycle` recycles the `each`-expanded elements to `total`, and `Counts` repeats each of them
/// its own number of times.
enum RepPlan {
    Cycle { total: usize },
    Counts { counts: Vec<usize>, total: usize },
}

/// GNU R's `R_XLEN_T_MAX`: `rep` reports a longer result as an invalid `times`, before any
/// allocation is attempted.
const LONGEST_REPETITION: usize = 1 << 52;

/// `object` repeated by `plan`, where `base_count` is its length times `each`. The positions are
/// generated as they are gathered, because a position list costs eight bytes per result element,
/// twice an integer result's own size.
unsafe fn select_repeated(object: Sexp, plan: &RepPlan, base_count: usize, each: usize) -> R<Sexp> {
    match plan {
        RepPlan::Cycle { total } => {
            let positions = (0..*total).map(|position| {
                if base_count == 0 {
                    usize::MAX
                } else {
                    position % base_count / each
                }
            });
            crate::subset::select_positions(object, positions, *total)
        }
        RepPlan::Counts { counts, total } => {
            let positions = counts
                .iter()
                .enumerate()
                .flat_map(|(position, &repeat)| std::iter::repeat_n(position / each, repeat));
            crate::subset::select_positions(object, positions, *total)
        }
    }
}

unsafe fn do_rep_int(call: &Call<'_>) -> R<Sexp> {
    if let Some(value) = rep_classed(call, "times", false)? {
        return Ok(value);
    }
    let object = values::materialize(call.arg(0))?;
    if !replicable(object) {
        return Err(call.error(format!(
            "attempt to replicate an object of type '{}'",
            crate::coerce::type_name(object)
        )));
    }
    if !is_replicable(call.arg(1)) {
        return Err(error(format!(
            "invalid type ({}) for 'times' (must be a vector)",
            crate::coerce::type_name(call.arg(1))
        )));
    }
    let count = length(object);
    if length(call.arg(1)) != 1 && length(call.arg(1)) != count {
        return Err(error("invalid 'times' value"));
    }
    let plan = if length(call.arg(1)) == 1 {
        // One count per element is read as a vector even when there is one element, which
        // accepts a list and a raw vector where a single count for them all does not.
        let repeat = if count == 1 {
            real_at(coerce_vector(call.arg(1), SexpType::Real)?, 0)
        } else {
            values::as_real_scalar_warning(call.arg(1))?
        };
        if repeat.is_nan() || repeat < 0.0 {
            return Err(error("invalid 'times' value"));
        }
        let total = count
            .checked_mul(repeat as usize)
            .filter(|&total| total <= LONGEST_REPETITION)
            .ok_or_else(|| error("invalid 'times' value"))?;
        if let Some(result) = repeat_plain(object, total)? {
            return keep_factor(object, result);
        }
        RepPlan::Cycle { total }
    } else {
        let times = coerce_vector(call.arg(1), SexpType::Real)?;
        let mut counts = Vec::with_capacity(count);
        let mut total = 0usize;
        for index in 0..count {
            let repeat = real_at(times, index);
            if repeat.is_nan() || repeat < 0.0 {
                return Err(error("invalid 'times' value"));
            }
            total = total
                .checked_add(repeat as usize)
                .filter(|&total| total <= LONGEST_REPETITION)
                .ok_or_else(|| error("invalid 'times' value"))?;
            counts.push(repeat as usize);
        }
        RepPlan::Counts { counts, total }
    };
    keep_factor(object, select_repeated(object, &plan, count, 1)?)
}

/// GNU R's `isVector`, the objects `rep` and `rep_len` replicate.
unsafe fn is_replicable(object: Sexp) -> bool {
    let kind = object.kind();
    kind.is_atomic() || matches!(kind, SexpType::List | SexpType::Expression)
}

/// The elements of `object` recycled to `total`, copied a whole run at a time; `None` for an
/// empty object, an ALTREP vector of strings or values, and anything that is not a vector.
unsafe fn repeat_plain(object: Sexp, total: usize) -> R<Option<Sexp>> {
    // A short source repeated by doubling the filled prefix takes a few large copies instead of
    // one `memcpy` call per repetition.
    fn fill<T: Copy>(target: &mut [T], source: &[T]) {
        if let [single] = source {
            target.fill(*single);
            return;
        }
        let mut filled = source.len().min(target.len());
        target[..filled].copy_from_slice(&source[..filled]);
        while filled < target.len() {
            let step = filled.min(target.len() - filled);
            target.copy_within(..step, filled);
            filled += step;
        }
    }
    let kind = object.kind();
    if length(object) == 0 {
        return Ok(None);
    }
    let result = match kind {
        SexpType::Logical | SexpType::Integer => {
            let result = values::alloc_uninit(kind, total)?;
            fill(values::ints_mut(result), values::ints(object));
            result
        }
        SexpType::Real => {
            let result = values::alloc_uninit(kind, total)?;
            fill(values::reals_mut(result), values::reals(object));
            result
        }
        SexpType::Complex => {
            let result = values::alloc_uninit(kind, total)?;
            fill(values::complexes_mut(result), values::complexes(object));
            result
        }
        SexpType::Raw => {
            let result = values::alloc_uninit(kind, total)?;
            fill(values::raws_mut(result), values::raws(object));
            result
        }
        SexpType::String | SexpType::List | SexpType::Expression if !object.is_altrep() => {
            let result = alloc(kind, total)?;
            fill(result.slice_mut::<Sexp>(), object.slice::<Sexp>());
            crate::heap().count_written_elements(result);
            result
        }
        _ => return Ok(None),
    };
    Ok(Some(result))
}

unsafe fn do_rep_len(call: &Call<'_>) -> R<Sexp> {
    if let Some(value) = rep_classed(call, "length.out", true)? {
        return Ok(value);
    }
    if !is_replicable(call.arg(0)) && call.arg(0) != nil() {
        return Err(error("attempt to replicate non-vector"));
    }
    let object = values::materialize(call.arg(0))?;
    if !replicable(object) {
        return Err(call.error("attempt to replicate non-vector"));
    }
    let out = if length(call.arg(1)) == 1 {
        if call.arg(1).kind() == SexpType::Raw {
            return Err(error("unimplemented type 'raw' in 'asReal'\n"));
        }
        values::as_integer_scalar_warning(call.arg(1))?
    } else {
        NA_INTEGER
    };
    if out == NA_INTEGER || out < 0 {
        return Err(error("invalid 'length.out' value"));
    }
    if object == nil() && out > 0 {
        return Err(error("cannot replicate NULL to a non-zero length"));
    }
    let count = length(object);
    if count > 0
        && let Some(result) = repeat_plain(object, out as usize)?
    {
        return keep_factor(object, result);
    }
    let plan = RepPlan::Cycle {
        total: out as usize,
    };
    let result = select_repeated(object, &plan, count, 1)?;
    // GNU R fills from an empty vector before it copies the factor attributes.
    if count == 0 {
        return Ok(result);
    }
    keep_factor(object, result)
}

/// Whether `rep` can repeat `object`: GNU R's vectors and `NULL`, so a function or an S4
/// object is refused rather than given a vector allocation of its type.
unsafe fn replicable(object: Sexp) -> bool {
    object == nil()
        || object.kind().is_atomic()
        || matches!(object.kind(), SexpType::List | SexpType::Expression)
}

// Two-argument math.

unsafe fn do_atan2(call: &Call<'_>) -> R<Sexp> {
    let left = values::materialize(call.arg(0))?;
    let right = values::materialize(call.arg(1))?;
    if left.kind() != SexpType::Complex && right.kind() != SexpType::Complex {
        return math2(call, f64::atan2);
    }
    // GNU R's `complex_math2` coerces both operands, so text parses with a warning.
    let left = coerce_vector(left, SexpType::Complex)?;
    crate::heap().root(left);
    let right = coerce_vector(right, SexpType::Complex)?;
    crate::heap().root(right);
    if length(left) == 0 || length(right) == 0 {
        return alloc(SexpType::Complex, 0);
    }
    let left_length = length(left);
    let right_length = length(right);
    let count = left_length.max(right_length);
    let result = alloc(SexpType::Complex, count)?;
    let mut undefined = false;
    for index in 0..count {
        let y = complex_at(left, index % left_length);
        let x = complex_at(right, index % right_length);
        values::complexes_mut(result)[index] = if x.r == 0.0 && x.i == 0.0 {
            // On the imaginary axis of `x` only the sign of the real part of `y` picks the
            // half-plane, and `atan2(0, 0)` has no value.
            if y.r == 0.0 && y.i == 0.0 {
                undefined = true;
                Rcomplex {
                    r: NA_REAL,
                    i: NA_REAL,
                }
            } else {
                let half = std::f64::consts::FRAC_PI_2;
                Rcomplex {
                    r: if y.r < 0.0 { -half } else { half },
                    i: 0.0,
                }
            }
        } else {
            let mut angle = complex_atan(complex_divide(y, x));
            if x.r < 0.0 {
                angle.r += std::f64::consts::PI;
            }
            if angle.r > std::f64::consts::PI {
                angle.r -= 2.0 * std::f64::consts::PI;
            }
            angle
        };
    }
    let longer = if count == left_length { left } else { right };
    values::copy_most_attributes(longer, result, true)?;
    if undefined {
        conditions::warning_call(call.call, "NaNs produced in function \"atan2\"")?;
    }
    Ok(result)
}

unsafe fn math2(call: &Call<'_>, function: fn(f64, f64) -> f64) -> R<Sexp> {
    math2_values(call.arg(0), call.arg(1), None, function)
}

/// GNU R's `math2`: both operands numeric (a factor is not), recycled to the longer without
/// the length warning of arithmetic, `NA` before `NaN` in either operand, a warning when the
/// function makes a `NaN`, and the attributes of the operand as long as the result. A type
/// error names `call`, or the closure that calls the `.Internal` when there is none.
unsafe fn math2_values(
    left: Sexp,
    right: Sexp,
    call: Option<Sexp>,
    function: impl Fn(f64, f64) -> f64,
) -> R<Sexp> {
    let numeric = |value: Sexp| {
        matches!(
            value.kind(),
            SexpType::Integer | SexpType::Real | SexpType::Logical
        ) && !values::inherits(value, "factor")
    };
    if !numeric(left) || !numeric(right) {
        let message = if left.kind() == SexpType::Complex {
            "unimplemented complex function"
        } else {
            "non-numeric argument to mathematical function"
        };
        return Err(match call {
            Some(call) => crate::unwind::error_in(call, message),
            None => error(message),
        });
    }
    let left = values::materialize(left)?;
    let right = values::materialize(right)?;
    let (left_length, right_length) = (length(left), length(right));
    if left_length == 0 || right_length == 0 {
        let result = alloc(SexpType::Real, 0)?;
        if left_length == 0 {
            values::copy_most_attributes(left, result, true)?;
        }
        return Ok(result);
    }
    let count = left_length.max(right_length);
    let result = alloc(SexpType::Real, count)?;
    let mut produced_nan = false;
    for (index, slot) in values::reals_mut(result).iter_mut().enumerate() {
        let a = real_at(left, index % left_length);
        let b = real_at(right, index % right_length);
        *slot = if is_na_real(a) || is_na_real(b) {
            NA_REAL
        } else if a.is_nan() || b.is_nan() {
            f64::NAN
        } else {
            let value = function(a, b);
            produced_nan |= value.is_nan();
            value
        };
    }
    crate::distributions::signal_raised()?;
    if produced_nan {
        conditions::warning("NaNs produced")?;
    }
    if count == left_length {
        values::copy_most_attributes(left, result, true)?;
    } else {
        values::copy_most_attributes(right, result, true)?;
    }
    Ok(result)
}

/// A bitwise function of two operands. `name` is the R function an operand of an unsupported
/// type is reported against; a shift has none, because GNU R coerces a shift count of any type
/// to integer and then finds every unsupported first operand to differ from it in type.
unsafe fn bitwise(
    call: &Call<'_>,
    name: Option<&str>,
    function: impl Fn(i32, i32) -> i32,
) -> R<Sexp> {
    let left = bitwise_operand(call.arg(0))?;
    let right = match name {
        Some(_) => bitwise_operand(call.arg(1))?,
        None => values::materialize(coerce_vector(call.arg(1), SexpType::Integer)?)?,
    };
    if left.kind() != right.kind() {
        return Err(error("'a' and 'b' must have the same type"));
    }
    if left.kind() != SexpType::Integer {
        return Err(unimplemented_bitwise_type(left, name.unwrap_or("bitwAnd")));
    }
    let left_length = length(left);
    let right_length = length(right);
    let count = if left_length == 0 || right_length == 0 {
        0
    } else {
        left_length.max(right_length)
    };
    let result = values::alloc_uninit(SexpType::Integer, count)?;
    let out = values::ints_mut(result);
    if count > 0 {
        fold_items(out, values::ints(left), true, |_, value| value);
        fold_items(out, values::ints(right), false, |a, b| {
            if a == NA_INTEGER || b == NA_INTEGER {
                NA_INTEGER
            } else {
                function(a, b)
            }
        });
    }
    Ok(result)
}

unsafe fn do_bitw_not(call: &Call<'_>) -> R<Sexp> {
    let operand = bitwise_operand(call.arg(0))?;
    if operand.kind() != SexpType::Integer {
        return Err(unimplemented_bitwise_type(operand, "bitwNot"));
    }
    let count = length(operand);
    let result = values::alloc_uninit(SexpType::Integer, count)?;
    for (slot, &value) in values::ints_mut(result)
        .iter_mut()
        .zip(values::ints(operand))
    {
        *slot = if value == NA_INTEGER {
            NA_INTEGER
        } else {
            !value
        };
    }
    Ok(result)
}

/// An operand of a bitwise function as GNU R takes it: a double vector is coerced to integer,
/// and a value of any other type is left for the caller's type check, so a logical or a string
/// is an error rather than a number.
unsafe fn bitwise_operand(operand: Sexp) -> R<Sexp> {
    if operand.kind() == SexpType::Real {
        coerce_vector(operand, SexpType::Integer)
    } else {
        values::materialize(operand)
    }
}

unsafe fn unimplemented_bitwise_type(operand: Sexp, name: &str) -> Unwind {
    error(format!(
        "unimplemented type '{}' in '{name}'\n",
        crate::coerce::type_name(operand)
    ))
}

unsafe fn complex_part(call: &Call<'_>, part: u8) -> R<Sexp> {
    let operand = values::materialize(call.arg(0))?;
    let count = length(operand);
    // GNU R's `isNumeric`, which a factor is not.
    let numeric = match operand.kind() {
        SexpType::Complex | SexpType::Real | SexpType::Logical => true,
        SexpType::Integer => !values::inherits(operand, "factor"),
        _ => false,
    };
    if !numeric {
        return Err(call.error("non-numeric argument to function"));
    }
    if part == 4 {
        match operand.kind() {
            SexpType::Real => return Ok(operand),
            SexpType::Integer | SexpType::Logical => {
                return coerce_vector(operand, SexpType::Real);
            }
            _ => {}
        }
        let result = alloc(SexpType::Complex, count)?;
        for index in 0..count {
            let z = values::complexes(operand)[index];
            values::complexes_mut(result)[index] = Rcomplex { r: z.r, i: -z.i };
        }
        values::copy_most_attributes(operand, result, true)?;
        return Ok(result);
    }
    let result = alloc(SexpType::Real, count)?;
    for index in 0..count {
        let z = complex_at(operand, index);
        values::reals_mut(result)[index] = match part {
            0 => z.r,
            1 => z.i,
            2 => z.r.hypot(z.i),
            _ => z.i.atan2(z.r),
        };
    }
    values::copy_most_attributes(operand, result, true)?;
    Ok(result)
}

unsafe fn do_complex(call: &Call<'_>) -> R<Sexp> {
    let count = values::as_integer_scalar_warning(call.arg(0))?;
    if count == NA_INTEGER || count < 0 {
        return Err(error("invalid length"));
    }
    let count = count as usize;
    let real = coerce_vector(call.arg(1), SexpType::Real)?;
    let imaginary = coerce_vector(call.arg(2), SexpType::Real)?;
    let count = count.max(length(real)).max(length(imaginary));
    let result = alloc(SexpType::Complex, count)?;
    for index in 0..count {
        let r = if length(real) > 0 {
            values::reals(real)[index % length(real)]
        } else {
            0.0
        };
        let i = if length(imaginary) > 0 {
            values::reals(imaginary)[index % length(imaginary)]
        } else {
            0.0
        };
        values::complexes_mut(result)[index] = Rcomplex { r, i };
    }
    Ok(result)
}

pub(crate) unsafe fn do_parallel_min(call: &Call<'_>) -> R<Sexp> {
    parallel_extreme(call, false)
}

pub(crate) unsafe fn do_parallel_max(call: &Call<'_>) -> R<Sexp> {
    parallel_extreme(call, true)
}

unsafe fn parallel_extreme(call: &Call<'_>, is_max: bool) -> R<Sexp> {
    let na_rm = match values::as_logical_scalar(call.arg(0)) {
        NA_LOGICAL => return Err(error("invalid 'na.rm' value")),
        value => value == 1,
    };
    let items: Vec<Sexp> = call.args[1..]
        .iter()
        .map(|arg| values::materialize(arg.value))
        .collect::<R<_>>()?;
    let Some((&first, rest)) = items.split_first() else {
        return Err(error("no arguments"));
    };
    let input_type = |item: Sexp| match item.kind() {
        SexpType::Nil
        | SexpType::Logical
        | SexpType::Integer
        | SexpType::Real
        | SexpType::String => Ok(item.kind()),
        _ => Err(error("invalid input type")),
    };
    let mut kind = input_type(first)?;
    if rest.is_empty() {
        return Ok(first);
    }
    // As in GNU R, the first empty argument after a non-empty one, or the reverse, ends the
    // scan, so later arguments are neither checked nor counted.
    let mut count = length(first);
    for &item in rest {
        kind = coerce::higher_type(kind, input_type(item)?);
        let item_count = length(item);
        if (count > 0) != (item_count > 0) {
            count = 0;
            break;
        }
        count = count.max(item_count);
    }
    if matches!(kind, SexpType::Nil | SexpType::Logical) {
        kind = SexpType::Integer;
    }
    if count == 0 {
        return alloc(kind, 0);
    }
    if items
        .iter()
        .any(|&item| !count.is_multiple_of(length(item)))
    {
        crate::conditions::warning("an argument will be fractionally recycled")?;
    }
    if kind == SexpType::String {
        let result = alloc(SexpType::String, count)?;
        let strings: Vec<Sexp> = items
            .iter()
            .map(|&item| coerce_vector(item, SexpType::String))
            .collect::<R<_>>()?;
        for index in 0..count {
            let mut best: Option<Sexp> = None;
            let mut na = false;
            for &strings in &strings {
                let value = strings.element(index % length(strings));
                if value == values::na_string() {
                    na = true;
                    continue;
                }
                best = Some(match best {
                    None => value,
                    Some(current) => {
                        let ordering = crate::sort::collate(
                            &values::char_str(value),
                            &values::char_str(current),
                        );
                        if (is_max && ordering.is_gt()) || (!is_max && ordering.is_lt()) {
                            value
                        } else {
                            current
                        }
                    }
                });
            }
            values::set_elt(
                result,
                index,
                if na && !na_rm {
                    values::na_string()
                } else {
                    best.unwrap_or(values::na_string())
                },
            );
        }
        return Ok(result);
    }
    // As in GNU R, the items fold into the result one after another. A missing value replaces
    // the running one unless `na.rm`, and with `na.rm` only replaces a missing one, so the last
    // missing value met is the answer when it wins.
    if matches!(kind, SexpType::Integer | SexpType::Logical) {
        let result = values::alloc_uninit(SexpType::Integer, count)?;
        let out = values::ints_mut(result);
        for (position, &item) in items.iter().enumerate() {
            fold_items(out, values::ints(item), position == 0, |current, value| {
                let replace = if na_rm {
                    current == NA_INTEGER
                        || (value != NA_INTEGER && (value > current) == is_max && value != current)
                } else {
                    value == NA_INTEGER
                        || (current != NA_INTEGER
                            && (value > current) == is_max
                            && value != current)
                };
                if replace { value } else { current }
            });
        }
        return Ok(result);
    }
    let result = values::alloc_uninit(SexpType::Real, count)?;
    for (position, &item) in items.iter().enumerate() {
        let item = coerce_vector(item, SexpType::Real)?;
        let out = values::reals_mut(result);
        fold_items(out, values::reals(item), position == 0, |current, value| {
            let better = if is_max {
                value > current
            } else {
                value < current
            };
            let replace = if na_rm {
                current.is_nan() || better
            } else {
                better || value.is_nan()
            };
            if replace { value } else { current }
        });
    }
    Ok(result)
}

/// Folds `values`, recycled, into `out` with `combine(current, value)`, or copies them in when
/// `first`.
#[inline(always)]
fn fold_items<T: Copy>(out: &mut [T], values: &[T], first: bool, combine: impl Fn(T, T) -> T) {
    if let [value] = *values {
        for slot in out.iter_mut() {
            *slot = if first { value } else { combine(*slot, value) };
        }
        return;
    }
    for chunk in out.chunks_mut(values.len()) {
        if first {
            chunk.copy_from_slice(&values[..chunk.len()]);
        } else {
            for (slot, &value) in chunk.iter_mut().zip(values) {
                *slot = combine(*slot, value);
            }
        }
    }
}

unsafe fn do_tabulate(call: &Call<'_>) -> R<Sexp> {
    let bins = values::materialize(call.arg(0))?;
    let count = values::as_integer_scalar_warning(call.arg(1))?.max(0) as usize;
    let result = alloc(SexpType::Integer, count)?;
    for &value in values::ints(bins) {
        if value != NA_INTEGER && value >= 1 && (value as usize) <= count {
            values::ints_mut(result)[value as usize - 1] += 1;
        }
    }
    Ok(result)
}

unsafe fn do_which(call: &Call<'_>) -> R<Sexp> {
    let operand = values::materialize(call.arg(0))?;
    if operand.kind() != SexpType::Logical {
        return Err(call.error("argument to 'which' is not logical"));
    }
    // Each chunk of 64 flags becomes a mask of its `TRUE`s in a loop that vectorizes, so
    // counting is a popcount per word and the fill visits only the set bits.
    let count: usize = values::ints(operand)
        .chunks(64)
        .map(|chunk| true_mask(chunk).count_ones() as usize)
        .sum();
    let result = values::alloc_uninit(SexpType::Integer, count)?;
    let positions = values::ints_mut(result);
    let mut written = 0;
    for (chunk_index, chunk) in values::ints(operand).chunks(64).enumerate() {
        let mut mask = true_mask(chunk);
        let base = chunk_index * 64 + 1;
        while mask != 0 {
            positions[written] = (base + mask.trailing_zeros() as usize) as i32;
            written += 1;
            mask &= mask - 1;
        }
    }
    let names = values::names(operand);
    if names != nil() {
        let indices: Vec<usize> = values::ints(result)
            .iter()
            .map(|&position| position as usize - 1)
            .collect();
        let selected = crate::subset::select_elements(names, &indices)?;
        values::set_attr(result, symbols().names, selected)?;
    }
    Ok(result)
}

/// Bit `i` set when `chunk[i]` is `TRUE`, for a chunk of at most 64 logicals. The flags narrow
/// to bytes in a loop that vectorizes, and a multiply gathers each eight bytes' low bits into
/// the top byte, where byte `i` lands on bit `i`.
#[inline(always)]
fn true_mask(chunk: &[i32]) -> u64 {
    let mut bytes = [0u8; 64];
    for (byte, &value) in bytes.iter_mut().zip(chunk) {
        *byte = u8::from(value == 1);
    }
    let (groups, _) = bytes.as_chunks::<8>();
    groups.iter().enumerate().fold(0, |mask, (group, &eight)| {
        let gathered = u64::from_le_bytes(eight).wrapping_mul(0x0102_0408_1020_4080) >> 56;
        mask | gathered << (8 * group)
    })
}

unsafe fn which_extreme(call: &Call<'_>, is_max: bool) -> R<Sexp> {
    let mut operand = call.arg(0);
    // GNU R looks for the extreme of an object among its `xtfrm` keys, except of a data frame,
    // which `xtfrm` refuses.
    if operand.is_object() && !values::inherits(operand, "data.frame") {
        let keys = values::call(values::install("xtfrm")?, &[operand])?;
        operand = crate::eval::eval(keys, call.env()?)?;
        crate::heap().root(operand);
        if !matches!(
            operand.kind(),
            SexpType::Integer | SexpType::Logical | SexpType::Real
        ) {
            return alloc(SexpType::Integer, 0);
        }
    }
    let operand = values::materialize(operand)?;
    // GNU R keeps the first of equal values, so the extreme is found in one pass that vectorizes
    // and its first position in a second.
    let found = match operand.kind() {
        SexpType::Real => kernels::real_extreme_position(values::reals(operand), is_max),
        SexpType::Integer | SexpType::Logical => {
            let ints = values::ints(operand);
            // NA is `i32::MIN`, which the maximum passes over unless every value is NA.
            let extreme = if is_max {
                ints.iter()
                    .copied()
                    .max()
                    .filter(|&best| best != NA_INTEGER)
            } else {
                ints.iter()
                    .map(|&value| if value == NA_INTEGER { i32::MAX } else { value })
                    .min()
            };
            extreme.and_then(|extreme| ints.iter().position(|&value| value == extreme))
        }
        // GNU R coerces anything else to double, with that coercion's warnings.
        _ => {
            let reals = coerce_vector(operand, SexpType::Real)?;
            kernels::real_extreme_position(values::reals(reals), is_max)
        }
    };
    match found {
        None => alloc(SexpType::Integer, 0),
        Some(index) => {
            let result = values::integer_vector(&[index as i32 + 1])?;
            let names = values::names(operand);
            if names != nil() {
                let name = crate::subset::select_elements(names, &[index])?;
                values::set_attr(result, symbols().names, name)?;
            }
            Ok(result)
        }
    }
}

unsafe fn do_is_unsorted(call: &Call<'_>) -> R<Sexp> {
    let operand = values::materialize(call.arg(0))?;
    let strictly = values::require_flag(call.arg(2), "strictly")?;
    let count = length(operand);
    if !operand.kind().is_atomic() {
        if !operand.is_object() {
            return values::scalar_logical(NA_LOGICAL);
        }
        // GNU R leaves an object that is no atomic vector to its `[` and comparison methods.
        let compared = values::call(values::install(".gtn")?, &[operand, call.arg(2)])?;
        return crate::eval::eval(compared, call.env()?);
    }
    // GNU R's `isUnsorted` flags a pair only when `x[i] > x[i + 1]` (`>=` when `strictly`), so
    // a NaN is never out of order, and an integer `NA`, the smallest `int`, sorts first.
    let in_order = match operand.kind() {
        SexpType::Real if !operand.is_altrep() => {
            let values = values::reals(operand);
            Some(if strictly {
                crate::sort::adjacent_pairs_all(values, |left, right| !(left >= right))
            } else {
                crate::sort::adjacent_pairs_all(values, |left, right| !(left > right))
            })
        }
        SexpType::Integer | SexpType::Logical if !operand.is_altrep() => {
            let values = values::ints(operand);
            Some(if strictly {
                crate::sort::adjacent_pairs_all(values, |left, right| left < right)
            } else {
                crate::sort::adjacent_pairs_all(values, |left, right| left <= right)
            })
        }
        _ => None,
    };
    if let Some(in_order) = in_order {
        return scalar_bool(!in_order);
    }
    for index in 1..count {
        let ordering = match operand.kind() {
            SexpType::String => crate::sort::collate(
                &values::char_str(operand.element(index - 1)),
                &values::char_str(operand.element(index)),
            ),
            // GNU R's `ccmp` orders the imaginary parts where the real ones are equal.
            SexpType::Complex => {
                let before = complex_at(operand, index - 1);
                let after = complex_at(operand, index);
                before
                    .r
                    .partial_cmp(&after.r)
                    .filter(|ordering| ordering.is_ne())
                    .or_else(|| before.i.partial_cmp(&after.i))
                    .unwrap_or(std::cmp::Ordering::Equal)
            }
            _ => real_at(operand, index - 1)
                .partial_cmp(&real_at(operand, index))
                .unwrap_or(std::cmp::Ordering::Equal),
        };
        if ordering.is_gt() || (strictly && ordering.is_eq()) {
            return scalar_bool(true);
        }
    }
    scalar_bool(false)
}

fn do_pack_bits<'s>(context: &mut Cx<'s>, arguments: &Args<'_, 's>) -> R<Local<'s>> {
    let bits = arguments.value(0);
    let kind = arguments.value(1);
    let width = match handles::first_string(context, kind).as_deref() {
        Some("raw") => 8,
        Some("integer") => 32,
        Some("double") => 64,
        _ => return Err(error("invalid 'type' argument")),
    };
    if handles::length(context, kind) != 1 {
        return Err(error("invalid 'type' argument"));
    }
    if !matches!(
        bits.r_type(),
        SexpType::Raw | SexpType::Logical | SexpType::Integer
    ) {
        return Err(error("argument 'x' must be raw, integer or logical"));
    }
    let count = handles::length(context, bits);
    if !count.is_multiple_of(width) {
        return Err(error(format!(
            "argument 'x' must be a multiple of {width} long"
        )));
    }
    let not_standard = || error("internal error: an expanded vector has no standard form");
    let flags: Vec<u8> = match bits.r_type() {
        SexpType::Raw => {
            let raw = dense::<Raw>(context, bits)?.ok_or_else(not_standard)?;
            raw.as_slice(context).iter().map(|byte| byte & 1).collect()
        }
        SexpType::Logical => {
            let logicals = dense::<Logical>(context, bits)?.ok_or_else(not_standard)?;
            integer_flags(logicals.as_slice(context))?
        }
        _ => {
            let integers = dense::<Integer>(context, bits)?.ok_or_else(not_standard)?;
            integer_flags(integers.as_slice(context))?
        }
    };
    let packed = flags.chunks_exact(width).map(|chunk| {
        chunk
            .iter()
            .rev()
            .fold(0u64, |word, &flag| (word << 1) | u64::from(flag))
    });
    let words = count / width;
    match width {
        8 => {
            let mut result = context.alloc::<Raw>(words)?;
            for (slot, word) in result.as_mut_slice().iter_mut().zip(packed) {
                *slot = word as u8;
            }
            Ok(result.finish().value())
        }
        32 => {
            let mut result = context.alloc::<Integer>(words)?;
            for (slot, word) in result.as_mut_slice().iter_mut().zip(packed) {
                *slot = word as u32 as i32;
            }
            Ok(result.finish().value())
        }
        _ => {
            let mut result = context.alloc::<Real>(words)?;
            for (slot, word) in result.as_mut_slice().iter_mut().zip(packed) {
                *slot = f64::from_bits(word);
            }
            Ok(result.finish().value())
        }
    }
}

/// The low bit of each logical or integer, refusing an `NA`.
fn integer_flags(values: &[i32]) -> R<Vec<u8>> {
    if values.contains(&NA_INTEGER) {
        return Err(error("argument 'x' must not contain NAs"));
    }
    Ok(values.iter().map(|&value| (value & 1) as u8).collect())
}

/// `polyroot(z)`: the roots of the polynomial with coefficients `z` in increasing order, by
/// Jenkins and Traub's three-stage algorithm (ACM TOMS 419), which GNU R also uses, so the roots
/// come out in the order it finds them: zeros at the origin first, then by deflation, roughly
/// smallest modulus first.
unsafe fn do_polyroot(call: &Call<'_>) -> R<Sexp> {
    let input = call.arg(0);
    if !matches!(
        input.kind(),
        SexpType::Complex | SexpType::Real | SexpType::Integer | SexpType::Logical
    ) {
        return Err(crate::sort::unimplemented_type(input, "polyroot"));
    }
    let input = coerce_vector(input, SexpType::Complex)?;
    let coefficients: Vec<Rcomplex> = values::complexes(input).to_vec();
    // An `NA` counts as a nonzero coefficient, and a polynomial of degree 0 has no roots
    // whatever its constant, so only the coefficients of a higher degree must be finite.
    let degree = coefficients
        .iter()
        .rposition(|value| value.r != 0.0 || value.i != 0.0)
        .unwrap_or(0);
    if degree == 0 {
        return alloc(SexpType::Complex, 0);
    }
    if coefficients[..=degree]
        .iter()
        .any(|value| !value.r.is_finite() || !value.i.is_finite())
    {
        return Err(error("invalid polynomial coefficient"));
    }
    let highest_first: Vec<(f64, f64)> = coefficients[..=degree]
        .iter()
        .rev()
        .map(|value| (value.r, value.i))
        .collect();
    let roots = JenkinsTraub::roots(&highest_first)
        .ok_or_else(|| call.error("root finding code failed"))?;
    let result = alloc(SexpType::Complex, roots.len())?;
    for (slot, root) in values::complexes_mut(result).iter_mut().zip(roots) {
        *slot = Rcomplex {
            r: root.0,
            i: root.1,
        };
    }
    Ok(result)
}

/// The state of the Jenkins-Traub iteration: the deflated polynomial `p` with the highest
/// coefficient first, the current H polynomial, the shift `s`, and the quotients that Horner
/// evaluation leaves behind.
struct JenkinsTraub {
    p: Vec<(f64, f64)>,
    h: Vec<(f64, f64)>,
    saved_h: Vec<(f64, f64)>,
    quotient_p: Vec<(f64, f64)>,
    quotient_h: Vec<(f64, f64)>,
    shift: (f64, f64),
    p_value: (f64, f64),
    t: (f64, f64),
}

const JT_ETA: f64 = f64::EPSILON;
const JT_ARE: f64 = JT_ETA;
const JT_MRE: f64 = 2.0 * std::f64::consts::SQRT_2 * JT_ETA;

impl JenkinsTraub {
    /// The zeros of the polynomial with `coefficients`, highest degree first, or `None` when the
    /// iteration fails to converge.
    fn roots(coefficients: &[(f64, f64)]) -> Option<Vec<(f64, f64)>> {
        let degree = coefficients.len().checked_sub(1)?;
        let mut roots = Vec::with_capacity(degree);
        let mut count = coefficients.len();
        while count > 1 && coefficients[count - 1] == (0.0, 0.0) {
            roots.push((0.0, 0.0));
            count -= 1;
        }
        let mut state = JenkinsTraub {
            p: coefficients[..count].to_vec(),
            h: vec![(0.0, 0.0); count],
            saved_h: vec![(0.0, 0.0); count],
            quotient_p: vec![(0.0, 0.0); count],
            quotient_h: vec![(0.0, 0.0); count],
            shift: (0.0, 0.0),
            p_value: (0.0, 0.0),
            t: (0.0, 0.0),
        };
        let moduli: Vec<f64> = state.p.iter().map(|value| value.0.hypot(value.1)).collect();
        let factor = jt_scale(&moduli);
        if factor != 1.0 {
            for value in &mut state.p {
                *value = (value.0 * factor, value.1 * factor);
            }
        }
        // The shifts start at 45 degrees below the real axis and rotate by 94 degrees each time.
        let (cos_rotation, sin_rotation) =
            (-0.069_756_473_744_125_3_f64, 0.997_564_050_259_824_2_f64);
        let mut direction = (
            std::f64::consts::FRAC_1_SQRT_2,
            -std::f64::consts::FRAC_1_SQRT_2,
        );
        while state.p.len() > 2 {
            let moduli: Vec<f64> = state.p.iter().map(|value| value.0.hypot(value.1)).collect();
            let bound = jt_cauchy(&moduli);
            let mut zero = None;
            'passes: for _ in 0..2 {
                state.no_shift(5);
                for attempt in 1..10 {
                    direction = (
                        cos_rotation * direction.0 - sin_rotation * direction.1,
                        sin_rotation * direction.0 + cos_rotation * direction.1,
                    );
                    state.shift = (bound * direction.0, bound * direction.1);
                    if let Some(found) = state.fixed_shift(10 * attempt) {
                        zero = Some(found);
                        break 'passes;
                    }
                }
            }
            roots.push(zero?);
            let remaining = state.p.len() - 1;
            state.p = state.quotient_p[..remaining].to_vec();
        }
        if let [first, second] = state.p[..] {
            roots.push(jt_divide((-second.0, -second.1), first));
        }
        Some(roots)
    }

    /// The first stage: H polynomials without a shift, starting from the derivative of P.
    fn no_shift(&mut self, iterations: usize) {
        let count = self.p.len();
        let n = count - 1;
        for index in 0..n {
            let weight = (count - index - 1) as f64;
            self.h[index] = (
                weight * self.p[index].0 / n as f64,
                weight * self.p[index].1 / n as f64,
            );
        }
        for _ in 0..iterations {
            let last_h = self.h[n - 1];
            let last_p = self.p[n - 1];
            if last_h.0.hypot(last_h.1) <= JT_ETA * 10.0 * last_p.0.hypot(last_p.1) {
                for index in (1..n).rev() {
                    self.h[index] = self.h[index - 1];
                }
                self.h[0] = (0.0, 0.0);
            } else {
                let t = jt_divide((-self.p[count - 1].0, -self.p[count - 1].1), last_h);
                for index in (1..n).rev() {
                    let previous = self.h[index - 1];
                    self.h[index] = (
                        t.0 * previous.0 - t.1 * previous.1 + self.p[index].0,
                        t.0 * previous.1 + t.1 * previous.0 + self.p[index].1,
                    );
                }
                self.h[0] = self.p[0];
            }
        }
    }

    /// The second stage with a fixed shift, handing over to the third stage once the estimates
    /// settle. Returns the zero found.
    fn fixed_shift(&mut self, iterations: usize) -> Option<(f64, f64)> {
        let n = self.p.len() - 1;
        self.p_value = jt_evaluate(&self.p, self.shift, &mut self.quotient_p);
        let mut testing = true;
        let mut passed = false;
        let mut h_vanishes = self.calculate_t();
        let mut zero = self.shift;
        for step in 1..=iterations {
            let old_t = self.t;
            self.next_h(h_vanishes);
            h_vanishes = self.calculate_t();
            zero = (self.shift.0 + self.t.0, self.shift.1 + self.t.1);
            if h_vanishes || !testing || step == iterations {
                continue;
            }
            if (self.t.0 - old_t.0).hypot(self.t.1 - old_t.1) >= 0.5 * zero.0.hypot(zero.1) {
                passed = false;
                continue;
            }
            if !passed {
                passed = true;
                continue;
            }
            // The weak convergence test passed twice: try the third stage, keeping this H
            // polynomial and shift to come back to if it fails.
            self.saved_h[..n].copy_from_slice(&self.h[..n]);
            let saved_shift = self.shift;
            if let Some(found) = self.variable_shift(10, zero) {
                return Some(found);
            }
            testing = false;
            self.h[..n].copy_from_slice(&self.saved_h[..n]);
            self.shift = saved_shift;
            self.p_value = jt_evaluate(&self.p, self.shift, &mut self.quotient_p);
            h_vanishes = self.calculate_t();
        }
        self.variable_shift(10, zero)
    }

    /// The third stage: shifts that follow the estimate, until P is below its rounding error.
    fn variable_shift(&mut self, iterations: usize, start: (f64, f64)) -> Option<(f64, f64)> {
        let mut stalled = false;
        let mut old_modulus = 0.0;
        let mut relative_step: f64 = 0.0;
        self.shift = start;
        for step in 1..=iterations {
            self.p_value = jt_evaluate(&self.p, self.shift, &mut self.quotient_p);
            let modulus = self.p_value.0.hypot(self.p_value.1);
            let shift_modulus = self.shift.0.hypot(self.shift.1);
            if modulus <= 20.0 * jt_error_bound(&self.quotient_p, shift_modulus, modulus) {
                return Some(self.shift);
            }
            let mut take_fixed_steps = false;
            if step != 1 {
                if !stalled && modulus >= old_modulus && relative_step < 0.05 {
                    // The iteration has stalled, probably on a cluster of zeros: a few fixed
                    // shift steps into the cluster make one zero dominate.
                    let factor = relative_step.max(JT_ETA).sqrt();
                    stalled = true;
                    let real = self.shift.0 * (factor + 1.0) - self.shift.1 * factor;
                    self.shift.1 = self.shift.0 * factor + self.shift.1 * (factor + 1.0);
                    self.shift.0 = real;
                    self.p_value = jt_evaluate(&self.p, self.shift, &mut self.quotient_p);
                    for _ in 0..5 {
                        let vanishes = self.calculate_t();
                        self.next_h(vanishes);
                    }
                    old_modulus = f64::INFINITY;
                    take_fixed_steps = true;
                } else if modulus * 0.1 > old_modulus {
                    return None;
                }
            }
            if !take_fixed_steps {
                old_modulus = modulus;
            }
            let vanishes = self.calculate_t();
            self.next_h(vanishes);
            if self.calculate_t() {
                continue;
            }
            relative_step = self.t.0.hypot(self.t.1) / self.shift.0.hypot(self.shift.1);
            self.shift = (self.shift.0 + self.t.0, self.shift.1 + self.t.1);
        }
        None
    }

    /// `t = -P(s) / H(s)`, or zero when H(s) is negligible, which the result reports.
    fn calculate_t(&mut self) -> bool {
        let n = self.p.len() - 1;
        let h_value = jt_evaluate(&self.h[..n], self.shift, &mut self.quotient_h);
        let last = self.h[n - 1];
        let vanishes = h_value.0.hypot(h_value.1) <= JT_ARE * 10.0 * last.0.hypot(last.1);
        self.t = if vanishes {
            (0.0, 0.0)
        } else {
            jt_divide((-self.p_value.0, -self.p_value.1), h_value)
        };
        vanishes
    }

    /// The next H polynomial from the quotients of the last evaluations.
    fn next_h(&mut self, h_vanishes: bool) {
        let n = self.p.len() - 1;
        for index in 1..n {
            let previous = self.quotient_h[index - 1];
            self.h[index] = if h_vanishes {
                previous
            } else {
                (
                    self.t.0 * previous.0 - self.t.1 * previous.1 + self.quotient_p[index].0,
                    self.t.0 * previous.1 + self.t.1 * previous.0 + self.quotient_p[index].1,
                )
            };
        }
        self.h[0] = if h_vanishes {
            (0.0, 0.0)
        } else {
            self.quotient_p[0]
        };
    }
}

/// Horner evaluation of `polynomial` at `x`, leaving the partial sums in `partial`.
fn jt_evaluate(polynomial: &[(f64, f64)], x: (f64, f64), partial: &mut [(f64, f64)]) -> (f64, f64) {
    let mut value = polynomial[0];
    partial[0] = value;
    for (index, coefficient) in polynomial.iter().enumerate().skip(1) {
        value = (
            value.0 * x.0 - value.1 * x.1 + coefficient.0,
            value.0 * x.1 + value.1 * x.0 + coefficient.1,
        );
        partial[index] = value;
    }
    value
}

/// A bound on the rounding error of evaluating the polynomial whose Horner partial sums are
/// `partial`, at a point of modulus `modulus` where its value has modulus `value_modulus`.
fn jt_error_bound(partial: &[(f64, f64)], modulus: f64, value_modulus: f64) -> f64 {
    let mut bound = partial[0].0.hypot(partial[0].1) * JT_MRE / (JT_ARE + JT_MRE);
    for value in partial {
        bound = bound * modulus + value.0.hypot(value.1);
    }
    bound * (JT_ARE + JT_MRE) - value_modulus * JT_MRE
}

/// A lower bound on the moduli of the zeros, from the polynomial with coefficient `moduli`
/// whose constant term is negated (Cauchy's bound), refined by Newton's method.
fn jt_cauchy(moduli: &[f64]) -> f64 {
    let count = moduli.len();
    let n = count - 1;
    let mut terms = moduli.to_vec();
    terms[n] = -terms[n];
    let mut x = ((-terms[n]).ln() - terms[0].ln()) / n as f64;
    x = x.exp();
    if terms[n - 1] != 0.0 {
        x = x.min(-terms[n] / terms[n - 1]);
    }
    loop {
        let candidate = x * 0.1;
        let value = terms
            .iter()
            .skip(1)
            .fold(terms[0], |sum, term| sum * candidate + term);
        if value <= 0.0 {
            break;
        }
        x = candidate;
    }
    let mut step = x;
    let mut partial = vec![0.0; count];
    while (step / x).abs() > 0.005 {
        partial[0] = terms[0];
        for index in 1..count {
            partial[index] = partial[index - 1] * x + terms[index];
        }
        let value = partial[n];
        let derivative = partial[1..n]
            .iter()
            .fold(partial[0], |sum, term| sum * x + term);
        step = value / derivative;
        x -= step;
    }
    x
}

/// A power of two that brings coefficients with these `moduli` away from overflow and underflow,
/// or 1 when they are safe already.
fn jt_scale(moduli: &[f64]) -> f64 {
    let high = f64::MAX.sqrt();
    let low = f64::MIN_POSITIVE / JT_ETA;
    let largest = moduli.iter().copied().fold(0.0, f64::max);
    let smallest = moduli
        .iter()
        .copied()
        .filter(|value| *value != 0.0)
        .fold(f64::MAX, f64::min);
    if smallest >= low && largest <= high {
        return 1.0;
    }
    let ratio = low / smallest;
    let factor = if ratio <= 1.0 {
        1.0 / (largest.sqrt() * smallest.sqrt())
    } else if f64::MAX / ratio > largest {
        1.0
    } else {
        ratio
    };
    let exponent = (factor.ln() / 2f64.ln() + 0.5) as i32;
    2f64.powi(exponent)
}

/// Complex division, infinite when the divisor is zero.
fn jt_divide(numerator: (f64, f64), divisor: (f64, f64)) -> (f64, f64) {
    let (a, b) = numerator;
    let (c, d) = divisor;
    if c == 0.0 && d == 0.0 {
        return (f64::MAX, f64::MAX);
    }
    if c.abs() < d.abs() {
        let ratio = c / d;
        let denominator = d + ratio * c;
        ((a * ratio + b) / denominator, (b * ratio - a) / denominator)
    } else {
        let ratio = d / c;
        let denominator = c + ratio * d;
        ((a + b * ratio) / denominator, (b - a * ratio) / denominator)
    }
}
