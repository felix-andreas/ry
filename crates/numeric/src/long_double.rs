//! A software model of the x87 80-bit `long double` that GNU R accumulates sums and means in.
//!
//! GNU R's `sum`, `mean`, `rowSums`, `cov` and friends add doubles into a `long double`, whose
//! 64-bit significand rounds differently from both plain doubles and compensated summation.
//! Matching it bit for bit is what makes `mean(c(1:9, -1e300, 1e300))` exactly 0, as in GNU R,
//! rather than the more accurate 45/11 that an error-tracking sum gives.

use std::{
    cmp::Ordering,
    ops::{Add, AddAssign, Div, Mul, Sub},
};

/// A value with a 64-bit significand and an unbounded exponent, rounded to nearest even after
/// every operation the way x87 extended precision is. Infinities and NaN keep their double.
#[derive(Clone, Copy, Debug)]
pub struct LongDouble(Repr);

#[derive(Clone, Copy, Debug)]
enum Repr {
    /// `significand * 2^exponent`, with the top bit of a nonzero significand set.
    Finite {
        negative: bool,
        significand: u64,
        exponent: i32,
    },
    Special(f64),
}

/// Guard bits kept below an aligned significand, enough for a correctly rounded sum.
const GUARD: u32 = 62;

impl LongDouble {
    pub const ZERO: LongDouble = LongDouble(Repr::Finite {
        negative: false,
        significand: 0,
        exponent: 0,
    });

    pub fn to_f64(self) -> f64 {
        match self.0 {
            Repr::Special(value) => value,
            Repr::Finite {
                negative,
                significand,
                exponent,
            } => {
                let magnitude = if significand == 0 {
                    0.0
                } else {
                    significand_to_f64(significand, exponent)
                };
                if negative { -magnitude } else { magnitude }
            }
        }
    }

    pub fn is_finite(self) -> bool {
        self.to_f64().is_finite()
    }

    /// The correctly rounded square root, as `sqrtl` gives it.
    pub fn sqrt(self) -> LongDouble {
        let Repr::Finite {
            negative,
            significand,
            exponent,
        } = self.0
        else {
            return LongDouble(Repr::Special(self.to_f64().sqrt()));
        };
        if significand == 0 {
            return self;
        }
        if negative {
            return LongDouble(Repr::Special(f64::NAN));
        }
        // Widen to 127 or 128 bits with an even exponent left over, so the integer root has
        // exactly 64 bits.
        let shift = if (exponent - 63) % 2 == 0 { 63 } else { 64 };
        let radicand = (significand as u128) << shift;
        let mut root = (radicand as f64).sqrt() as u128 + (1 << 13);
        loop {
            let next = (root + radicand / root) / 2;
            if next >= root {
                break;
            }
            root = next;
        }
        // An integer radicand is never exactly halfway between two roots, so rounding to
        // nearest only asks whether it passes `root^2 + root`.
        let rounded = if radicand - root * root > root {
            root + 1
        } else {
            root
        };
        round_wide(false, rounded, (exponent - shift) / 2)
    }

    /// The largest integer not above the value, as `floorl` gives it.
    pub fn floor(self) -> LongDouble {
        let Repr::Finite {
            negative,
            significand,
            exponent,
        } = self.0
        else {
            return self;
        };
        if significand == 0 || exponent >= 0 {
            return self;
        }
        let fraction_bits = exponent.unsigned_abs();
        let (whole, has_fraction) = if fraction_bits >= 64 {
            (0, true)
        } else {
            (
                significand >> fraction_bits,
                significand & ((1u64 << fraction_bits) - 1) != 0,
            )
        };
        let whole = if negative && has_fraction {
            whole as u128 + 1
        } else {
            whole as u128
        };
        if whole == 0 {
            return LongDouble(Repr::Finite {
                negative,
                significand: 0,
                exponent: 0,
            });
        }
        round_wide(negative, whole, 0)
    }

    /// The nearest integer, ties to even, as `nearbyintl` gives it in the default rounding mode.
    pub fn nearbyint(self) -> LongDouble {
        let Repr::Finite {
            negative,
            significand,
            exponent,
        } = self.0
        else {
            return self;
        };
        if significand == 0 || exponent >= 0 {
            return self;
        }
        let fraction_bits = exponent.unsigned_abs();
        if fraction_bits > 64 {
            // Below one half.
            return LongDouble(Repr::Finite {
                negative,
                significand: 0,
                exponent: 0,
            });
        }
        let wide = significand as u128;
        let whole = wide >> fraction_bits;
        let rest = wide & ((1u128 << fraction_bits) - 1);
        let half = 1u128 << (fraction_bits - 1);
        let rounded = if rest > half || (rest == half && whole & 1 == 1) {
            whole + 1
        } else {
            whole
        };
        if rounded == 0 {
            return LongDouble(Repr::Finite {
                negative,
                significand: 0,
                exponent: 0,
            });
        }
        round_wide(negative, rounded, 0)
    }

    /// A positive value from a significand with its top bit set and the power of two that
    /// scales it, the layout of the x87 format's bytes.
    pub const fn from_parts(significand: u64, exponent: i32) -> LongDouble {
        LongDouble(Repr::Finite {
            negative: false,
            significand,
            exponent,
        })
    }

    fn negate(self) -> LongDouble {
        match self.0 {
            Repr::Special(value) => LongDouble(Repr::Special(-value)),
            Repr::Finite {
                negative,
                significand,
                exponent,
            } => LongDouble(Repr::Finite {
                negative: !negative,
                significand,
                exponent,
            }),
        }
    }
}

impl PartialEq for LongDouble {
    fn eq(&self, other: &LongDouble) -> bool {
        self.partial_cmp(other) == Some(Ordering::Equal)
    }
}

impl PartialOrd for LongDouble {
    fn partial_cmp(&self, other: &LongDouble) -> Option<Ordering> {
        let (
            Repr::Finite {
                negative: left_negative,
                significand: left,
                exponent: left_exponent,
            },
            Repr::Finite {
                negative: right_negative,
                significand: right,
                exponent: right_exponent,
            },
        ) = (self.0, other.0)
        else {
            return self.to_f64().partial_cmp(&other.to_f64());
        };
        let sign = |negative: bool, significand: u64| match (significand, negative) {
            (0, _) => 0,
            (_, true) => -1,
            (_, false) => 1,
        };
        let (left_sign, right_sign) = (sign(left_negative, left), sign(right_negative, right));
        if left_sign != right_sign || left_sign == 0 {
            return Some(left_sign.cmp(&right_sign));
        }
        // Normalized significands make the exponent the leading key.
        let magnitude = (left_exponent, left).cmp(&(right_exponent, right));
        Some(if left_sign < 0 {
            magnitude.reverse()
        } else {
            magnitude
        })
    }
}

impl From<f64> for LongDouble {
    fn from(value: f64) -> LongDouble {
        if !value.is_finite() {
            return LongDouble(Repr::Special(value));
        }
        let negative = value.is_sign_negative();
        if value == 0.0 {
            return LongDouble(Repr::Finite {
                negative,
                significand: 0,
                exponent: 0,
            });
        }
        let bits = value.to_bits();
        let biased = ((bits >> 52) & 0x7ff) as i32;
        let fraction = bits & ((1 << 52) - 1);
        let (raw, exponent) = if biased == 0 {
            (fraction, -1074)
        } else {
            (fraction | (1 << 52), biased - 1075)
        };
        let shift = raw.leading_zeros();
        LongDouble(Repr::Finite {
            negative,
            significand: raw << shift,
            exponent: exponent - shift as i32,
        })
    }
}

impl Add for LongDouble {
    type Output = LongDouble;

    fn add(self, other: LongDouble) -> LongDouble {
        let (
            Repr::Finite {
                negative: left_negative,
                significand: left,
                exponent: left_exponent,
            },
            Repr::Finite {
                negative: right_negative,
                significand: right,
                exponent: right_exponent,
            },
        ) = (self.0, other.0)
        else {
            return LongDouble(Repr::Special(self.to_f64() + other.to_f64()));
        };
        if right == 0 {
            if left == 0 {
                // Only `-0 + -0` is negative zero under round to nearest.
                return LongDouble(Repr::Finite {
                    negative: left_negative && right_negative,
                    significand: 0,
                    exponent: 0,
                });
            }
            return self;
        }
        if left == 0 {
            return other;
        }
        let ((big_negative, big, big_exponent), (small_negative, small, small_exponent)) =
            if (left_exponent, left) >= (right_exponent, right) {
                (
                    (left_negative, left, left_exponent),
                    (right_negative, right, right_exponent),
                )
            } else {
                (
                    (right_negative, right, right_exponent),
                    (left_negative, left, left_exponent),
                )
            };
        let big_wide = (big as u128) << GUARD;
        let small_wide = (small as u128) << GUARD;
        let distance = (big_exponent - small_exponent) as u32;
        // Bits shifted out of the smaller operand survive as a sticky low bit, which is all the
        // rounding step needs to know about them.
        let small_aligned = if distance >= 127 {
            1
        } else {
            let shifted = small_wide >> distance;
            let lost = small_wide & ((1u128 << distance) - 1);
            shifted | u128::from(lost != 0)
        };
        let total = if big_negative == small_negative {
            big_wide + small_aligned
        } else {
            big_wide - small_aligned
        };
        if total == 0 {
            return LongDouble::ZERO;
        }
        round_wide(big_negative, total, big_exponent - GUARD as i32)
    }
}

impl Sub for LongDouble {
    type Output = LongDouble;

    // Subtraction is exactly addition of the negated operand, which flips only the sign.
    #[allow(clippy::suspicious_arithmetic_impl)]
    fn sub(self, other: LongDouble) -> LongDouble {
        self + other.negate()
    }
}

impl Mul for LongDouble {
    type Output = LongDouble;

    fn mul(self, other: LongDouble) -> LongDouble {
        let (
            Repr::Finite {
                negative: left_negative,
                significand: left,
                exponent: left_exponent,
            },
            Repr::Finite {
                negative: right_negative,
                significand: right,
                exponent: right_exponent,
            },
        ) = (self.0, other.0)
        else {
            return LongDouble(Repr::Special(self.to_f64() * other.to_f64()));
        };
        let negative = left_negative != right_negative;
        if left == 0 || right == 0 {
            return LongDouble(Repr::Finite {
                negative,
                significand: 0,
                exponent: 0,
            });
        }
        round_wide(
            negative,
            left as u128 * right as u128,
            left_exponent + right_exponent,
        )
    }
}

impl AddAssign<f64> for LongDouble {
    fn add_assign(&mut self, value: f64) {
        *self = *self + LongDouble::from(value);
    }
}

impl Div for LongDouble {
    type Output = LongDouble;

    fn div(self, other: LongDouble) -> LongDouble {
        let (
            Repr::Finite {
                negative: left_negative,
                significand: left,
                exponent: left_exponent,
            },
            Repr::Finite {
                negative: right_negative,
                significand: right,
                exponent: right_exponent,
            },
        ) = (self.0, other.0)
        else {
            return LongDouble(Repr::Special(self.to_f64() / other.to_f64()));
        };
        if right == 0 {
            return LongDouble(Repr::Special(self.to_f64() / other.to_f64()));
        }
        let negative = left_negative != right_negative;
        if left == 0 {
            return LongDouble(Repr::Finite {
                negative,
                significand: 0,
                exponent: 0,
            });
        }
        // Both significands have their top bit set, so the first quotient has at least 64
        // bits; two more bits and a sticky bit make the rounding exact.
        let numerator = (left as u128) << 64;
        let divisor = right as u128;
        let (quotient, remainder) = (numerator / divisor, numerator % divisor);
        let extra = (remainder << 2) / divisor;
        let sticky = u128::from((remainder << 2) % divisor != 0);
        round_wide(
            negative,
            (quotient << 2) | extra | sticky,
            left_exponent - right_exponent - 66,
        )
    }
}

/// Division by a count, which is how every GNU R mean finishes.
impl Div<usize> for LongDouble {
    type Output = LongDouble;

    fn div(self, count: usize) -> LongDouble {
        let Repr::Finite {
            negative,
            significand,
            exponent,
        } = self.0
        else {
            return LongDouble(Repr::Special(self.to_f64() / count as f64));
        };
        if count == 0 {
            return LongDouble(Repr::Special(self.to_f64() / 0.0));
        }
        if significand == 0 {
            return self;
        }
        let numerator = (significand as u128) << 64;
        let divisor = count as u128;
        let quotient = numerator / divisor;
        let sticky = u128::from(!numerator.is_multiple_of(divisor));
        round_wide(negative, quotient | sticky, exponent - 64)
    }
}

/// `total` plus every value in order, rounding after each addition, as a C loop of
/// `total += values[i]` on a `long double` does.
pub fn add_all(total: LongDouble, values: &[f64]) -> LongDouble {
    #[cfg(all(target_arch = "x86_64", not(windows)))]
    if let Some(start) = to_x87(total) {
        return from_x87(x87::add_all(start, values));
    }
    values
        .iter()
        .fold(total, |total, &value| total + LongDouble::from(value))
}

/// `total` plus every value that is not NaN or NA, in order, as GNU R's `sum(x, na.rm = TRUE)`
/// loop adds them.
pub fn add_all_numbers(total: LongDouble, values: &[f64]) -> LongDouble {
    #[cfg(all(target_arch = "x86_64", not(windows)))]
    if let Some(start) = to_x87(total) {
        return from_x87(x87::add_all_numbers(start, values));
    }
    values
        .iter()
        .filter(|value| !value.is_nan())
        .fold(total, |total, &value| total + LongDouble::from(value))
}

/// `total` times every value in order, rounding after each multiplication, as GNU R's `prod`
/// loop on a `long double` does, or the first NaN or NA when one comes first. A product that is
/// already NaN (`Inf * 0`) when the first NaN input arrives wins over it, because the x87 unit
/// keeps its register NaN against a signaling NA from memory.
pub fn multiply_all(total: LongDouble, values: &[f64]) -> Result<LongDouble, f64> {
    let stop = |product: LongDouble, value: f64| {
        let product = product.to_f64();
        if product.is_nan() { product } else { value }
    };
    #[cfg(all(target_arch = "x86_64", not(windows)))]
    if let Some(start) = to_x87(total) {
        let (product, unread) = x87::multiply_all(start, values);
        return match unread {
            0 => Ok(from_x87(product)),
            _ => Err(stop(from_x87(product), values[values.len() - unread])),
        };
    }
    values.iter().try_fold(total, |total, &value| {
        if value.is_nan() {
            Err(stop(total, value))
        } else {
            Ok(total * LongDouble::from(value))
        }
    })
}

/// `total` times every value that is not NaN or NA, in order, as `prod(x, na.rm = TRUE)` does.
pub fn multiply_all_numbers(total: LongDouble, values: &[f64]) -> LongDouble {
    #[cfg(all(target_arch = "x86_64", not(windows)))]
    if let Some(start) = to_x87(total) {
        return from_x87(x87::multiply_all_numbers(start, values));
    }
    values
        .iter()
        .filter(|value| !value.is_nan())
        .fold(total, |total, &value| total * LongDouble::from(value))
}

/// `total` plus every `value - offset` in order, rounding after each subtraction and addition,
/// as GNU R's second pass over the deviations from a mean does.
pub fn add_differences(total: LongDouble, values: &[f64], offset: LongDouble) -> LongDouble {
    #[cfg(all(target_arch = "x86_64", not(windows)))]
    if let (Some(start), Some(offset)) = (to_x87(total), to_x87(offset)) {
        return from_x87(x87::add_differences(start, values, offset));
    }
    values.iter().fold(total, |total, &value| {
        total + (LongDouble::from(value) - offset)
    })
}

/// `total` plus every `(x[i] - x_offset) * (y[i] - y_offset)` in order, rounding after each
/// operation, as GNU R's covariance loop does. The slices must have the same length.
pub fn add_products(
    total: LongDouble,
    x: &[f64],
    y: &[f64],
    x_offset: LongDouble,
    y_offset: LongDouble,
) -> LongDouble {
    assert_eq!(x.len(), y.len(), "covariance columns differ in length");
    #[cfg(all(target_arch = "x86_64", not(windows)))]
    if let (Some(start), Some(x_offset), Some(y_offset)) =
        (to_x87(total), to_x87(x_offset), to_x87(y_offset))
    {
        return from_x87(x87::add_products(start, x, y, x_offset, y_offset));
    }
    x.iter().zip(y).fold(total, |total, (&x, &y)| {
        total + (LongDouble::from(x) - x_offset) * (LongDouble::from(y) - y_offset)
    })
}

/// Four covariance sums at once, sharing `x`: entry `j` is the sum of every
/// `(x[i] - x_offset) * (y[j][i] - y_offsets[j])` in order, divided by `divisor` and rounded to
/// double, with every operation before the final rounding in long double, as GNU R's
/// complete-observation covariance computes it. The offsets are doubles, as GNU R's column means
/// are. The four sums are independent, so they overlap in the floating-point unit where one
/// alone waits on each addition. Every slice must be as long as `x`.
pub fn covariances_by_four(
    x: &[f64],
    x_offset: f64,
    y: [&[f64]; 4],
    y_offsets: [f64; 4],
    divisor: i64,
) -> [f64; 4] {
    assert!(
        y.iter().all(|column| column.len() == x.len()),
        "covariance columns differ in length"
    );
    #[cfg(all(target_arch = "x86_64", not(windows)))]
    return x87::covariances_by_four(x, x_offset, y, y_offsets, divisor);
    #[cfg(not(all(target_arch = "x86_64", not(windows))))]
    std::array::from_fn(|j| {
        let total = add_products(
            LongDouble::ZERO,
            x,
            y[j],
            LongDouble::from(x_offset),
            LongDouble::from(y_offsets[j]),
        );
        (total / divisor as usize).to_f64()
    })
}

/// One covariance sum as `covariances_by_four` computes each of its four.
pub fn covariance(x: &[f64], x_offset: f64, y: &[f64], y_offset: f64, divisor: i64) -> f64 {
    assert_eq!(x.len(), y.len(), "covariance columns differ in length");
    #[cfg(all(target_arch = "x86_64", not(windows)))]
    return x87::covariance(x, x_offset, y, y_offset, divisor);
    #[cfg(not(all(target_arch = "x86_64", not(windows))))]
    {
        let total = add_products(
            LongDouble::ZERO,
            x,
            y,
            LongDouble::from(x_offset),
            LongDouble::from(y_offset),
        );
        (total / divisor as usize).to_f64()
    }
}

/// GNU R's `cumsum` of doubles: each running long double total, rounded to double into `out`,
/// for the shorter of the two. GNU R stops adding at the first NaN or NA element: every later
/// total is the default NaN, and the caller marks the totals from the first NA on as NA. So a
/// NaN's sign and payload never reach a total, and the x87 unit, which takes a microcode assist
/// on each NaN operand, never sees one.
pub fn running_sums(values: &[f64], out: &mut [f64]) {
    let count = values.len().min(out.len());
    #[cfg(all(target_arch = "x86_64", not(windows)))]
    let first = x87::running_sums(&values[..count], &mut out[..count]);
    #[cfg(not(all(target_arch = "x86_64", not(windows))))]
    let first = {
        let mut total = LongDouble::ZERO;
        let mut first = count;
        for (index, (&value, out)) in values[..count].iter().zip(&mut out[..count]).enumerate() {
            if value.is_nan() {
                first = index;
                break;
            }
            total += value;
            *out = total.to_f64();
        }
        first
    };
    out[first..count].fill(f64::NAN);
}

/// GNU R's `cumprod` of doubles: each running long double product, rounded to double into
/// `out`, for the shorter of the two. NA and NaN end the products as in `running_sums`.
pub fn running_products(values: &[f64], out: &mut [f64]) {
    let count = values.len().min(out.len());
    #[cfg(all(target_arch = "x86_64", not(windows)))]
    let first = x87::running_products(&values[..count], &mut out[..count]);
    #[cfg(not(all(target_arch = "x86_64", not(windows))))]
    let first = {
        let mut product = LongDouble::from(1.0);
        let mut first = count;
        for (index, (&value, out)) in values[..count].iter().zip(&mut out[..count]).enumerate() {
            if value.is_nan() {
                first = index;
                break;
            }
            product = product * LongDouble::from(value);
            *out = product.to_f64();
        }
        first
    };
    out[first..count].fill(f64::NAN);
}

/// GNU R's `rowSums` (`divisor` 1) or `rowMeans` (`divisor` the column count) of a column-major
/// matrix with `rows` rows: each row's long double total, added column by column, divided by
/// `divisor` in long double and rounded once to double into `out`. Returns which rows were
/// written; a row holding an infinite or NaN value is left for the caller, whose `na.rm`
/// decides it.
pub fn finite_row_means(values: &[f64], rows: usize, divisor: usize, out: &mut [f64]) -> Vec<bool> {
    let rows = rows.min(out.len());
    if rows == 0 {
        return Vec::new();
    }
    #[cfg(all(target_arch = "x86_64", not(windows)))]
    {
        let columns = values.len() / rows;
        let blocked = rows - rows % x87::BLOCK;
        let mut totals = vec![[0u8; 16]; rows];
        for (block, totals) in totals[..blocked]
            .as_chunks_mut::<{ x87::BLOCK }>()
            .0
            .iter_mut()
            .enumerate()
        {
            x87::block_row_sums(values, rows, columns, block * x87::BLOCK, totals);
        }
        for column in values.chunks_exact(rows) {
            x87::add_to_each(&mut totals[blocked..], &column[blocked..]);
        }
        x87::divide_each(&totals, divisor as u64, &mut out[..rows]);
        totals
            .iter()
            .map(|total| u16::from_le_bytes([total[8], total[9]]) & 0x7fff != 0x7fff)
            .collect()
    }
    #[cfg(not(all(target_arch = "x86_64", not(windows))))]
    {
        let mut totals = vec![LongDouble::ZERO; rows];
        for column in values.chunks_exact(rows) {
            for (total, &value) in totals.iter_mut().zip(column) {
                *total += value;
            }
        }
        totals
            .into_iter()
            .zip(out.iter_mut())
            .map(|(total, out)| {
                *out = if divisor == 1 {
                    total.to_f64()
                } else {
                    (total / divisor).to_f64()
                };
                total.finite().is_some()
            })
            .collect()
    }
}

/// GNU R's `colSums` (`divisor` 1) or `colMeans` (`divisor` the row count) of a column-major
/// matrix with `rows` rows: each column's long double total, divided by `divisor` in long double
/// and rounded once to double into `out`. Returns which columns were written; a column holding
/// an infinite or NaN value is left for the caller, whose `na.rm` decides it.
pub fn finite_column_means(
    values: &[f64],
    rows: usize,
    divisor: usize,
    out: &mut [f64],
) -> Vec<bool> {
    if rows == 0 {
        return vec![false; out.len()];
    }
    #[cfg(all(target_arch = "x86_64", not(windows)))]
    {
        let columns = (values.len() / rows).min(out.len());
        let mut totals = vec![[0u8; 16]; columns];
        x87::column_sums(&values[..rows * columns], rows, &mut totals);
        x87::divide_each(&totals, divisor as u64, &mut out[..columns]);
        let mut done: Vec<bool> = totals
            .iter()
            .map(|total| u16::from_le_bytes([total[8], total[9]]) & 0x7fff != 0x7fff)
            .collect();
        done.resize(out.len(), false);
        done
    }
    #[cfg(not(all(target_arch = "x86_64", not(windows))))]
    {
        let mut done = vec![false; out.len()];
        for ((column, out), done) in values.chunks_exact(rows).zip(out.iter_mut()).zip(&mut done) {
            let total = add_all(LongDouble::ZERO, column);
            *out = if divisor == 1 {
                total.to_f64()
            } else {
                (total / divisor).to_f64()
            };
            *done = total.finite().is_some();
        }
        done
    }
}

/// `a %% b`, bit for bit as GNU R computes it (`myfmod` in its `arithmetic.c`, built with an
/// x87 `long double`): the remainder is corrected in extended precision, so `1e17 %% 7` is the
/// exact 5 rather than the 0 a double computation gives.
pub fn real_modulo(a: f64, b: f64) -> f64 {
    // GNU R tests for a zero divisor first, so `NA %% 0` is `NaN`.
    if b == 0.0 {
        return f64::NAN;
    }
    if let Some((remainder, _)) = whole_division(a, b) {
        return remainder as f64;
    }
    if a.is_nan() || b.is_nan() {
        return extended_nan(a, b);
    }
    // The extended-precision steps subtract two infinities of one sign, which gives the x87
    // default NaN, whose sign bit is set.
    if a.is_infinite() {
        return f64::from_bits(0xFFF8_0000_0000_0000);
    }
    // A divisor so large that `a / b` carries no precision: the result follows from the signs.
    if b.abs() > EXTENDED_PRECISION_LIMIT && a.abs() <= b.abs() {
        return if a.abs() == b.abs() {
            0.0
        } else if (a < 0.0 && b > 0.0) || (a > 0.0 && b < 0.0) {
            a + b
        } else {
            a
        };
    }
    let divisor = LongDouble::from(b);
    let rough = LongDouble::from(a) - LongDouble::from((a / b).floor()) * divisor;
    (rough - (rough / divisor).floor() * divisor).to_f64()
}

/// `a %/% b`, bit for bit as GNU R computes it (`myfloor`), and consistent with
/// [`real_modulo`]: `a == (a %/% b) * b + a %% b` up to rounding.
pub fn real_integer_divide(a: f64, b: f64) -> f64 {
    if let Some((_, quotient)) = whole_division(a, b) {
        return quotient as f64;
    }
    // A NaN operand, a zero divisor and a quotient too large to have a fractional part all
    // pass the division through, a NaN with the payload the division gives it.
    let quotient = a / b;
    if b == 0.0 || quotient.abs() > EXTENDED_PRECISION_LIMIT || !quotient.is_finite() {
        return quotient;
    }
    // A quotient below one floors to 0 or -1 by its sign alone. One that underflowed to zero
    // has lost its sign, so the operands' signs decide.
    if quotient.abs() < 1.0 {
        let negative = quotient < 0.0 || (a < 0.0 && b > 0.0) || (a > 0.0 && b < 0.0);
        return if negative { -1.0 } else { 0.0 };
    }
    let whole = LongDouble::from(quotient.floor());
    let divisor = LongDouble::from(b);
    let rough = LongDouble::from(a) - whole * divisor;
    (whole + (rough / divisor).floor()).to_f64()
}

/// 2^63, the reciprocal of the x87 `long double` epsilon: above it a quotient has no
/// fractional part even in extended precision, and GNU R stops correcting.
const EXTENDED_PRECISION_LIMIT: f64 = 9_223_372_036_854_775_808.0;

/// The remainder and quotient of `a` by `b` for whole numbers below 2^53 in magnitude and a
/// non-zero `b`, where 64-bit integer division is exact and agrees with the extended-precision
/// model, so the common case (counts, dates and times in seconds) skips that model and the
/// bit-by-bit software `fmod` behind `%` on doubles. The remainder takes the divisor's sign.
/// A zero remainder or quotient is the integer zero, so it converts to `+0.0` whatever the
/// operands' signs, as in GNU R: `-6 %% 3` is the difference of two equal products there, and
/// `0 %/% -3` is the constant zero of a quotient below one.
#[inline]
fn whole_division(a: f64, b: f64) -> Option<(i64, i64)> {
    const LIMIT: u64 = 1 << 53;
    // The cast saturates and maps NaN to zero, so comparing back rejects every operand that is
    // not a whole number an `i64` holds, without a call of `trunc`.
    let (dividend, divisor) = (a as i64, b as i64);
    if dividend as f64 != a
        || divisor as f64 != b
        || divisor == 0
        || dividend.unsigned_abs() >= LIMIT
        || divisor.unsigned_abs() >= LIMIT
    {
        return None;
    }
    let truncated = dividend % divisor;
    let remainder = if truncated != 0 && (truncated ^ divisor) < 0 {
        truncated + divisor
    } else {
        truncated
    };
    Some((remainder, (dividend - remainder) / divisor))
}

/// The NaN an x87 operation on `a` and `b` returns when at least one of them is a NaN, which
/// is what `%%` propagates in GNU R: the NaN operand, quieted, and of two NaNs the one with
/// the larger payload, the positive one when the payloads are equal. `NA` is a NaN with a
/// payload, so it wins over a plain `NaN` on either side.
fn extended_nan(a: f64, b: f64) -> f64 {
    const QUIET: u64 = 1 << 51;
    const PAYLOAD: u64 = (1 << 52) - 1;
    let (left, right) = (a.to_bits() | QUIET, b.to_bits() | QUIET);
    let chosen = if !b.is_nan() {
        left
    } else if !a.is_nan() {
        right
    } else {
        match (left & PAYLOAD).cmp(&(right & PAYLOAD)) {
            std::cmp::Ordering::Greater => left,
            std::cmp::Ordering::Less => right,
            std::cmp::Ordering::Equal => left.min(right),
        }
    };
    f64::from_bits(chosen)
}

/// Whether `a %% b` has lost all accuracy, as R warns when the quotient is too large for the
/// remainder to mean anything. The interpreter raises the warning; a table column, which has
/// no call to warn from, returns the same value silently.
pub fn modulus_loses_accuracy(a: f64, b: f64) -> bool {
    let quotient = a / b;
    quotient.is_finite() && quotient.abs() > EXTENDED_PRECISION_LIMIT
}

/// What `strtod` does with a number whose digits exceed the 53 bits a double holds exactly.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Exactness {
    Allow,
    Warn,
    Refuse,
}

/// The number `strtod` read: its value, the bytes it spans (0 when the text starts with no
/// number, and the value is then `NA`), and whether `Exactness::Warn` met digits a double
/// cannot hold.
#[derive(Clone, Copy, Debug)]
pub struct Number {
    pub value: f64,
    pub length: usize,
    pub accuracy_lost: bool,
}

/// GNU R's `R_strtod5`, bit for bit: the number at the start of `text` after C white space,
/// with `decimal` as the decimal point and, under `accept_na`, `NA` as the missing value.
///
/// The digits accumulate in a `long double` that is then scaled by a power of ten or two and
/// rounded to double, so about one decimal text in five thousand reads one unit in the last
/// place away from the correctly rounded double, and every reader of numbers in GNU R (the
/// parser, `as.numeric`, `scan`, `type.convert`) agrees on it.
pub fn strtod(text: &[u8], decimal: u8, accept_na: bool, exactness: Exactness) -> Number {
    let at = |position: usize| text.get(position).copied().unwrap_or(0);
    let mut position = 0;
    while matches!(at(position), b' ' | b'\t'..=b'\r') {
        position += 1;
    }
    let found = |value: f64, length: usize| Number {
        value,
        length,
        accuracy_lost: false,
    };
    if accept_na && text[position..].starts_with(b"NA") {
        return found(heap::object::NA_REAL, position + 2);
    }
    let negative = at(position) == b'-';
    if negative || at(position) == b'+' {
        position += 1;
    }
    let signed = |value: f64| if negative { -value } else { value };
    let rest = &text[position..];
    if matches!(rest.first(), Some(b'n' | b'N' | b'i' | b'I')) {
        for (word, value) in [
            (&b"nan"[..], f64::NAN),
            (b"infinity", f64::INFINITY),
            (b"inf", f64::INFINITY),
        ] {
            if rest.len() >= word.len() && rest[..word.len()].eq_ignore_ascii_case(word) {
                return found(signed(value), position + word.len());
            }
        }
    }
    let not_a_number = found(signed(heap::object::NA_REAL), 0);
    let largest_exact = || LongDouble::from(9_007_199_254_740_991.0);
    let mut accuracy_lost = false;
    let mut exponent: i32 = 0;

    if rest.len() > 2 && rest[0] == b'0' && matches!(rest[1], b'x' | b'X') {
        position += 2;
        let mut digits = Digits::default();
        let mut fraction_bits: i32 = -1;
        loop {
            if let Some(digit) = (at(position) as char).to_digit(16) {
                digits.push(16, u64::from(digit));
                if fraction_bits >= 0 {
                    fraction_bits += 4;
                }
            } else if at(position) == decimal {
                fraction_bits = 0;
            } else {
                break;
            }
            position += 1;
        }
        let mut total = digits.total();
        if exactness != Exactness::Allow && total > largest_exact() {
            if exactness == Exactness::Refuse {
                return not_a_number;
            }
            accuracy_lost = true;
        }
        if matches!(at(position), b'p' | b'P') {
            let Some(power) = exponent_digits(text, &mut position) else {
                return not_a_number;
            };
            exponent += power;
        }
        if total != LongDouble::ZERO {
            if fraction_bits > 0 {
                if exponent - fraction_bits < -122 {
                    total = total / power_of_two(fraction_bits as u32);
                } else {
                    exponent -= fraction_bits;
                }
            }
            total = if exponent < 0 {
                total / power_of_two(exponent.unsigned_abs())
            } else {
                total * power_of_two(exponent as u32)
            };
        }
        return Number {
            value: signed(total.to_f64()),
            length: position,
            accuracy_lost,
        };
    }

    let mut digits = Digits::default();
    let mut count: i32 = 0;
    while at(position).is_ascii_digit() {
        digits.push(10, u64::from(at(position) - b'0'));
        count += 1;
        position += 1;
    }
    if at(position) == decimal {
        position += 1;
        while at(position).is_ascii_digit() {
            digits.push(10, u64::from(at(position) - b'0'));
            count += 1;
            exponent -= 1;
            position += 1;
        }
    }
    if count == 0 {
        return not_a_number;
    }
    if exactness != Exactness::Allow && digits.total() > largest_exact() {
        if exactness == Exactness::Refuse {
            return not_a_number;
        }
        accuracy_lost = true;
    }
    if matches!(at(position), b'e' | b'E') {
        let Some(power) = exponent_digits(text, &mut position) else {
            return not_a_number;
        };
        exponent += power;
    }
    if digits.rounded.is_none()
        && let Some(value) = scale_exactly(digits.exact, exponent)
    {
        return Number {
            value: signed(value),
            length: position,
            accuracy_lost,
        };
    }
    let mut total = digits.total();
    let ten = LongDouble::from(10.0);
    // Dividing first keeps a long run of digits with a large negative exponent from
    // underflowing in the scale factor.
    if exponent + count < -300 {
        for _ in 0..count {
            total = total / ten;
        }
        exponent += count;
    }
    if exponent < -307 {
        let (mut factor, mut power, mut remaining) =
            (LongDouble::from(1.0), ten, exponent.unsigned_abs());
        while remaining != 0 {
            if remaining & 1 == 1 {
                factor = factor / power;
            }
            remaining >>= 1;
            power = power * power;
        }
        total = total * factor;
    } else if exponent < 0 {
        total = total / power_of_ten(exponent.unsigned_abs());
    } else if total != LongDouble::ZERO {
        total = total * power_of_ten(exponent as u32);
    }
    let value = if total > LongDouble::from(f64::MAX) {
        f64::INFINITY
    } else {
        total.to_f64()
    };
    Number {
        value: signed(value),
        length: position,
        accuracy_lost,
    }
}

/// `digits * 10^exponent` as the long-double scaling in `strtod` gives it, computed in integer
/// arithmetic: `None` outside the exponents where that scaling is one rounded operation.
///
/// For these exponents `10^|exponent|` is exact in a 64-bit significand, so the scaling rounds
/// the exact product or quotient once to 64 bits, and `significand_to_f64` then rounds that to
/// double, which is the double rounding GNU R's reader does.
fn scale_exactly(digits: u64, exponent: i32) -> Option<f64> {
    if digits == 0 {
        return Some(0.0);
    }
    if (-22..0).contains(&exponent) && digits < 1 << 53 {
        // Both operands are exact doubles, so the quotient is the correctly rounded one. The
        // long double rounds to it too unless the exact quotient lies near the midpoint between
        // it and a neighbor, which the exact remainder `quotient * power - digits` tells.
        let power = POWERS_OF_TEN_F64[exponent.unsigned_abs() as usize];
        let numerator = digits as f64;
        let quotient = numerator / power;
        let (product, error) = two_product(quotient, power);
        let remainder = (product - numerator) + error;
        let bits = quotient.to_bits();
        let unit = f64::from_bits(bits & 0x7ff0_0000_0000_0000) * f64::EPSILON;
        if bits & 0x000f_ffff_ffff_ffff != 0 && remainder.abs() < 0.49 * unit * power {
            return Some(quotient);
        }
    }
    // The exact value lies in [wide, wide + 1) * 2^binary, strictly inside when `inexact`.
    let (wide, inexact, binary) = match exponent {
        0..=19 => (
            u128::from(digits) * POWERS_OF_TEN[exponent.unsigned_abs() as usize],
            false,
            0,
        ),
        -18..=-1 => {
            let divisor = POWERS_OF_TEN[exponent.unsigned_abs() as usize];
            // At least 64 places, so the quotient keeps more than 64 bits for rounding.
            let shift = u128::from(digits).leading_zeros();
            let numerator = u128::from(digits) << shift;
            (
                numerator / divisor,
                numerator % divisor != 0,
                -(shift as i32),
            )
        }
        _ => return None,
    };
    let bits = 128 - wide.leading_zeros();
    let (significand, exponent) = if bits <= 64 {
        ((wide << (64 - bits)) as u64, binary - (64 - bits) as i32)
    } else {
        let dropped = bits - 64;
        let kept = wide >> dropped;
        let rest = wide & ((1 << dropped) - 1);
        let half = 1u128 << (dropped - 1);
        let up = rest > half || (rest == half && (inexact || kept & 1 == 1));
        let kept = kept + u128::from(up);
        if kept >> 64 != 0 {
            (1u64 << 63, binary + dropped as i32 + 1)
        } else {
            (kept as u64, binary + dropped as i32)
        }
    };
    Some(significand_to_f64(significand, exponent))
}

/// `a * b` as an unevaluated sum `product + error`, exactly, by Dekker's splitting, which
/// needs no fused multiply-add.
fn two_product(a: f64, b: f64) -> (f64, f64) {
    let split = |value: f64| {
        let scaled = 134_217_729.0 * value;
        let high = scaled - (scaled - value);
        (high, value - high)
    };
    let product = a * b;
    let ((a_high, a_low), (b_high, b_low)) = (split(a), split(b));
    let error = ((a_high * b_high - product) + a_high * b_low + a_low * b_high) + a_low * b_low;
    (product, error)
}

const POWERS_OF_TEN_F64: [f64; 23] = [
    1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15, 1e16,
    1e17, 1e18, 1e19, 1e20, 1e21, 1e22,
];

const POWERS_OF_TEN: [u128; 20] = {
    let mut powers = [1u128; 20];
    let mut index = 1;
    while index < 20 {
        powers[index] = powers[index - 1] * 10;
        index += 1;
    }
    powers
};

/// The digits read so far as `base * total + digit` leaves them in a `long double`: an exact
/// integer while it fits the 64-bit significand, rounded after each step beyond that.
#[derive(Default)]
struct Digits {
    exact: u64,
    rounded: Option<LongDouble>,
}

impl Digits {
    fn push(&mut self, base: u64, digit: u64) {
        let wide = match self.rounded {
            Some(total) => total,
            None => {
                if let Some(exact) = self
                    .exact
                    .checked_mul(base)
                    .and_then(|scaled| scaled.checked_add(digit))
                {
                    self.exact = exact;
                    return;
                }
                LongDouble::from_u64(self.exact)
            }
        };
        self.rounded = Some(wide * LongDouble::from_u64(base) + LongDouble::from_u64(digit));
    }

    fn total(&self) -> LongDouble {
        self.rounded
            .unwrap_or_else(|| LongDouble::from_u64(self.exact))
    }
}

/// The exponent after the `e` or `p` at `position`: an optional sign and at least one digit,
/// capped where GNU R caps it. `None` when no digit follows.
fn exponent_digits(text: &[u8], position: &mut usize) -> Option<i32> {
    let at = |position: usize| text.get(position).copied().unwrap_or(0);
    *position += 1;
    let negative = at(*position) == b'-';
    if negative || at(*position) == b'+' {
        *position += 1;
    }
    let start = *position;
    let mut value: i32 = 0;
    while at(*position).is_ascii_digit() {
        if value < 9999 {
            value = value * 10 + i32::from(at(*position) - b'0');
        }
        *position += 1;
    }
    (*position > start).then_some(if negative { -value } else { value })
}

/// `10^power`, multiplied up from repeated squares in GNU R's order.
fn power_of_ten(mut power: u32) -> LongDouble {
    let (mut factor, mut square) = (LongDouble::from(1.0), LongDouble::from(10.0));
    while power != 0 {
        if power & 1 == 1 {
            factor = factor * square;
        }
        power >>= 1;
        square = square * square;
    }
    factor
}

/// `2^power` as GNU R's hexadecimal reader builds it: the repeated squares are doubles, so
/// they overflow to infinity from `2^1024`, and a text such as `0x1p-1074` reads as zero.
fn power_of_two(mut power: u32) -> LongDouble {
    let (mut factor, mut square) = (LongDouble::from(1.0), 2.0f64);
    while power != 0 {
        if power & 1 == 1 {
            factor = factor * LongDouble::from(square);
        }
        power >>= 1;
        square *= square;
    }
    factor
}

impl LongDouble {
    /// The value when it is finite before any rounding to double, so that a finite total too
    /// large for a double still counts, as it does in x87 registers. A sum of doubles never
    /// overflows the extended exponent range, so a total is finite exactly when every term
    /// is, which lets a caller test once after a kernel instead of once per term.
    pub fn finite(self) -> Option<LongDouble> {
        matches!(self.0, Repr::Finite { .. }).then_some(self)
    }

    /// From an integer, exactly when it fits 64 significand bits, as an x87 `fild` loads it.
    pub fn from_i64(value: i64) -> LongDouble {
        let LongDouble(magnitude) = LongDouble::from_u64(value.unsigned_abs());
        match magnitude {
            Repr::Finite {
                significand,
                exponent,
                ..
            } => LongDouble(Repr::Finite {
                negative: value < 0 && significand != 0,
                significand,
                exponent,
            }),
            special => LongDouble(special),
        }
    }

    /// From an unsigned integer, exactly.
    pub fn from_u64(value: u64) -> LongDouble {
        if value == 0 {
            return LongDouble::ZERO;
        }
        let shift = value.leading_zeros();
        LongDouble(Repr::Finite {
            negative: false,
            significand: value << shift,
            exponent: -(shift as i32),
        })
    }
}

/// The x87 extended format's bytes: the 64-bit significand with its explicit integer bit, then
/// the sign and a 15-bit exponent biased by 16383. `None` when the exponent leaves its range,
/// which only products and quotients of extreme values reach.
#[cfg(all(target_arch = "x86_64", not(windows)))]
fn to_x87(value: LongDouble) -> Option<[u8; 10]> {
    let (negative, significand, biased) = match value.0 {
        Repr::Special(special) => {
            let bits = special.to_bits();
            let negative = bits >> 63 == 1;
            // An infinity has only the integer bit; a NaN keeps its payload below it.
            let payload = (bits & ((1 << 52) - 1)) << 11;
            (negative, (1 << 63) | payload, 0x7fff)
        }
        Repr::Finite {
            negative,
            significand: 0,
            ..
        } => (negative, 0, 0),
        Repr::Finite {
            negative,
            significand,
            exponent,
        } => {
            let biased = exponent + 63 + 16383;
            if !(1..0x7fff).contains(&biased) {
                return None;
            }
            (negative, significand, biased as u16)
        }
    };
    let mut bytes = [0u8; 10];
    bytes[..8].copy_from_slice(&significand.to_le_bytes());
    let top = biased | if negative { 0x8000 } else { 0 };
    bytes[8..].copy_from_slice(&top.to_le_bytes());
    Some(bytes)
}

#[cfg(all(target_arch = "x86_64", not(windows)))]
fn from_x87(bytes: [u8; 10]) -> LongDouble {
    let mut low = [0u8; 8];
    low.copy_from_slice(&bytes[..8]);
    let significand = u64::from_le_bytes(low);
    let top = u16::from_le_bytes([bytes[8], bytes[9]]);
    let negative = top & 0x8000 != 0;
    let biased = i32::from(top & 0x7fff);
    if biased == 0x7fff {
        let fraction = (significand << 1) >> 12;
        let magnitude = if fraction == 0 {
            f64::INFINITY
        } else {
            f64::from_bits((0x7ff << 52) | fraction | (1 << 51))
        };
        return LongDouble(Repr::Special(if negative { -magnitude } else { magnitude }));
    }
    if significand == 0 {
        return LongDouble(Repr::Finite {
            negative,
            significand: 0,
            exponent: 0,
        });
    }
    // A denormal's exponent field is 0 but means the same scale as 1.
    let shift = significand.leading_zeros();
    LongDouble(Repr::Finite {
        negative,
        significand: significand << shift,
        exponent: biased.max(1) - 16383 - 63 - shift as i32,
    })
}

/// The loops that need speed run on the x87 unit itself, which rounds exactly like the model:
/// System V leaves its precision control at the full 64-bit significand. The Windows x64 CRT
/// sets it to 53 bits, so Windows keeps the software model.
#[cfg(all(target_arch = "x86_64", not(windows)))]
mod x87 {
    use std::arch::asm;

    pub fn add_all(total: [u8; 10], values: &[f64]) -> [u8; 10] {
        let mut totals = [[0u8; 16]];
        totals[0][..10].copy_from_slice(&total);
        column_sums(values, values.len(), &mut totals);
        let mut total = [0u8; 10];
        total.copy_from_slice(&totals[0][..10]);
        total
    }

    /// The product and how many values are left unread, from the NaN that stopped it on.
    pub fn multiply_all(mut total: [u8; 10], values: &[f64]) -> ([u8; 10], usize) {
        let unread: usize;
        // SAFETY: as in `add_all_numbers`; the loop stops at a NaN before the x87 unit sees it.
        unsafe {
            asm!(
                "fld tbyte ptr [{total}]",
                "test {count}, {count}",
                "jz 3f",
                "2:",
                "movsd {value}, qword ptr [{data}]",
                "ucomisd {value}, {value}",
                "jp 3f",
                "fmul qword ptr [{data}]",
                "add {data}, 8",
                "dec {count}",
                "jnz 2b",
                "3:",
                "fstp tbyte ptr [{total}]",
                total = in(reg) total.as_mut_ptr(),
                data = inout(reg) values.as_ptr() => _,
                count = inout(reg) values.len() => unread,
                value = out(xmm_reg) _,
                out("st(0)") _, out("st(1)") _, out("st(2)") _, out("st(3)") _,
                out("st(4)") _, out("st(5)") _, out("st(6)") _, out("st(7)") _,
                options(nostack),
            );
        }
        (total, unread)
    }

    pub fn multiply_all_numbers(mut total: [u8; 10], values: &[f64]) -> [u8; 10] {
        // SAFETY: as in `add_all_numbers`.
        unsafe {
            asm!(
                "fld tbyte ptr [{total}]",
                "test {count}, {count}",
                "jz 3f",
                "2:",
                "movsd {value}, qword ptr [{data}]",
                "ucomisd {value}, {value}",
                "jp 4f",
                "fmul qword ptr [{data}]",
                "4:",
                "add {data}, 8",
                "dec {count}",
                "jnz 2b",
                "3:",
                "fstp tbyte ptr [{total}]",
                total = in(reg) total.as_mut_ptr(),
                data = inout(reg) values.as_ptr() => _,
                count = inout(reg) values.len() => _,
                value = out(xmm_reg) _,
                out("st(0)") _, out("st(1)") _, out("st(2)") _, out("st(3)") _,
                out("st(4)") _, out("st(5)") _, out("st(6)") _, out("st(7)") _,
                options(nostack),
            );
        }
        total
    }

    pub fn add_all_numbers(mut total: [u8; 10], values: &[f64]) -> [u8; 10] {
        // SAFETY: the loop reads `values.len()` doubles and writes `total` back; the x87 stack starts
        // empty under the ABI and is left empty. A NaN compares unordered with itself, so `jp`
        // skips it before the x87 unit sees it.
        unsafe {
            asm!(
                "fld tbyte ptr [{total}]",
                "test {count}, {count}",
                "jz 3f",
                "2:",
                "movsd {value}, qword ptr [{data}]",
                "ucomisd {value}, {value}",
                "jp 4f",
                "fadd qword ptr [{data}]",
                "4:",
                "add {data}, 8",
                "dec {count}",
                "jnz 2b",
                "3:",
                "fstp tbyte ptr [{total}]",
                total = in(reg) total.as_mut_ptr(),
                data = inout(reg) values.as_ptr() => _,
                count = inout(reg) values.len() => _,
                value = out(xmm_reg) _,
                out("st(0)") _, out("st(1)") _, out("st(2)") _, out("st(3)") _,
                out("st(4)") _, out("st(5)") _, out("st(6)") _, out("st(7)") _,
                options(nostack),
            );
        }
        total
    }

    pub fn add_products(
        mut total: [u8; 10],
        x: &[f64],
        y: &[f64],
        x_offset: [u8; 10],
        y_offset: [u8; 10],
    ) -> [u8; 10] {
        // SAFETY: reads `x.len()` doubles from `x` and from `y`, which the caller checked is as
        // long; the x87 stack starts empty under the ABI and is left empty.
        unsafe {
            asm!(
                "fld tbyte ptr [{y_offset}]",
                "fld tbyte ptr [{x_offset}]",
                "fld tbyte ptr [{total}]",
                "test {count}, {count}",
                "jz 3f",
                "2:",
                "fld qword ptr [{x}]",
                "fsub st(0), st(2)",
                "fld qword ptr [{y}]",
                "fsub st(0), st(4)",
                "fmulp st(1), st(0)",
                "faddp st(1), st(0)",
                "add {x}, 8",
                "add {y}, 8",
                "dec {count}",
                "jnz 2b",
                "3:",
                "fstp tbyte ptr [{total}]",
                "fstp st(0)",
                "fstp st(0)",
                total = in(reg) total.as_mut_ptr(),
                x_offset = in(reg) x_offset.as_ptr(),
                y_offset = in(reg) y_offset.as_ptr(),
                x = inout(reg) x.as_ptr() => _,
                y = inout(reg) y.as_ptr() => _,
                count = inout(reg) x.len() => _,
                out("st(0)") _, out("st(1)") _, out("st(2)") _, out("st(3)") _,
                out("st(4)") _, out("st(5)") _, out("st(6)") _, out("st(7)") _,
                options(nostack),
            );
        }
        total
    }

    pub fn covariance(x: &[f64], x_offset: f64, y: &[f64], y_offset: f64, divisor: i64) -> f64 {
        let mut out = 0.0;
        let offsets = [x_offset, y_offset];
        // SAFETY: as in `covariances_by_four`, for one column of `y`.
        unsafe {
            asm!(
                "fldz",
                "test {count}, {count}",
                "jz 3f",
                "xor {index:e}, {index:e}",
                "2:",
                "fld qword ptr [{x} + {index} * 8]",
                "fsub qword ptr [{offsets}]",
                "fld qword ptr [{y} + {index} * 8]",
                "fsub qword ptr [{offsets} + 8]",
                "fmulp st(1), st(0)",
                "faddp st(1), st(0)",
                "inc {index}",
                "cmp {index}, {count}",
                "jne 2b",
                "3:",
                "fild qword ptr [{divisor}]",
                "fdivp st(1), st(0)",
                "fstp qword ptr [{out}]",
                out = in(reg) &mut out,
                offsets = in(reg) offsets.as_ptr(),
                divisor = in(reg) &divisor,
                x = in(reg) x.as_ptr(),
                y = in(reg) y.as_ptr(),
                count = in(reg) x.len(),
                index = out(reg) _,
                out("st(0)") _, out("st(1)") _, out("st(2)") _, out("st(3)") _,
                out("st(4)") _, out("st(5)") _, out("st(6)") _, out("st(7)") _,
                options(nostack),
            );
        }
        out
    }

    pub fn covariances_by_four(
        x: &[f64],
        x_offset: f64,
        y: [&[f64]; 4],
        y_offsets: [f64; 4],
        divisor: i64,
    ) -> [f64; 4] {
        let mut out = [0.0; 4];
        let offsets = [
            x_offset,
            y_offsets[0],
            y_offsets[1],
            y_offsets[2],
            y_offsets[3],
        ];
        // SAFETY: reads `x.len()` doubles from `x` and from each `y` column, which the caller
        // checked are as long; the stack holds the four sums and two temporaries, and is left
        // empty. The subtractions take the double offsets from memory, which extends them
        // exactly, as loading them onto the stack would.
        unsafe {
            asm!(
                "fldz",
                "fldz",
                "fldz",
                "fldz",
                "test {count}, {count}",
                "jz 3f",
                "xor {index:e}, {index:e}",
                "2:",
                "fld qword ptr [{x} + {index} * 8]",
                "fsub qword ptr [{offsets}]",
                "fld qword ptr [{y0} + {index} * 8]",
                "fsub qword ptr [{offsets} + 8]",
                "fmul st(0), st(1)",
                "faddp st(5), st(0)",
                "fld qword ptr [{y1} + {index} * 8]",
                "fsub qword ptr [{offsets} + 16]",
                "fmul st(0), st(1)",
                "faddp st(4), st(0)",
                "fld qword ptr [{y2} + {index} * 8]",
                "fsub qword ptr [{offsets} + 24]",
                "fmul st(0), st(1)",
                "faddp st(3), st(0)",
                "fld qword ptr [{y3} + {index} * 8]",
                "fsub qword ptr [{offsets} + 32]",
                "fmul st(0), st(1)",
                "faddp st(2), st(0)",
                "fstp st(0)",
                "inc {index}",
                "cmp {index}, {count}",
                "jne 2b",
                "3:",
                "fild qword ptr [{divisor}]",
                "fdiv st(1), st(0)",
                "fdiv st(2), st(0)",
                "fdiv st(3), st(0)",
                "fdivp st(4), st(0)",
                "fstp qword ptr [{out} + 24]",
                "fstp qword ptr [{out} + 16]",
                "fstp qword ptr [{out} + 8]",
                "fstp qword ptr [{out}]",
                out = in(reg) out.as_mut_ptr(),
                offsets = in(reg) offsets.as_ptr(),
                divisor = in(reg) &divisor,
                x = in(reg) x.as_ptr(),
                y0 = in(reg) y[0].as_ptr(),
                y1 = in(reg) y[1].as_ptr(),
                y2 = in(reg) y[2].as_ptr(),
                y3 = in(reg) y[3].as_ptr(),
                count = in(reg) x.len(),
                index = out(reg) _,
                out("st(0)") _, out("st(1)") _, out("st(2)") _, out("st(3)") _,
                out("st(4)") _, out("st(5)") _, out("st(6)") _, out("st(7)") _,
                options(nostack),
            );
        }
        out
    }

    pub fn add_differences(mut total: [u8; 10], values: &[f64], offset: [u8; 10]) -> [u8; 10] {
        // SAFETY: the loop reads `values.len()` doubles and writes `total` back; the x87 stack starts
        // empty under the ABI and is left empty; `offset` is only read.
        unsafe {
            asm!(
                "fld tbyte ptr [{offset}]",
                "fld tbyte ptr [{total}]",
                "test {count}, {count}",
                "jz 3f",
                "2:",
                "fld qword ptr [{data}]",
                "fsub st(0), st(2)",
                "faddp st(1), st(0)",
                "add {data}, 8",
                "dec {count}",
                "jnz 2b",
                "3:",
                "fstp tbyte ptr [{total}]",
                "fstp st(0)",
                total = in(reg) total.as_mut_ptr(),
                offset = in(reg) offset.as_ptr(),
                data = inout(reg) values.as_ptr() => _,
                count = inout(reg) values.len() => _,
                out("st(0)") _, out("st(1)") _, out("st(2)") _, out("st(3)") _,
                out("st(4)") _, out("st(5)") _, out("st(6)") _, out("st(7)") _,
                options(nostack),
            );
        }
        total
    }

    /// `out[i]` is the running total of `values[..=i]`, stored as a double without leaving the
    /// register, up to the first NaN or NA in `values`; returns its position, or the length.
    /// The NaN test reads the loaded value off the total's dependency chain, so it costs no
    /// latency, and the caller needs no pass of its own over the values to find it.
    /// `out` must be as long as `values`.
    pub(super) fn running_sums(values: &[f64], out: &mut [f64]) -> usize {
        assert_eq!(
            values.len(),
            out.len(),
            "running sums need an output per value"
        );
        let remaining: usize;
        // SAFETY: reads and writes at most `values.len()` doubles; the stack is left empty.
        unsafe {
            asm!(
                "fldz",
                "test {count}, {count}",
                "jz 3f",
                "2:",
                "fld qword ptr [{data}]",
                "fucomi st(0), st(0)",
                "jp 4f",
                "faddp st(1), st(0)",
                "fst qword ptr [{out}]",
                "add {data}, 8",
                "add {out}, 8",
                "dec {count}",
                "jnz 2b",
                "jmp 3f",
                "4:",
                "fstp st(0)",
                "3:",
                "fstp st(0)",
                data = inout(reg) values.as_ptr() => _,
                out = inout(reg) out.as_mut_ptr() => _,
                count = inout(reg) values.len() => remaining,
                out("st(0)") _, out("st(1)") _, out("st(2)") _, out("st(3)") _,
                out("st(4)") _, out("st(5)") _, out("st(6)") _, out("st(7)") _,
                options(nostack),
            );
        }
        values.len() - remaining
    }

    /// `out[i]` is the running product of `values[..=i]`, stored as a double without leaving the
    /// register, up to the first NaN or NA in `values`; returns its position, or the length.
    /// The NaN test reads the loaded value off the product's dependency chain, so it costs no
    /// latency, and the caller needs no pass of its own over the values to find it.
    /// `out` must be as long as `values`.
    pub(super) fn running_products(values: &[f64], out: &mut [f64]) -> usize {
        assert_eq!(
            values.len(),
            out.len(),
            "running products need an output per value"
        );
        let remaining: usize;
        // SAFETY: reads and writes at most `values.len()` doubles; the stack is left empty.
        unsafe {
            asm!(
                "fld1",
                "test {count}, {count}",
                "jz 3f",
                "2:",
                "fld qword ptr [{data}]",
                "fucomi st(0), st(0)",
                "jp 4f",
                "fmulp st(1), st(0)",
                "fst qword ptr [{out}]",
                "add {data}, 8",
                "add {out}, 8",
                "dec {count}",
                "jnz 2b",
                "jmp 3f",
                "4:",
                "fstp st(0)",
                "3:",
                "fstp st(0)",
                data = inout(reg) values.as_ptr() => _,
                out = inout(reg) out.as_mut_ptr() => _,
                count = inout(reg) values.len() => remaining,
                out("st(0)") _, out("st(1)") _, out("st(2)") _, out("st(3)") _,
                out("st(4)") _, out("st(5)") _, out("st(6)") _, out("st(7)") _,
                options(nostack),
            );
        }
        values.len() - remaining
    }

    /// The rows `block_row_sums` keeps in registers at once: seven totals and one loaded term
    /// fill the eight-register stack.
    pub(super) const BLOCK: usize = 7;

    /// The totals of rows `first..first + BLOCK` of a column-major `rows` by `columns` matrix,
    /// each added column by column, written to `out`. The seven independent totals keep the
    /// adder busy where a single running total would wait on each addition.
    pub(super) fn block_row_sums(
        values: &[f64],
        rows: usize,
        columns: usize,
        first: usize,
        out: &mut [[u8; 16]],
    ) {
        assert!(out.len() == BLOCK && first + BLOCK <= rows && rows * columns <= values.len());
        // SAFETY: the asserts keep every read `first + row + column * rows` inside `values` and
        // the seven ten-byte stores inside `out`.
        unsafe {
            asm!(
                "fldz", "fldz", "fldz", "fldz", "fldz", "fldz", "fldz",
                "test {count}, {count}",
                "jz 3f",
                "2:",
                "fld qword ptr [{pointer} + 48]",
                "faddp st(7), st(0)",
                "fld qword ptr [{pointer} + 40]",
                "faddp st(6), st(0)",
                "fld qword ptr [{pointer} + 32]",
                "faddp st(5), st(0)",
                "fld qword ptr [{pointer} + 24]",
                "faddp st(4), st(0)",
                "fld qword ptr [{pointer} + 16]",
                "faddp st(3), st(0)",
                "fld qword ptr [{pointer} + 8]",
                "faddp st(2), st(0)",
                "fld qword ptr [{pointer}]",
                "faddp st(1), st(0)",
                "add {pointer}, {stride}",
                "dec {count}",
                "jnz 2b",
                "3:",
                "fstp tbyte ptr [{out}]",
                "fstp tbyte ptr [{out} + 16]",
                "fstp tbyte ptr [{out} + 32]",
                "fstp tbyte ptr [{out} + 48]",
                "fstp tbyte ptr [{out} + 64]",
                "fstp tbyte ptr [{out} + 80]",
                "fstp tbyte ptr [{out} + 96]",
                pointer = inout(reg) values.as_ptr().add(first) => _,
                stride = in(reg) rows * 8,
                count = inout(reg) columns => _,
                out = in(reg) out.as_mut_ptr(),
                out("st(0)") _, out("st(1)") _, out("st(2)") _, out("st(3)") _,
                out("st(4)") _, out("st(5)") _, out("st(6)") _, out("st(7)") _,
                options(nostack),
            );
        }
    }

    /// Adds each `rows`-long column of `values` to its extended total in `totals`, for as many
    /// whole columns as both hold. Each total is a chain of its own, so the processor overlaps a
    /// column's additions with the end of the previous column's.
    pub(super) fn column_sums(values: &[f64], rows: usize, totals: &mut [[u8; 16]]) {
        let columns = values
            .len()
            .checked_div(rows)
            .unwrap_or(0)
            .min(totals.len());
        // SAFETY: reads `rows * columns` doubles inside `values` and rewrites the first ten bytes
        // of `columns` totals.
        unsafe {
            asm!(
                "test {columns}, {columns}",
                "jz 4f",
                "2:",
                "fld tbyte ptr [{totals}]",
                "mov {count}, {rows}",
                "3:",
                "fadd qword ptr [{pointer}]",
                "add {pointer}, 8",
                "dec {count}",
                "jnz 3b",
                "fstp tbyte ptr [{totals}]",
                "add {totals}, 16",
                "dec {columns}",
                "jnz 2b",
                "4:",
                pointer = inout(reg) values.as_ptr() => _,
                totals = inout(reg) totals.as_mut_ptr() => _,
                columns = inout(reg) columns => _,
                rows = in(reg) rows,
                count = out(reg) _,
                out("st(0)") _, out("st(1)") _, out("st(2)") _, out("st(3)") _,
                out("st(4)") _, out("st(5)") _, out("st(6)") _, out("st(7)") _,
                options(nostack),
            );
        }
    }

    /// `out[i] = totals[i] / divisor`, divided in extended precision and rounded once to
    /// double, for the shorter of the two. A divisor of 1 only rounds.
    pub(super) fn divide_each(totals: &[[u8; 16]], divisor: u64, out: &mut [f64]) {
        let count = totals.len().min(out.len());
        let divisor = divisor.min(i64::MAX as u64);
        // SAFETY: reads `count` totals and writes `count` doubles.
        unsafe {
            asm!(
                "fild qword ptr [{divisor}]",
                "test {count}, {count}",
                "jz 3f",
                "cmp qword ptr [{divisor}], 1",
                "je 4f",
                "2:",
                "fld tbyte ptr [{totals}]",
                "fdiv st(0), st(1)",
                "fstp qword ptr [{out}]",
                "add {totals}, 16",
                "add {out}, 8",
                "dec {count}",
                "jnz 2b",
                "jmp 3f",
                "4:",
                "fld tbyte ptr [{totals}]",
                "fstp qword ptr [{out}]",
                "add {totals}, 16",
                "add {out}, 8",
                "dec {count}",
                "jnz 4b",
                "3:",
                "fstp st(0)",
                divisor = in(reg) &divisor,
                totals = inout(reg) totals.as_ptr() => _,
                out = inout(reg) out.as_mut_ptr() => _,
                count = inout(reg) count => _,
                out("st(0)") _, out("st(1)") _, out("st(2)") _, out("st(3)") _,
                out("st(4)") _, out("st(5)") _, out("st(6)") _, out("st(7)") _,
                options(nostack),
            );
        }
    }

    /// Adds `values[i]` to the extended total in `totals[i]`, for the shorter of the two.
    pub(super) fn add_to_each(totals: &mut [[u8; 16]], values: &[f64]) {
        let count = totals.len().min(values.len());
        // SAFETY: reads `count` doubles and rewrites the first ten bytes of `count` totals.
        unsafe {
            asm!(
                "test {count}, {count}",
                "jz 3f",
                "2:",
                "fld tbyte ptr [{totals}]",
                "fadd qword ptr [{pointer}]",
                "fstp tbyte ptr [{totals}]",
                "add {totals}, 16",
                "add {pointer}, 8",
                "dec {count}",
                "jnz 2b",
                "3:",
                totals = inout(reg) totals.as_mut_ptr() => _,
                pointer = inout(reg) values.as_ptr() => _,
                count = inout(reg) count => _,
                out("st(0)") _, out("st(1)") _, out("st(2)") _, out("st(3)") _,
                out("st(4)") _, out("st(5)") _, out("st(6)") _, out("st(7)") _,
                options(nostack),
            );
        }
    }
}

/// Rounds `wide * 2^exponent` to a 64-bit significand, ties to even.
fn round_wide(negative: bool, wide: u128, exponent: i32) -> LongDouble {
    let width = 128 - wide.leading_zeros();
    let (significand, exponent) = if width <= 64 {
        let shift = 64 - width;
        ((wide << shift) as u64, exponent - shift as i32)
    } else {
        let shift = width - 64;
        let kept = wide >> shift;
        let rest = wide & ((1u128 << shift) - 1);
        let half = 1u128 << (shift - 1);
        let rounded = if rest > half || (rest == half && kept & 1 == 1) {
            kept + 1
        } else {
            kept
        };
        if rounded >> 64 != 0 {
            ((rounded >> 1) as u64, exponent + shift as i32 + 1)
        } else {
            (rounded as u64, exponent + shift as i32)
        }
    };
    LongDouble(Repr::Finite {
        negative,
        significand,
        exponent,
    })
}

/// The double nearest `significand * 2^exponent`, ties to even, with gradual underflow.
fn significand_to_f64(significand: u64, exponent: i32) -> f64 {
    // The value lies in [2^top, 2^(top + 1)).
    let top = exponent + 63;
    if top > 1023 {
        return f64::INFINITY;
    }
    if top >= -1022 {
        // A normal double keeps 53 bits. Adding the rounded significand to the exponent field
        // carries a round-up to 2^53 into the next binade, and from the largest one to infinity.
        let kept = significand >> 11;
        let rest = significand & 0x7ff;
        let rounded = kept + u64::from(rest > 0x400 || (rest == 0x400 && kept & 1 == 1));
        let biased = (top + 1023) as u64;
        return f64::from_bits((biased << 52) + (rounded - (1 << 52)));
    }
    // A subnormal double keeps fewer bits, down to its 2^-1074 unit.
    let dropped = 11 + (-1022 - top) as u32;
    if dropped > 65 {
        return 0.0;
    }
    let wide = significand as u128;
    let kept = wide >> dropped;
    let rest = wide & ((1u128 << dropped) - 1);
    let half = 1u128 << (dropped - 1);
    let rounded = if rest > half || (rest == half && kept & 1 == 1) {
        kept + 1
    } else {
        kept
    };
    scale(rounded as f64, exponent + dropped as i32)
}

/// `value * 2^power`, exact whenever the result is representable.
fn scale(mut value: f64, mut power: i32) -> f64 {
    let step = 2f64.powi(600);
    let inverse = 2f64.powi(-600);
    while power > 600 {
        value *= step;
        power -= 600;
    }
    while power < -600 {
        value *= inverse;
        power += 600;
    }
    value * 2f64.powi(power)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// From the first NaN or NA element on, every total is the default NaN, whatever its sign
    /// and payload, and the totals before it are untouched.
    #[test]
    fn totals_after_a_nan_are_the_default_nan() {
        let values = [
            1.0,
            f64::INFINITY,
            f64::NEG_INFINITY,
            2.0,
            f64::from_bits(0xfff8_0000_0000_0123),
            3.0,
            f64::from_bits(0x7ff0_0000_0000_07a2),
        ];
        for products in [false, true] {
            let mut out = [0.0; 7];
            if products {
                running_products(&values, &mut out);
            } else {
                running_sums(&values, &mut out);
            }
            assert_eq!(out[0], 1.0);
            for total in &out[4..] {
                assert_eq!(total.to_bits(), f64::NAN.to_bits());
            }
        }
    }

    /// Summation in the 64-bit significand matches x87: a huge term swallows small ones, extra
    /// bits survive until the final rounding, and an overflow shows only on conversion.
    #[test]
    fn sums_round_like_x87() {
        let sum = |values: &[f64]| {
            let mut total = LongDouble::ZERO;
            for &value in values {
                total += value;
            }
            total.to_f64()
        };
        let small_then_huge: Vec<f64> = (1..=9).map(f64::from).chain([-1e300, 1e300]).collect();
        assert_eq!(sum(&small_then_huge), 0.0, "huge terms swallow small ones");

        // 2^53 + 1 is not a double, but the 64-bit significand holds it until 1 more arrives.
        let two_53 = 2f64.powi(53);
        assert_eq!(sum(&[two_53, 1.0, 1.0]), two_53 + 2.0, "extra bits survive");
        assert_eq!(two_53 + 1.0 + 1.0, two_53);

        let total = LongDouble::from(f64::MAX) + LongDouble::from(f64::MAX);
        assert_eq!(total.to_f64(), f64::INFINITY);
        assert_eq!(
            (total / 2).to_f64(),
            f64::MAX,
            "overflow is only seen on conversion"
        );
    }

    /// The x87 product kernels round like the software multiplication, past the double range
    /// and back, and the `_numbers` kernel skips NaNs where the other stops at one.
    #[test]
    fn products_match_the_software_model() {
        let values: Vec<f64> = (0..200)
            .map(|index| 0.37 + f64::from(index) * 1.013e3)
            .collect();
        let model = values.iter().fold(LongDouble::from(1.0), |total, &value| {
            total * LongDouble::from(value)
        });
        let product = multiply_all(LongDouble::from(1.0), &values).expect("no NaN");
        assert_eq!(product.to_f64().to_bits(), model.to_f64().to_bits());
        assert_eq!(product.to_f64(), f64::INFINITY, "past the double range");
        let back: Vec<f64> = values.iter().map(|value| 1.0 / value).collect();
        let round_trip = multiply_all(product, &back).expect("no NaN").to_f64();
        let round_trip_model = back
            .iter()
            .fold(model, |total, &value| total * LongDouble::from(value))
            .to_f64();
        assert_eq!(round_trip.to_bits(), round_trip_model.to_bits());
        let with_nan = [2.0, f64::NAN, 3.0];
        assert_eq!(
            multiply_all_numbers(LongDouble::from(1.0), &with_nan).to_f64(),
            6.0
        );
        let stopped = multiply_all(LongDouble::from(1.0), &with_nan).map(LongDouble::to_f64);
        assert!(stopped.is_err_and(f64::is_nan), "stops at the NaN");
    }

    #[test]
    fn round_trips_doubles_and_subnormals() {
        for value in [1.0, -0.1, 1e-310, f64::MIN_POSITIVE, f64::MAX, 5e-324] {
            assert_eq!(LongDouble::from(value).to_f64(), value);
        }
    }

    #[test]
    fn division_rounds_once_to_the_double() {
        let third = LongDouble::from(1.0) / 3;
        assert_eq!(third.to_f64(), 1.0 / 3.0);
        let mean = (LongDouble::from(0.1) + LongDouble::from(0.2) + LongDouble::from(0.3)) / 3;
        assert_eq!(mean.to_f64(), 0.2);
    }

    #[test]
    fn products_round_to_the_extended_significand() {
        let third = LongDouble::from(1.0) / 3;
        let product = third * LongDouble::from(3.0);
        assert_eq!(product.to_f64(), 1.0);
        assert_eq!(
            (LongDouble::from(-2.0) * LongDouble::from(0.75)).to_f64(),
            -1.5
        );
    }

    #[test]
    fn square_roots_are_correctly_rounded() {
        assert_eq!(LongDouble::from(2.0).sqrt().to_f64(), 2f64.sqrt());
        assert_eq!(LongDouble::from(0.25).sqrt().to_f64(), 0.5);
        assert_eq!(LongDouble::from(1e-300).sqrt().to_f64(), 1e-150);
        assert!(LongDouble::from(-1.0).sqrt().to_f64().is_nan());
    }

    #[test]
    fn slice_sums_match_the_model() {
        let cases: [&[f64]; 6] = [
            &[],
            &[1.0, 2.0, 3.0],
            &[1e300, 1e300, -1e300, 0.1, 5e-324],
            &[f64::MAX, f64::MAX, -f64::MAX],
            &[1.0, f64::INFINITY, -f64::INFINITY],
            &[-0.0, -0.0],
        ];
        for values in cases {
            let model = values.iter().fold(LongDouble::ZERO, |total, &value| {
                total + LongDouble::from(value)
            });
            let fast = add_all(LongDouble::ZERO, values);
            assert_eq!(format!("{fast:?}"), format!("{model:?}"), "{values:?}");
            let third = LongDouble::from(1.0) / 3;
            let model = values.iter().fold(third, |total, &value| {
                total + (LongDouble::from(value) - third)
            });
            let fast = add_differences(third, values, third);
            assert_eq!(format!("{fast:?}"), format!("{model:?}"), "{values:?}");
            let reversed: Vec<f64> = values.iter().rev().copied().collect();
            let seven = LongDouble::from(0.7);
            let model = values.iter().zip(&reversed).fold(third, |total, (&x, &y)| {
                total + (LongDouble::from(x) - third) * (LongDouble::from(y) - seven)
            });
            let fast = add_products(third, values, &reversed, third, seven);
            assert_eq!(format!("{fast:?}"), format!("{model:?}"), "{values:?}");
            let shifted: Vec<f64> = values.iter().map(|value| value * 0.3 - 1.0).collect();
            let columns = [values, &reversed, &shifted, values];
            let offsets = [0.7, -2.5, 1e-3, 0.0];
            let fast = covariances_by_four(values, 1.0 / 3.0, columns, offsets, 7);
            for (j, column) in columns.iter().enumerate() {
                let model = values
                    .iter()
                    .zip(*column)
                    .fold(LongDouble::ZERO, |total, (&x, &y)| {
                        total
                            + (LongDouble::from(x) - LongDouble::from(1.0 / 3.0))
                                * (LongDouble::from(y) - LongDouble::from(offsets[j]))
                    });
                let model = (model / 7).to_f64();
                assert_eq!(fast[j].to_bits(), model.to_bits(), "{values:?}");
                let single = covariance(values, 1.0 / 3.0, column, offsets[j], 7);
                assert_eq!(single.to_bits(), model.to_bits(), "{values:?}");
            }
        }
        let pseudo: Vec<f64> = (1..2000u32)
            .map(|index| f64::from(index.wrapping_mul(2654435761) % 10007) * 1.37e-3 - 6.0)
            .collect();
        let model = pseudo.iter().fold(LongDouble::ZERO, |total, &value| {
            total + LongDouble::from(value)
        });
        assert_eq!(
            format!("{:?}", add_all(LongDouble::ZERO, &pseudo)),
            format!("{model:?}")
        );
    }

    #[test]
    fn row_means_match_the_model() {
        let values: Vec<f64> = (1..=990u32)
            .map(|index| f64::from(index.wrapping_mul(2654435761) % 10007) * 1.37e-3 - 6.0)
            .collect();
        for divisor in [1, 10] {
            let mut out = vec![0.0; 99];
            let written = finite_row_means(&values, 99, divisor, &mut out);
            assert_eq!(written, vec![true; 99]);
            for (row, &value) in out.iter().enumerate() {
                let total = (0..10).fold(LongDouble::ZERO, |total, column| {
                    total + LongDouble::from(values[row + column * 99])
                });
                assert_eq!(value.to_bits(), (total / divisor).to_f64().to_bits());
            }
        }
        let mut running = vec![0.0; values.len()];
        running_sums(&values, &mut running);
        let mut total = LongDouble::ZERO;
        for (&value, &out) in values.iter().zip(&running) {
            total += value;
            assert_eq!(out.to_bits(), total.to_f64().to_bits());
        }
        let mut out = vec![0.0; 2];
        assert_eq!(
            finite_row_means(&[1.0, f64::NAN, 2.0, 3.0], 2, 2, &mut out),
            vec![true, false]
        );
        assert_eq!(out[0], 1.5);
        assert!(
            add_all(LongDouble::ZERO, &[1.0, f64::NAN])
                .finite()
                .is_none()
        );
        assert!(
            add_all(LongDouble::ZERO, &[f64::INFINITY, 1.0])
                .finite()
                .is_none()
        );
        let huge = add_all(LongDouble::ZERO, &[f64::MAX, f64::MAX]).finite();
        assert_eq!(huge.map(LongDouble::to_f64), Some(f64::INFINITY));
    }

    #[test]
    fn nearbyint_rounds_ties_to_even() {
        let round = |value: f64| LongDouble::from(value).nearbyint().to_f64();
        assert_eq!(round(2.5), 2.0);
        assert_eq!(round(3.5), 4.0);
        assert_eq!(round(-2.5), -2.0);
        assert_eq!(round(0.49999999999999994), 0.0);
        assert_eq!(round(0.5), 0.0);
        assert_eq!(round(1e300), 1e300);
        let third = LongDouble::from(1.0) / LongDouble::from(3.0);
        assert_eq!((third * LongDouble::from(3e18)).nearbyint().to_f64(), 1e18);
    }

    #[test]
    fn comparisons_see_the_extended_significand() {
        let one = LongDouble::from(1.0);
        let tiny = LongDouble::from(2f64.powi(-60));
        assert!(one < one + tiny);
        assert!(one == one + LongDouble::from(2f64.powi(-70)));
        assert!(LongDouble::from(-1.0) < LongDouble::ZERO);
        assert!(LongDouble::from(-0.0) == LongDouble::ZERO);
        assert!(LongDouble::from(-2.0) < LongDouble::from(-1.0));
    }

    fn read(text: &str) -> f64 {
        strtod(text.as_bytes(), b'.', false, Exactness::Allow).value
    }

    /// Values GNU R 4.6.2 prints with `sprintf("%a", as.numeric(text))`. The first two are one
    /// unit in the last place below the correctly rounded double.
    #[test]
    fn strtod_reads_what_gnu_r_reads() {
        let pinned: [(&str, u64); 12] = [
            ("0.5127050331204", 0x3fe0681462b7e516),
            ("9.8045974e-6", 0x3ee48fcd9b1a50c2),
            ("0.1", 0x3fb999999999999a),
            ("1e23", 0x44b52d02c7e14af6),
            ("1e-320", 0x00000000000007e8),
            ("4.9e-324", 0x0000000000000001),
            ("2.4e-324", 0x0000000000000000),
            ("1.7976931348623157e308", 0x7fefffffffffffff),
            ("1.7976931348623159e308", 0x7ff0000000000000),
            ("0x1p-1074", 0x0000000000000000),
            ("0x1.8p1", 0x4008000000000000),
            ("-0", 0x8000000000000000),
        ];
        for (text, bits) in pinned {
            assert_eq!(read(text).to_bits(), bits, "{text}");
        }
        assert_ne!(
            read("0.5127050331204"),
            "0.5127050331204".parse::<f64>().unwrap_or(f64::NAN)
        );

        let number = strtod(b"  12.5e1xyz", b'.', false, Exactness::Allow);
        assert_eq!((number.value, number.length), (125.0, 8));
        let number = strtod(b"1,5", b',', false, Exactness::Allow);
        assert_eq!((number.value, number.length), (1.5, 3));
        assert_eq!(strtod(b"abc", b'.', false, Exactness::Allow).length, 0);
        assert_eq!(strtod(b"NA", b'.', false, Exactness::Allow).length, 0);
        let missing = strtod(b"NA", b'.', true, Exactness::Allow);
        assert!(missing.value.is_nan() && missing.length == 2);
        assert!(strtod(b"9007199254740992", b'.', false, Exactness::Warn).accuracy_lost);
        assert!(!strtod(b"9007199254740991", b'.', false, Exactness::Warn).accuracy_lost);
    }

    /// Seeded decimal texts: the whole text is consumed, the value is within one unit in the
    /// last place of the correctly rounded double, and a text whose digits fit the 64-bit
    /// significand without scaling is exact.
    #[test]
    fn fuzz_strtod_stays_within_one_unit_of_the_nearest_double() {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            state ^ (state >> 29)
        };
        let mut off_by_one = 0;
        for iteration in 0..40_000 {
            let digits = 1 + next() % 25;
            let mut text = String::new();
            if next() % 4 == 0 {
                text.push('-');
            }
            let point = next() % (digits + 1);
            for position in 0..digits {
                if position == point && next() % 2 == 0 {
                    text.push('.');
                }
                text.push(char::from(b'0' + (next() % 10) as u8));
            }
            let scaled = next() % 3 != 0;
            if scaled {
                let exponent = (next() % 660) as i64 - 330;
                text.push_str(&format!("e{exponent}"));
            }
            let number = strtod(text.as_bytes(), b'.', false, Exactness::Allow);
            assert_eq!(number.length, text.len(), "iteration {iteration}: {text}");
            let nearest = text.parse::<f64>().unwrap_or(f64::NAN);
            let exact = !scaled && !text.contains('.') && digits <= 19;
            if number.value == nearest {
                continue;
            }
            assert!(!exact, "iteration {iteration}: {text} is not exact");
            let distance = (number.value.to_bits() as i64 - nearest.to_bits() as i64).abs();
            assert!(
                number.value.is_finite() && nearest.is_finite() && distance == 1,
                "iteration {iteration}: {text} reads {:e}, the nearest double is {nearest:e}",
                number.value
            );
            off_by_one += 1;
        }
        assert!(
            off_by_one > 0,
            "no text exercised the extended-precision rounding"
        );
    }

    /// Seeded digits and exponents: the integer scaling gives the long-double scaling's double,
    /// including for digits near 2^64 and quotients near a tie of either rounding.
    #[test]
    fn fuzz_exact_scaling_matches_the_long_double_scaling() {
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            state ^ (state >> 29)
        };
        for iteration in 0..200_000 {
            let digits = match next() % 4 {
                0 => next() % 1_000_000,
                1 => next() >> (next() % 64),
                2 => u64::MAX - next() % 4096,
                // A multiple of a power of five sits on or next to a binary tie after division.
                _ => (next() % 100_000).wrapping_mul(5u64.pow((next() % 20) as u32)) | 1 << 52,
            };
            let exponent = (next() % 42) as i32 - 22;
            let total = LongDouble::from_u64(digits);
            let expected = if exponent < 0 {
                total / power_of_ten(exponent.unsigned_abs())
            } else {
                total * power_of_ten(exponent as u32)
            }
            .to_f64();
            let Some(fast) = scale_exactly(digits, exponent) else {
                assert!(exponent < -18, "{digits}e{exponent}");
                continue;
            };
            assert_eq!(
                fast.to_bits(),
                expected.to_bits(),
                "iteration {iteration}: {digits}e{exponent}"
            );
        }
        assert_eq!(scale_exactly(1 << 53, -19), None);
        assert_eq!(scale_exactly(1, 20), None);
    }
}
