//! Kernels that evaluate row-wise query expressions directly over a column's Arrow buffers.
//!
//! Polars' lazy engine is general, but a row-wise `:=` pays for planning, for widening integers to
//! 64 bits to detect overflow, and for rebuilding a whole column when only a subset of its rows
//! changes. These kernels compute R's semantics in one pass per operation on Polars' thread pool,
//! and a filtered update writes into the column's buffer in place when nothing else shares it.
//! The grouping and join kernels evaluate their arguments and their post-aggregation arithmetic
//! here too.
//!
//! An expression these kernels cannot evaluate makes them return `None`, and the caller falls
//! back to the Polars plan, so both paths must agree on every result.

use {
    crate::{
        ColumnType, Error, Result, Schema,
        convert::is_na_real,
        factor,
        ops::inline_mask,
        query::{BinaryOp, Expr, Typer, UnaryOp, comparison},
    },
    polars::prelude::{
        BooleanChunked, BooleanType, ChunkedArray, Column, DataFrame, DataType, Float64Chunked,
        Float64Type, IdxCa, Int32Chunked, Int32Type, IntoColumn, PlSmallStr, StringChunked,
    },
    polars_arrow::{
        array::{Array, BooleanArray, PrimitiveArray, Utf8ViewArray, View},
        bitmap::{Bitmap, MutableBitmap},
        datatypes::ArrowDataType,
    },
    polars_buffer::Buffer,
    polars_core::runtime::THREAD_POOL,
    rayon::prelude::*,
    std::{cmp::Ordering, mem::MaybeUninit, ops::Range},
};

/// Below this many rows a kernel runs on the calling thread, because handing work to the pool
/// costs more than it saves.
pub(crate) const PARALLEL_ROWS: usize = 1 << 16;
/// The rows one parallel task covers. A multiple of 64, so a task's bits fill whole words.
pub(crate) const CHUNK_ROWS: usize = 1 << 16;

/// A column of logical, integer or double values, with Arrow's validity bitmap marking `NA`.
/// The value behind an `NA` is unspecified.
#[derive(Clone, Debug)]
pub(crate) enum Vector {
    Logical {
        values: Bitmap,
        validity: Option<Bitmap>,
    },
    Integer {
        values: Buffer<i32>,
        validity: Option<Bitmap>,
    },
    Double {
        values: Buffer<f64>,
        validity: Option<Bitmap>,
    },
}

/// A literal, or the `NA` of a type.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Scalar {
    Logical(Option<bool>),
    Integer(Option<i32>),
    Double(Option<f64>),
}

/// What evaluating an expression gives: a literal stays a scalar until it meets a column, so
/// `v1 + 1L` never materializes a column of ones.
#[derive(Clone, Debug)]
pub(crate) enum Value {
    Scalar(Scalar),
    Vector(Vector),
}

impl Vector {
    pub(crate) fn validity(&self) -> Option<&Bitmap> {
        match self {
            Vector::Logical { validity, .. }
            | Vector::Integer { validity, .. }
            | Vector::Double { validity, .. } => validity.as_ref(),
        }
    }

    pub(crate) fn kind(&self) -> ColumnType {
        match self {
            Vector::Logical { .. } => ColumnType::Logical,
            Vector::Integer { .. } => ColumnType::Integer,
            Vector::Double { .. } => ColumnType::Double,
        }
    }

    /// A logical, integer or double column's buffers, shared rather than copied. A column of
    /// another type gives `None`.
    pub(crate) fn of(column: &Column) -> Option<Vector> {
        let series = column.as_materialized_series();
        Some(match series.dtype() {
            DataType::Boolean => {
                let chunked = series.bool().ok()?.rechunk();
                match chunked.downcast_iter().next() {
                    Some(array) => Vector::Logical {
                        values: array.values().clone(),
                        validity: with_nulls(array.validity()),
                    },
                    None => Vector::Logical {
                        values: Bitmap::new(),
                        validity: None,
                    },
                }
            }
            DataType::Int32 => {
                let chunked = series.i32().ok()?.rechunk();
                match chunked.downcast_iter().next() {
                    Some(array) => Vector::Integer {
                        values: array.values().clone(),
                        validity: with_nulls(array.validity()),
                    },
                    None => Vector::Integer {
                        values: Buffer::from(Vec::new()),
                        validity: None,
                    },
                }
            }
            DataType::Float64 => {
                let chunked = series.f64().ok()?.rechunk();
                match chunked.downcast_iter().next() {
                    Some(array) => Vector::Double {
                        values: array.values().clone(),
                        validity: with_nulls(array.validity()),
                    },
                    None => Vector::Double {
                        values: Buffer::from(Vec::new()),
                        validity: None,
                    },
                }
            }
            _ => return None,
        })
    }

    /// The vector as a column. It holds no valid `i32::MIN`, so it needs no normalizing.
    pub(crate) fn into_column(self, name: PlSmallStr) -> Column {
        match self {
            Vector::Logical { values, validity } => BooleanChunked::with_chunk(
                name,
                BooleanArray::new(ArrowDataType::Boolean, values, validity),
            )
            .into_column(),
            Vector::Integer { values, validity } => Int32Chunked::with_chunk(
                name,
                PrimitiveArray::new(ArrowDataType::Int32, values, validity),
            )
            .into_column(),
            Vector::Double { values, validity } => Float64Chunked::with_chunk(
                name,
                PrimitiveArray::new(ArrowDataType::Float64, values, validity),
            )
            .into_column(),
        }
    }

    /// The values at `rows`, in that order.
    pub(crate) fn gather(&self, rows: &[u32]) -> Vector {
        let validity = self.validity().map(|validity| gather_bits(validity, rows));
        match self {
            Vector::Logical { values, .. } => Vector::Logical {
                values: gather_bits(values, rows),
                validity,
            },
            Vector::Integer { values, .. } => Vector::Integer {
                values: gather_values(values, rows),
                validity,
            },
            Vector::Double { values, .. } => Vector::Double {
                values: gather_values(values, rows),
                validity,
            },
        }
    }

    pub(crate) fn null(kind: ColumnType, len: usize) -> Option<Vector> {
        let validity = Some(Bitmap::new_zeroed(len));
        Some(match kind {
            ColumnType::Logical => Vector::Logical {
                values: Bitmap::new_zeroed(len),
                validity,
            },
            ColumnType::Integer => Vector::Integer {
                values: Buffer::from(vec![0; len]),
                validity,
            },
            ColumnType::Double => Vector::Double {
                values: Buffer::from(vec![0.0; len]),
                validity,
            },
            ColumnType::Character
            | ColumnType::Factor
            | ColumnType::Date
            | ColumnType::Datetime => return None,
        })
    }
}

impl Scalar {
    fn kind(self) -> ColumnType {
        match self {
            Scalar::Logical(_) => ColumnType::Logical,
            Scalar::Integer(_) => ColumnType::Integer,
            Scalar::Double(_) => ColumnType::Double,
        }
    }

    fn is_na(self) -> bool {
        matches!(
            self,
            Scalar::Logical(None) | Scalar::Integer(None) | Scalar::Double(None)
        )
    }
}

impl Value {
    pub(crate) fn kind(&self) -> ColumnType {
        match self {
            Value::Scalar(scalar) => scalar.kind(),
            Value::Vector(vector) => vector.kind(),
        }
    }

    /// The value as a vector of `len` rows, repeating a scalar.
    pub(crate) fn into_vector(self, len: usize) -> Option<Vector> {
        match self {
            Value::Vector(vector) => Some(vector),
            Value::Scalar(scalar) if scalar.is_na() => Vector::null(scalar.kind(), len),
            Value::Scalar(Scalar::Logical(value)) => Some(Vector::Logical {
                values: Bitmap::new_with_value(value.unwrap_or(false), len),
                validity: None,
            }),
            Value::Scalar(Scalar::Integer(value)) => Some(Vector::Integer {
                values: Buffer::from(vec![value.unwrap_or(0); len]),
                validity: None,
            }),
            Value::Scalar(Scalar::Double(value)) => Some(Vector::Double {
                values: Buffer::from(vec![value.unwrap_or(0.0); len]),
                validity: None,
            }),
        }
    }

    /// The value converted to `kind`, as R coerces it: a double truncates toward zero into an
    /// integer and is `NA` when it does not fit, as Polars' cast does on the other path. Only the
    /// conversions both paths agree on are offered; any other gives `None`.
    pub(crate) fn cast(self, kind: ColumnType) -> Option<Value> {
        if self.kind() == kind {
            return Some(self);
        }
        match kind {
            ColumnType::Integer => Some(integers(self)?.into_value()),
            ColumnType::Double => Some(doubles(self)?.into_value()),
            _ => None,
        }
    }
}

/// A validity bitmap worth keeping: one without nulls is dropped, so kernels take their fast path.
fn with_nulls(validity: Option<&Bitmap>) -> Option<Bitmap> {
    validity
        .filter(|validity| validity.unset_bits() > 0)
        .cloned()
}

/// Evaluates row-wise expressions over a frame, or over a subset of its rows.
pub(crate) struct Evaluator<'a> {
    pub(crate) frame: &'a DataFrame,
    pub(crate) schema: &'a Schema,
    /// Evaluate at these rows only, in this order. `None` means every row.
    pub(crate) rows: Option<&'a [u32]>,
}

impl Evaluator<'_> {
    pub(crate) fn len(&self) -> usize {
        self.rows.map_or(self.frame.height(), <[u32]>::len)
    }

    fn typer(&self) -> Typer<'_> {
        Typer {
            schema: self.schema,
        }
    }

    fn column(&self, name: &str) -> Option<Vector> {
        let vector = Vector::of(self.frame.column(name).ok()?)?;
        Some(match self.rows {
            Some(rows) => vector.gather(rows),
            None => vector,
        })
    }

    /// The expression's value, or `None` when it is not row-wise or uses an operation the
    /// kernels do not implement.
    pub(crate) fn eval(&self, expr: &Expr) -> Option<Value> {
        let len = self.len();
        Some(match expr {
            Expr::Column(name) => Value::Vector(self.column(name)?),
            // `i32::MIN` is R's `NA_integer_`.
            Expr::Integer(value) => Value::Scalar(Scalar::Integer(
                Some(*value).filter(|value| *value != i32::MIN),
            )),
            Expr::Double(value) => Value::Scalar(Scalar::Double(Some(*value))),
            Expr::Logical(value) => Value::Scalar(Scalar::Logical(Some(*value))),
            Expr::Na(ColumnType::Logical) => Value::Scalar(Scalar::Logical(None)),
            Expr::Na(ColumnType::Integer) => Value::Scalar(Scalar::Integer(None)),
            Expr::Na(ColumnType::Double) => Value::Scalar(Scalar::Double(None)),
            Expr::Na(_)
            | Expr::Character(_)
            | Expr::Date(_)
            | Expr::Datetime { .. }
            | Expr::Values(_)
            | Expr::Call(..) => return None,
            Expr::Unary(UnaryOp::Not, arg) => not(logicals(self.eval(arg)?, len)?),
            Expr::Unary(UnaryOp::IsNa, arg) => match self.eval(arg) {
                Some(value) => is_na(value, len),
                None => self.missing(arg)?,
            },
            Expr::Unary(UnaryOp::Negate, arg) => {
                let kind = self.typer().expr(expr).ok()?;
                match kind {
                    ColumnType::Integer => {
                        let operand = integers(self.eval(arg)?)?;
                        unary_map(operand, len, |value: i32| value.wrapping_neg())
                    }
                    ColumnType::Double => {
                        let operand = doubles(self.eval(arg)?)?;
                        unary_map(operand, len, |value: f64| -value)
                    }
                    _ => return None,
                }
            }
            Expr::Binary(op, left, right) => self.binary(*op, left, right, expr)?,
            Expr::IfElse(test, yes, no) => {
                let kind = self.typer().expr(expr).ok()?;
                let test = logicals(self.eval(test)?, len)?;
                let yes = self.eval(yes)?.cast(kind)?.into_vector(len)?;
                let no = self.eval(no)?.cast(kind)?.into_vector(len)?;
                if_else(test, yes, no, len)?
            }
            Expr::Aggregate { .. }
            | Expr::Count
            | Expr::Head(..)
            | Expr::Correlation(..)
            | Expr::Rank { .. }
            | Expr::Window(..) => {
                return None;
            }
        })
    }

    fn binary(&self, op: BinaryOp, left: &Expr, right: &Expr, expr: &Expr) -> Option<Value> {
        let len = self.len();
        let typer = self.typer();
        let kind = typer.expr(expr).ok()?;
        let (left_kind, right_kind) = (typer.expr(left).ok()?, typer.expr(right).ok()?);
        match op {
            BinaryOp::And | BinaryOp::Or => {
                let left = logicals(self.eval(left)?, len)?;
                let right = logicals(self.eval(right)?, len)?;
                Some(kleene(op, left, right))
            }
            BinaryOp::Equal
            | BinaryOp::NotEqual
            | BinaryOp::Less
            | BinaryOp::LessEqual
            | BinaryOp::Greater
            | BinaryOp::GreaterEqual => {
                match comparison(left_kind, right_kind).ok()? {
                    ColumnType::Character => self
                        .compare_factor(op, left, right)
                        .or_else(|| self.compare_strings(op, left, right)),
                    ColumnType::Date => compare(op, self.days(left)?, self.days(right)?, len),
                    ColumnType::Double => {
                        let (lhs, rhs) = (doubles(self.eval(left)?)?, doubles(self.eval(right)?)?);
                        compare(op, lhs, rhs, len)
                    }
                    // Logicals compare as the integers they coerce to.
                    _ => {
                        let (lhs, rhs) =
                            (integers(self.eval(left)?)?, integers(self.eval(right)?)?);
                        compare(op, lhs, rhs, len)
                    }
                }
            }
            _ if kind == ColumnType::Integer => {
                let (lhs, rhs) = (integers(self.eval(left)?)?, integers(self.eval(right)?)?);
                integer_arithmetic(op, lhs, rhs, len)
            }
            _ => {
                let (lhs, rhs) = (doubles(self.eval(left)?)?, doubles(self.eval(right)?)?);
                double_arithmetic(op, lhs, rhs, len)
            }
        }
    }

    /// `is.na` of a column that is not a vector of numbers, which only its nulls answer.
    fn missing(&self, expr: &Expr) -> Option<Value> {
        let Expr::Column(name) = expr else {
            return None;
        };
        let nulls = self.frame.column(name).ok()?.is_null().into_column();
        let nulls = Vector::of(&nulls)?;
        Some(Value::Vector(match self.rows {
            Some(rows) => nulls.gather(rows),
            None => nulls,
        }))
    }

    /// A date column or literal as days since 1970-01-01.
    fn days(&self, expr: &Expr) -> Option<Operand<i32>> {
        let days = match expr {
            Expr::Date(day) => Value::Scalar(Scalar::Integer(Some(*day))),
            Expr::Column(name) => {
                let days = Vector::of(&self.frame.column(name).ok()?.to_physical_repr())?;
                Value::Vector(match self.rows {
                    Some(rows) => days.gather(rows),
                    None => days,
                })
            }
            _ => return None,
        };
        integers(days)
    }

    fn strings(&self, name: &PlSmallStr) -> Option<Utf8ViewArray> {
        let column = self.frame.column(name).ok()?;
        if !matches!(column.dtype(), DataType::String) {
            return None;
        }
        let strings = match self.rows {
            Some(rows) => gather_column(column, rows, None, name.clone()).ok()?,
            None => column.clone(),
        };
        let strings = strings.as_materialized_series().str().ok()?.rechunk();
        strings.downcast_iter().next().cloned()
    }

    /// A character column compared with a string or with another character column, in byte order.
    fn compare_strings(&self, op: BinaryOp, left: &Expr, right: &Expr) -> Option<Value> {
        let len = self.len();
        let holds = |order: Ordering| match op {
            BinaryOp::Equal => order.is_eq(),
            BinaryOp::NotEqual => order.is_ne(),
            BinaryOp::Less => order.is_lt(),
            BinaryOp::LessEqual => order.is_le(),
            BinaryOp::Greater => order.is_gt(),
            _ => order.is_ge(),
        };
        let (name, label, reversed) = match (left, right) {
            (Expr::Column(name), Expr::Character(label)) => (name, label, false),
            (Expr::Character(label), Expr::Column(name)) => (name, label, true),
            (Expr::Column(left), Expr::Column(right)) => {
                let (left, right) = (self.strings(left)?, self.strings(right)?);
                let both = and(left.validity(), right.validity());
                let values = pack_rows(len, |row| holds(left.value(row).cmp(right.value(row))));
                return Some(Value::Vector(Vector::Logical {
                    values,
                    validity: with_nulls(both.as_ref()),
                }));
            }
            _ => return None,
        };
        let strings = self.strings(name)?;
        let values = if matches!(op, BinaryOp::Equal | BinaryOp::NotEqual)
            && label.len() <= View::MAX_INLINE_SIZE as usize
        {
            // A view holds a string this short inline, after its length, so one integer
            // comparison decides.
            let mask = inline_mask(label.len() as u32);
            let label = View::new_inline(label.as_bytes()).as_u128() & mask;
            let equal = op == BinaryOp::Equal;
            pack_map(len, strings.views(), |view: View| {
                (view.as_u128() & mask == label) == equal
            })
        } else {
            pack_rows(len, |row| {
                let order = strings.value(row).cmp(label.as_str());
                holds(if reversed { order.reverse() } else { order })
            })
        };
        Some(Value::Vector(Vector::Logical {
            values,
            validity: with_nulls(strings.validity()),
        }))
    }

    /// `f == "label"` and `f != "label"` for a factor column, compared on the factor's codes.
    fn compare_factor(&self, op: BinaryOp, left: &Expr, right: &Expr) -> Option<Value> {
        let (name, label) = match (left, right) {
            (Expr::Column(name), Expr::Character(label))
            | (Expr::Character(label), Expr::Column(name)) => (name, label),
            _ => return None,
        };
        if !matches!(op, BinaryOp::Equal | BinaryOp::NotEqual)
            || self.schema.column(name) != Some(ColumnType::Factor)
        {
            return None;
        }
        let column = self.frame.column(name).ok()?;
        let levels = factor::levels(column.dtype())?;
        let codes = Codes::of(column)?;
        let codes = match self.rows {
            Some(rows) => codes.gather(rows),
            None => codes,
        };
        let len = self.len();
        let equal = op == BinaryOp::Equal;
        let values = match levels.position(label) {
            // A label the factor lacks equals no row.
            None => Bitmap::new_with_value(!equal, len),
            Some(code) => codes.pack(len, move |value| (value == code) == equal),
        };
        Some(Value::Vector(Vector::Logical {
            values,
            validity: codes.validity,
        }))
    }
}

/// A factor column's codes (zero-based level indices) and validity. Polars stores them in the
/// narrowest unsigned type that holds every level.
#[derive(Clone)]
pub(crate) struct Codes {
    pub(crate) values: CodeValues,
    pub(crate) validity: Option<Bitmap>,
}

#[derive(Clone)]
pub(crate) enum CodeValues {
    U8(Buffer<u8>),
    U16(Buffer<u16>),
    U32(Buffer<u32>),
}

impl Codes {
    pub(crate) fn of(column: &Column) -> Option<Codes> {
        let physical = column.as_materialized_series().to_physical_repr();
        macro_rules! codes {
            ($accessor:ident, $variant:ident) => {{
                let chunked = physical.$accessor().ok()?.rechunk();
                match chunked.downcast_iter().next() {
                    Some(array) => Codes {
                        values: CodeValues::$variant(array.values().clone()),
                        validity: with_nulls(array.validity()),
                    },
                    None => Codes {
                        values: CodeValues::$variant(Buffer::from(Vec::new())),
                        validity: None,
                    },
                }
            }};
        }
        Some(match physical.dtype() {
            DataType::UInt8 => codes!(u8, U8),
            DataType::UInt16 => codes!(u16, U16),
            DataType::UInt32 => codes!(u32, U32),
            _ => return None,
        })
    }

    pub(crate) fn gather(&self, rows: &[u32]) -> Codes {
        Codes {
            values: match &self.values {
                CodeValues::U8(values) => CodeValues::U8(gather_values(values, rows)),
                CodeValues::U16(values) => CodeValues::U16(gather_values(values, rows)),
                CodeValues::U32(values) => CodeValues::U32(gather_values(values, rows)),
            },
            validity: self
                .validity
                .as_ref()
                .map(|validity| gather_bits(validity, rows)),
        }
    }

    fn pack(&self, len: usize, test: impl Fn(u32) -> bool + Sync) -> Bitmap {
        match &self.values {
            CodeValues::U8(values) => pack_map(len, values, |value| test(u32::from(value))),
            CodeValues::U16(values) => pack_map(len, values, |value| test(u32::from(value))),
            CodeValues::U32(values) => pack_map(len, values, test),
        }
    }
}

/// One side of an elementwise operation, converted to the operation's type.
struct Operand<T> {
    side: Side<T>,
    validity: Option<Bitmap>,
}

enum Side<T> {
    Array(Buffer<T>),
    /// A literal, or `None` for its `NA`.
    Scalar(Option<T>),
}

impl<T: Copy + Default> Side<T> {
    fn get(&self, row: usize) -> T {
        match self {
            Side::Array(values) => values.get(row).copied().unwrap_or_default(),
            Side::Scalar(value) => value.unwrap_or_default(),
        }
    }
}

impl Operand<i32> {
    fn into_value(self) -> Value {
        match self.side {
            Side::Array(values) => Value::Vector(Vector::Integer {
                values,
                validity: self.validity,
            }),
            Side::Scalar(value) => Value::Scalar(Scalar::Integer(value)),
        }
    }
}

impl Operand<f64> {
    fn into_value(self) -> Value {
        match self.side {
            Side::Array(values) => Value::Vector(Vector::Double {
                values,
                validity: self.validity,
            }),
            Side::Scalar(value) => Value::Scalar(Scalar::Double(value)),
        }
    }
}

impl<T> Operand<T> {
    fn is_na_scalar(&self) -> bool {
        matches!(self.side, Side::Scalar(None))
    }
}

/// A logical or integer value as integers. A double is truncated toward zero, and one that is
/// `NaN` or out of range becomes `NA`.
fn integers(value: Value) -> Option<Operand<i32>> {
    Some(match value {
        Value::Scalar(Scalar::Logical(value)) => Operand {
            side: Side::Scalar(value.map(i32::from)),
            validity: None,
        },
        Value::Scalar(Scalar::Integer(value)) => Operand {
            side: Side::Scalar(value),
            validity: None,
        },
        Value::Scalar(Scalar::Double(value)) => Operand {
            side: Side::Scalar(value.and_then(truncate)),
            validity: None,
        },
        Value::Vector(Vector::Logical { values, validity }) => Operand {
            side: Side::Array(Buffer::from(
                values.iter().map(i32::from).collect::<Vec<_>>(),
            )),
            validity,
        },
        Value::Vector(Vector::Integer { values, validity }) => Operand {
            side: Side::Array(values),
            validity,
        },
        Value::Vector(Vector::Double { values, validity }) => {
            let truncated = map_values(&values, |value| truncate(value).unwrap_or(i32::MIN));
            let validity = mark_na(&truncated, validity);
            Operand {
                side: Side::Array(Buffer::from(truncated)),
                validity,
            }
        }
    })
}

fn truncate(value: f64) -> Option<i32> {
    let truncated = value.trunc();
    (truncated > f64::from(i32::MIN) && truncated <= f64::from(i32::MAX))
        .then_some(truncated as i32)
}

fn doubles(value: Value) -> Option<Operand<f64>> {
    Some(match value {
        Value::Scalar(Scalar::Logical(value)) => Operand {
            side: Side::Scalar(value.map(|value| f64::from(u8::from(value)))),
            validity: None,
        },
        Value::Scalar(Scalar::Integer(value)) => Operand {
            side: Side::Scalar(value.map(f64::from)),
            validity: None,
        },
        Value::Scalar(Scalar::Double(value)) => Operand {
            side: Side::Scalar(value),
            validity: None,
        },
        Value::Vector(Vector::Logical { values, validity }) => Operand {
            side: Side::Array(Buffer::from(
                values
                    .iter()
                    .map(|value| f64::from(u8::from(value)))
                    .collect::<Vec<_>>(),
            )),
            validity,
        },
        Value::Vector(Vector::Integer { values, validity }) => Operand {
            side: Side::Array(Buffer::from(map_values(&values, f64::from))),
            validity,
        },
        Value::Vector(Vector::Double { values, validity }) => Operand {
            side: Side::Array(values),
            validity,
        },
    })
}

/// A logical operand as bits: a number is `TRUE` unless it is zero, and `NaN` is `NA`.
struct Logicals {
    values: Bitmap,
    validity: Option<Bitmap>,
}

fn logicals(value: Value, len: usize) -> Option<Logicals> {
    let vector = match value {
        Value::Scalar(Scalar::Double(Some(value))) if value.is_nan() => {
            Vector::null(ColumnType::Logical, len)?
        }
        Value::Scalar(Scalar::Double(value)) => {
            Value::Scalar(Scalar::Logical(value.map(|value| value != 0.0))).into_vector(len)?
        }
        Value::Scalar(Scalar::Integer(value)) => {
            Value::Scalar(Scalar::Logical(value.map(|value| value != 0))).into_vector(len)?
        }
        other => other.into_vector(len)?,
    };
    Some(match vector {
        Vector::Logical { values, validity } => Logicals { values, validity },
        Vector::Integer { values, validity } => Logicals {
            values: pack_map(len, &values, |value| value != 0),
            validity,
        },
        Vector::Double { values, validity } => {
            let nan = pack_map(len, &values, f64::is_nan);
            let validity = if nan.set_bits() > 0 {
                and(validity.as_ref(), Some(&!&nan))
            } else {
                validity
            };
            Logicals {
                values: pack_map(len, &values, |value| value != 0.0),
                validity,
            }
        }
    })
}

fn not(operand: Logicals) -> Value {
    Value::Vector(Vector::Logical {
        values: !&operand.values,
        validity: operand.validity,
    })
}

/// R's `is.na`, which is also true for `NaN`.
fn is_na(value: Value, len: usize) -> Value {
    match value {
        Value::Scalar(Scalar::Double(Some(value))) => {
            Value::Scalar(Scalar::Logical(Some(value.is_nan())))
        }
        Value::Scalar(scalar) => Value::Scalar(Scalar::Logical(Some(scalar.is_na()))),
        Value::Vector(vector) => {
            let missing = match vector.validity() {
                Some(validity) => !validity,
                None => Bitmap::new_zeroed(len),
            };
            let values = match &vector {
                Vector::Double { values, .. } => &missing | &pack_map(len, values, f64::is_nan),
                _ => missing,
            };
            Value::Vector(Vector::Logical {
                values,
                validity: None,
            })
        }
    }
}

/// `&` and `|` with R's three-valued logic: `NA & FALSE` is `FALSE` and `NA | TRUE` is `TRUE`.
fn kleene(op: BinaryOp, left: Logicals, right: Logicals) -> Value {
    let and_op = op == BinaryOp::And;
    let values = if and_op {
        &left.values & &right.values
    } else {
        &left.values | &right.values
    };
    let validity = match (&left.validity, &right.validity) {
        (None, None) => None,
        (left_validity, right_validity) => {
            let all = Bitmap::new_with_value(true, values.len());
            let left_valid = left_validity.as_ref().unwrap_or(&all);
            let right_valid = right_validity.as_ref().unwrap_or(&all);
            // A side that is known and decides the result makes the result known.
            let (left_decides, right_decides) = if and_op {
                (left_valid & &!&left.values, right_valid & &!&right.values)
            } else {
                (left_valid & &left.values, right_valid & &right.values)
            };
            Some(&(&(left_valid & right_valid) | &left_decides) | &right_decides)
        }
    };
    Value::Vector(Vector::Logical { values, validity })
}

fn compare<T>(op: BinaryOp, left: Operand<T>, right: Operand<T>, len: usize) -> Option<Value>
where
    T: Copy + PartialOrd + Send + Sync + Default + IsNan,
{
    if left.is_na_scalar() || right.is_na_scalar() {
        return Some(Value::Vector(Vector::null(ColumnType::Logical, len)?));
    }
    let values = match op {
        BinaryOp::Equal => pack_zip(len, &left.side, &right.side, |lhs, rhs| lhs == rhs),
        BinaryOp::NotEqual => pack_zip(len, &left.side, &right.side, |lhs, rhs| lhs != rhs),
        BinaryOp::Less => pack_zip(len, &left.side, &right.side, |lhs, rhs| lhs < rhs),
        BinaryOp::LessEqual => pack_zip(len, &left.side, &right.side, |lhs, rhs| lhs <= rhs),
        BinaryOp::Greater => pack_zip(len, &left.side, &right.side, |lhs, rhs| lhs > rhs),
        _ => pack_zip(len, &left.side, &right.side, |lhs, rhs| lhs >= rhs),
    };
    let mut validity = and(left.validity.as_ref(), right.validity.as_ref());
    // Any comparison with `NaN` is `NA` in R.
    if T::CAN_BE_NAN && (side_has_nan(&left.side) || side_has_nan(&right.side)) {
        let nan = pack_zip(len, &left.side, &right.side, |lhs, rhs| {
            lhs.is_nan() || rhs.is_nan()
        });
        validity = and(validity.as_ref(), Some(&!&nan));
    }
    Some(Value::Vector(Vector::Logical { values, validity }))
}

pub(crate) trait IsNan {
    const CAN_BE_NAN: bool;
    fn is_nan(&self) -> bool;
}

impl IsNan for i32 {
    const CAN_BE_NAN: bool = false;
    fn is_nan(&self) -> bool {
        false
    }
}

impl IsNan for f64 {
    const CAN_BE_NAN: bool = true;
    fn is_nan(&self) -> bool {
        f64::is_nan(*self)
    }
}

fn side_has_nan<T: Copy + IsNan + Sync>(side: &Side<T>) -> bool {
    match side {
        Side::Array(values) => any(values, |value| value.is_nan()),
        Side::Scalar(value) => value.is_some_and(|value| value.is_nan()),
    }
}

/// R's integer arithmetic: a result outside the integer range is `NA`, as is a division or a
/// remainder by zero.
fn integer_arithmetic(
    op: BinaryOp,
    left: Operand<i32>,
    right: Operand<i32>,
    len: usize,
) -> Option<Value> {
    fn checked(value: i64) -> i32 {
        if value > i64::from(i32::MAX) || value < -i64::from(i32::MAX) {
            i32::MIN
        } else {
            value as i32
        }
    }
    let scalar = matches!(
        (&left.side, &right.side),
        (Side::Scalar(_), Side::Scalar(_))
    );
    if left.is_na_scalar() || right.is_na_scalar() {
        return Some(if scalar {
            Value::Scalar(Scalar::Integer(None))
        } else {
            Value::Vector(Vector::null(ColumnType::Integer, len)?)
        });
    }
    let apply = |lhs: i32, rhs: i32| match op {
        BinaryOp::Add => checked(i64::from(lhs) + i64::from(rhs)),
        BinaryOp::Subtract => checked(i64::from(lhs) - i64::from(rhs)),
        BinaryOp::Multiply => checked(i64::from(lhs) * i64::from(rhs)),
        BinaryOp::IntegerDivide if rhs == 0 => i32::MIN,
        BinaryOp::IntegerDivide => {
            let quotient = lhs.wrapping_div(rhs);
            if lhs.wrapping_rem(rhs) != 0 && ((lhs < 0) != (rhs < 0)) {
                quotient - 1
            } else {
                quotient
            }
        }
        BinaryOp::Modulo if rhs == 0 => i32::MIN,
        BinaryOp::Modulo => {
            let remainder = lhs.wrapping_rem(rhs);
            if remainder != 0 && ((remainder < 0) != (rhs < 0)) {
                remainder + rhs
            } else {
                remainder
            }
        }
        _ => i32::MIN,
    };
    if !matches!(
        op,
        BinaryOp::Add
            | BinaryOp::Subtract
            | BinaryOp::Multiply
            | BinaryOp::IntegerDivide
            | BinaryOp::Modulo
    ) {
        return None;
    }
    if scalar {
        let value = apply(left.side.get(0), right.side.get(0));
        return Some(Value::Scalar(Scalar::Integer(
            (value != i32::MIN).then_some(value),
        )));
    }
    let values = match op {
        BinaryOp::Add => zip_map(len, &left.side, &right.side, |lhs, rhs| {
            checked(i64::from(lhs) + i64::from(rhs))
        }),
        BinaryOp::Subtract => zip_map(len, &left.side, &right.side, |lhs, rhs| {
            checked(i64::from(lhs) - i64::from(rhs))
        }),
        BinaryOp::Multiply => zip_map(len, &left.side, &right.side, |lhs, rhs| {
            checked(i64::from(lhs) * i64::from(rhs))
        }),
        _ => zip_map(len, &left.side, &right.side, apply),
    };
    let validity = mark_na(
        &values,
        and(left.validity.as_ref(), right.validity.as_ref()),
    );
    Some(Value::Vector(Vector::Integer {
        values: Buffer::from(values),
        validity,
    }))
}

fn double_arithmetic(
    op: BinaryOp,
    left: Operand<f64>,
    right: Operand<f64>,
    len: usize,
) -> Option<Value> {
    let scalar = matches!(
        (&left.side, &right.side),
        (Side::Scalar(_), Side::Scalar(_))
    );
    let apply = |lhs: f64, rhs: f64| match op {
        BinaryOp::Add => lhs + rhs,
        BinaryOp::Subtract => lhs - rhs,
        BinaryOp::Multiply => lhs * rhs,
        BinaryOp::Divide => lhs / rhs,
        // `1^NaN` and `NaN^0` are 1 in R. `powf` gives NaN for a signaling NaN such as the bits
        // of R's `NA_real_`, which a null slot may still hold, so both cases are decided here.
        BinaryOp::Power if lhs == 1.0 || rhs == 0.0 => 1.0,
        BinaryOp::Power => lhs.powf(rhs),
        BinaryOp::IntegerDivide => integer_divide(lhs, rhs),
        BinaryOp::Modulo => modulo(lhs, rhs),
        _ => f64::NAN,
    };
    if !matches!(
        op,
        BinaryOp::Add
            | BinaryOp::Subtract
            | BinaryOp::Multiply
            | BinaryOp::Divide
            | BinaryOp::Power
            | BinaryOp::IntegerDivide
            | BinaryOp::Modulo
    ) {
        return None;
    }
    // A known side may decide the result whatever the other holds: `NA^0` and `1^NA` are 1 in R,
    // and `NA %% 0` is `NaN`.
    let decides = |side: &Side<f64>, validity: &Option<Bitmap>, decides: fn(f64) -> bool| match side
    {
        Side::Scalar(Some(value)) => Some(Bitmap::new_with_value(decides(*value), len)),
        Side::Scalar(None) => Some(Bitmap::new_zeroed(len)),
        Side::Array(values) => {
            let hits = pack_map(len, values, decides);
            Some(match validity {
                Some(validity) => &hits & validity,
                None => hits,
            })
        }
    };
    if scalar {
        let (lhs, rhs) = match (&left.side, &right.side) {
            (Side::Scalar(lhs), Side::Scalar(rhs)) => (*lhs, *rhs),
            _ => return None,
        };
        let value = match (lhs, rhs) {
            (Some(lhs), Some(rhs)) => Some(apply(lhs, rhs)),
            (Some(lhs), None) if op == BinaryOp::Power && lhs == 1.0 => Some(1.0),
            (None, Some(rhs)) if op == BinaryOp::Power && rhs == 0.0 => Some(1.0),
            (None, Some(rhs)) if op == BinaryOp::Modulo && rhs == 0.0 => Some(f64::NAN),
            _ => None,
        };
        return Some(Value::Scalar(Scalar::Double(value)));
    }
    let any_na = left.is_na_scalar()
        || right.is_na_scalar()
        || left.validity.is_some()
        || right.validity.is_some();
    let validity = if !any_na {
        None
    } else {
        let all = Bitmap::new_with_value(true, len);
        let side_validity = |operand: &Operand<f64>| match &operand.side {
            Side::Scalar(None) => Bitmap::new_zeroed(len),
            _ => operand.validity.clone().unwrap_or_else(|| all.clone()),
        };
        let both = &side_validity(&left) & &side_validity(&right);
        if op == BinaryOp::Power {
            let one = decides(&left.side, &left.validity, |value| value == 1.0)?;
            let zero = decides(&right.side, &right.validity, |value| value == 0.0)?;
            Some(&(&both | &one) | &zero)
        } else if op == BinaryOp::Modulo {
            let zero = decides(&right.side, &right.validity, |value| value == 0.0)?;
            Some(&both | &zero)
        } else {
            Some(both)
        }
    };
    let values = match op {
        BinaryOp::Add => zip_map(len, &left.side, &right.side, |lhs, rhs| lhs + rhs),
        BinaryOp::Subtract => zip_map(len, &left.side, &right.side, |lhs, rhs| lhs - rhs),
        BinaryOp::Multiply => zip_map(len, &left.side, &right.side, |lhs, rhs| lhs * rhs),
        BinaryOp::Divide => zip_map(len, &left.side, &right.side, |lhs, rhs| lhs / rhs),
        _ => zip_map(len, &left.side, &right.side, apply),
    };
    Some(Value::Vector(Vector::Double {
        values: Buffer::from(values),
        validity,
    }))
}

/// `a %/% b` on doubles, bit for bit as R computes it: `floor(a / b)` in doubles, corrected by
/// `floor((a - floor(a / b) * b) / b)` computed in x87 extended precision, so that
/// `a == modulo(a, b) + b * integer_divide(a, b)` up to rounding, as `?Arithmetic` guarantees.
/// A zero divisor, a `NaN` operand and a quotient beyond 2^63, whose fractional part extended
/// precision cannot hold, give the plain quotient.
pub(crate) fn integer_divide(a: f64, b: f64) -> f64 {
    if let Some((_, quotient)) = whole_division(a, b) {
        return quotient as f64;
    }
    let quotient = a / b;
    if b == 0.0 || !quotient.is_finite() || quotient.abs() > EXACT_QUOTIENT_LIMIT {
        return quotient;
    }
    // A quotient below one floors to 0 or -1 by its sign alone. One that underflowed to zero
    // has lost its sign, so the operands' signs decide.
    if quotient.abs() < 1.0 {
        let negative = quotient < 0.0 || ((a < 0.0) != (b < 0.0) && a != 0.0);
        return if negative { -1.0 } else { 0.0 };
    }
    let whole = Extended::from(quotient.floor());
    let divisor = Extended::from(b);
    let rough = subtract(Extended::from(a), multiply(whole, divisor));
    add(whole, floor(divide(rough, divisor))).to_f64()
}

/// 2^63: a quotient above it has no fractional part in the extended precision R corrects
/// `%/%` in, so R returns the quotient itself.
const EXACT_QUOTIENT_LIMIT: f64 = 9_223_372_036_854_775_808.0;

/// The floored remainder and quotient for whole numbers below 2^53, where 64-bit integer
/// division is exact and agrees with R's extended-precision steps, so the common case skips
/// them. A zero result is `+0`, as R's difference of two equal products and its constant zero
/// for a quotient below one are.
fn whole_division(a: f64, b: f64) -> Option<(i64, i64)> {
    const LIMIT: f64 = 9_007_199_254_740_992.0;
    // The cast saturates and maps NaN to zero, so comparing back rejects every operand that is
    // not a whole number an `i64` holds.
    let (dividend, divisor) = (a as i64, b as i64);
    if dividend as f64 != a
        || divisor as f64 != b
        || divisor == 0
        || a.abs() >= LIMIT
        || b.abs() >= LIMIT
    {
        return None;
    }
    let (remainder, quotient) = (dividend % divisor, dividend / divisor);
    Some(if remainder != 0 && (remainder < 0) != (divisor < 0) {
        (remainder + divisor, quotient - 1)
    } else {
        (remainder, quotient)
    })
}

/// A finite positive double as `significand * 2^power`, with bit 52 of the significand set.
fn significand(value: f64) -> (u64, i32) {
    const FRACTION: u64 = (1 << 52) - 1;
    let bits = value.to_bits();
    let biased = (bits >> 52) as i32;
    if biased == 0 {
        let fraction = bits & FRACTION;
        let normalize = fraction.leading_zeros() - 11;
        (fraction << normalize, -1074 - normalize as i32)
    } else {
        (bits & FRACTION | 1 << 52, biased - 1075)
    }
}

/// `a %% b` on doubles, bit for bit as R computes it. R subtracts `floor(a / b) * b` from `a`
/// in x87 extended precision (a 64-bit significand), then corrects the difference once by
/// `floor(difference / b) * b`, rounding each step to 64 bits and the result to a double. That
/// is exact for whole numbers below 2^53 and drifts from the exact remainder for large quotients
/// (`1e308 %% 5` is 0, where the exact remainder is 1), and the table gives R's value.
/// A zero divisor, an infinite dividend or an infinite quotient gives `NaN`.
pub(crate) fn modulo(a: f64, b: f64) -> f64 {
    if b == 0.0 {
        return f64::NAN;
    }
    if let Some((remainder, _)) = whole_division(a, b) {
        return remainder as f64;
    }
    if a.is_nan() || b.is_nan() {
        // R gives `NA` when either side is `NA`, on either side of a `NaN`, because the x87 unit
        // it computes `%%` with keeps the NaN with the larger payload.
        let chosen = if is_na_real(b) || !a.is_nan() { b } else { a };
        return f64::from_bits(chosen.to_bits() | QUIET_NAN_BIT);
    }
    if a.is_infinite() {
        return f64::NAN;
    }
    // A divisor beyond 2^63 that is at least the dividend leaves no fraction for extended
    // precision to resolve, so R decides by the signs alone, and an infinite divisor lands here.
    if b.abs() > EXACT_QUOTIENT_LIMIT && a.abs() <= b.abs() {
        return if a.abs() == b.abs() {
            0.0
        } else if (a < 0.0) != (b < 0.0) && a != 0.0 {
            a + b
        } else {
            a
        };
    }
    // A quotient that overflows makes `%/%` infinite, and the remainder then means nothing.
    let quotient = a / b;
    if quotient.is_infinite() {
        return f64::NAN;
    }
    let divisor = Extended::from(b);
    let rough = subtract(
        Extended::from(a),
        multiply(Extended::from(quotient.floor()), divisor),
    );
    let correction = multiply(floor(divide(rough, divisor)), divisor);
    subtract(rough, correction).to_f64()
}

/// A finite value of x87 extended precision, `significand * 2^exponent`, with bit 63 of a nonzero
/// significand set. The exponent is unbounded, which x87's 15-bit exponent is for every value
/// `%%` computes from doubles.
#[derive(Clone, Copy, Debug)]
struct Extended {
    negative: bool,
    significand: u64,
    exponent: i32,
}

impl From<f64> for Extended {
    fn from(value: f64) -> Extended {
        if value == 0.0 {
            return Extended {
                negative: value.is_sign_negative(),
                significand: 0,
                exponent: 0,
            };
        }
        let (significand, power) = significand(value.abs());
        Extended {
            negative: value < 0.0,
            significand: significand << 11,
            exponent: power - 11,
        }
    }
}

impl Extended {
    /// The nearest double, ties to even, with gradual underflow below 2^-1022.
    fn to_f64(self) -> f64 {
        let sign = if self.negative { 1u64 << 63 } else { 0 };
        if self.significand == 0 {
            return f64::from_bits(sign);
        }
        // The power of two of the leading bit, and the bits below a double's 53 that rounding
        // drops: 11, and more for a subnormal, whose last bit is 2^-1074.
        let leading = self.exponent + 63;
        let dropped = if leading >= -1022 {
            11
        } else {
            11 + (-1022 - leading)
        };
        if dropped > 64 {
            return f64::from_bits(sign);
        }
        let wide = u128::from(self.significand);
        let mut kept = (wide >> dropped) as u64;
        let rest = wide & ((1u128 << dropped) - 1);
        let half = 1u128 << (dropped - 1);
        if rest > half || (rest == half && kept & 1 == 1) {
            kept += 1;
        }
        if leading < -1022 {
            // A subnormal that rounds up to 2^52 is the smallest normal, which these bits encode.
            return f64::from_bits(sign | kept);
        }
        let (kept, leading) = if kept == 1 << 53 {
            (1 << 52, leading + 1)
        } else {
            (kept, leading)
        };
        if leading > 1023 {
            return f64::from_bits(sign | f64::INFINITY.to_bits());
        }
        let biased = (leading + 1023) as u64;
        f64::from_bits(sign | biased << 52 | (kept & ((1 << 52) - 1)))
    }

    fn is_zero(self) -> bool {
        self.significand == 0
    }
}

/// `wide * 2^exponent`, plus a nonzero amount below its last bit when `sticky` is set, rounded
/// to 64 bits, ties to even.
fn round(negative: bool, wide: u128, exponent: i32, sticky: bool) -> Extended {
    if wide == 0 {
        return Extended {
            negative,
            significand: 0,
            exponent: 0,
        };
    }
    let shift = wide.leading_zeros();
    let wide = wide << shift;
    let mut significand = (wide >> 64) as u64;
    let rest = wide as u64;
    let mut exponent = exponent - shift as i32 + 64;
    const HALF: u64 = 1 << 63;
    if rest > HALF || (rest == HALF && (sticky || significand & 1 == 1)) {
        significand = significand.wrapping_add(1);
        if significand == 0 {
            significand = HALF;
            exponent += 1;
        }
    }
    Extended {
        negative,
        significand,
        exponent,
    }
}

fn multiply(left: Extended, right: Extended) -> Extended {
    let wide = u128::from(left.significand) * u128::from(right.significand);
    round(
        left.negative != right.negative,
        wide,
        left.exponent + right.exponent,
        false,
    )
}

fn divide(dividend: Extended, divisor: Extended) -> Extended {
    let negative = dividend.negative != divisor.negative;
    if dividend.is_zero() {
        return Extended {
            negative,
            ..dividend
        };
    }
    // Both significands have bit 63 set, so the quotient of the first shifted by 64 has 64 or 65
    // bits. With 64, one more bit from the remainder gives rounding its guard bit.
    let denominator = u128::from(divisor.significand);
    let numerator = u128::from(dividend.significand) << 64;
    let mut quotient = numerator / denominator;
    let mut remainder = numerator % denominator;
    let mut exponent = dividend.exponent - divisor.exponent - 64;
    if quotient >> 64 == 0 {
        remainder <<= 1;
        quotient <<= 1;
        if remainder >= denominator {
            remainder -= denominator;
            quotient |= 1;
        }
        exponent -= 1;
    }
    round(negative, quotient, exponent, remainder != 0)
}

fn subtract(left: Extended, right: Extended) -> Extended {
    add(
        left,
        Extended {
            negative: !right.negative,
            ..right
        },
    )
}

fn add(left: Extended, right: Extended) -> Extended {
    if left.is_zero() || right.is_zero() {
        return match (left.is_zero(), right.is_zero()) {
            (true, true) => Extended {
                negative: left.negative && right.negative,
                ..left
            },
            (true, false) => right,
            _ => left,
        };
    }
    let (larger, smaller) =
        if (left.exponent, left.significand) >= (right.exponent, right.significand) {
            (left, right)
        } else {
            (right, left)
        };
    // Bit 63 of each significand lands on bit 126, which leaves a bit for a carry and 63 guard
    // bits below; what the alignment shifts out of the smaller one only sets `sticky`.
    let big = u128::from(larger.significand) << 63;
    let distance = (larger.exponent - smaller.exponent) as u32;
    let small = u128::from(smaller.significand) << 63;
    let (aligned, sticky) = if distance >= 127 {
        (0, true)
    } else {
        (small >> distance, small & ((1u128 << distance) - 1) != 0)
    };
    let exponent = larger.exponent - 63;
    if larger.negative == smaller.negative {
        return round(larger.negative, big + aligned, exponent, sticky);
    }
    let difference = big - aligned;
    if difference == 0 && !sticky {
        return Extended {
            negative: false,
            significand: 0,
            exponent: 0,
        };
    }
    // The bits shifted out make the exact difference a little less than `difference`: one less
    // with a nonzero remainder, which `sticky` keeps.
    if sticky {
        round(larger.negative, difference - 1, exponent, true)
    } else {
        round(larger.negative, difference, exponent, false)
    }
}

/// The largest whole value at most `value`.
fn floor(value: Extended) -> Extended {
    if value.is_zero() || value.exponent >= 0 {
        return value;
    }
    let fraction_bits = (-value.exponent) as u32;
    if fraction_bits >= 64 {
        // Below one in magnitude.
        return Extended::from(if value.negative { -1.0 } else { 0.0 });
    }
    let mut whole = value.significand >> fraction_bits;
    let fraction = value.significand & ((1u64 << fraction_bits) - 1);
    if value.negative && fraction != 0 {
        whole += 1;
    }
    round(value.negative, u128::from(whole), 0, false)
}

/// The bit that makes a NaN quiet, which every arithmetic result carries.
const QUIET_NAN_BIT: u64 = 1 << 51;

fn unary_map<T, F>(operand: Operand<T>, len: usize, apply: F) -> Value
where
    T: Copy + Send + Sync + Default,
    F: Fn(T) -> T + Sync,
    Operand<T>: IntoValue,
{
    let side = match operand.side {
        Side::Scalar(value) => Side::Scalar(value.map(&apply)),
        Side::Array(values) => {
            let mapped = fill(len, |start, out| {
                let end = start + out.len();
                for (slot, value) in out.iter_mut().zip(&values[start..end]) {
                    slot.write(apply(*value));
                }
            });
            Side::Array(Buffer::from(mapped))
        }
    };
    Operand {
        side,
        validity: operand.validity,
    }
    .into_value()
}

trait IntoValue {
    fn into_value(self) -> Value;
}

impl IntoValue for Operand<i32> {
    fn into_value(self) -> Value {
        Operand::<i32>::into_value(self)
    }
}

impl IntoValue for Operand<f64> {
    fn into_value(self) -> Value {
        Operand::<f64>::into_value(self)
    }
}

/// `fifelse(test, yes, no)`: an `NA` test gives `NA`.
fn if_else(test: Logicals, yes: Vector, no: Vector, len: usize) -> Option<Value> {
    let all = Bitmap::new_with_value(true, len);
    let test_validity = test.validity.clone().unwrap_or_else(|| all.clone());
    let yes_validity = yes.validity().cloned().unwrap_or_else(|| all.clone());
    let no_validity = no.validity().cloned().unwrap_or_else(|| all.clone());
    let chosen = test.values.select(&yes_validity, &no_validity);
    let validity = &test_validity & &chosen;
    let validity = (validity.unset_bits() > 0).then_some(validity);
    Some(Value::Vector(match (yes, no) {
        (Vector::Logical { values: yes, .. }, Vector::Logical { values: no, .. }) => {
            Vector::Logical {
                values: test.values.select(&yes, &no),
                validity,
            }
        }
        (Vector::Integer { values: yes, .. }, Vector::Integer { values: no, .. }) => {
            Vector::Integer {
                values: Buffer::from(select_values(&test.values, &yes, &no)),
                validity,
            }
        }
        (Vector::Double { values: yes, .. }, Vector::Double { values: no, .. }) => Vector::Double {
            values: Buffer::from(select_values(&test.values, &yes, &no)),
            validity,
        },
        _ => return None,
    }))
}

fn select_values<T: Copy + Send + Sync>(test: &Bitmap, yes: &[T], no: &[T]) -> Vec<T> {
    let len = test.len();
    fill(len, |start, out| {
        for (offset, slot) in out.iter_mut().enumerate() {
            let row = start + offset;
            slot.write(if test.get_bit(row) { yes[row] } else { no[row] });
        }
    })
}

/// The rows a logical filter selects: `TRUE` and not `NA`.
pub(crate) fn selected_rows(filter: Value, len: usize) -> Option<Vec<u32>> {
    let filter = logicals(filter, len)?;
    let selected = match &filter.validity {
        Some(validity) => &filter.values & validity,
        None => filter.values,
    };
    u32::try_from(len).ok()?;
    let mut parts = chunks(len, |rows| {
        let start = rows.start;
        let part = selected.clone().sliced(start, rows.len());
        part.true_idx_iter()
            .map(|offset| (start + offset) as u32)
            .collect::<Vec<u32>>()
    });
    Some(match parts.len() {
        1 => parts.swap_remove(0),
        _ => parts.concat(),
    })
}

/// Whether [`scatter`] can write `value` into `rows` rows of a column stored as `dtype`: the
/// types match, and a vector holds one element per row. A caller checks this before it moves a
/// column out of its table, so a value that does not fit leaves the table whole.
pub(crate) fn scatters(dtype: &DataType, rows: usize, value: &Value) -> bool {
    match (dtype, value) {
        (DataType::Int32, Value::Scalar(Scalar::Integer(_)))
        | (DataType::Float64, Value::Scalar(Scalar::Double(_)))
        | (DataType::Boolean, Value::Scalar(Scalar::Logical(_))) => true,
        (DataType::Int32, Value::Vector(Vector::Integer { values, .. })) => values.len() == rows,
        (DataType::Float64, Value::Vector(Vector::Double { values, .. })) => values.len() == rows,
        (DataType::Boolean, Value::Vector(Vector::Logical { values, .. })) => values.len() == rows,
        _ => false,
    }
}

/// Writes `value` (one per row of `rows`, or a scalar) into `column` at `rows`. The column's
/// buffer is reused when nothing else shares it, so a 1% update costs 1% of the column. `value`
/// must already have the column's type.
pub(crate) fn scatter(column: Column, rows: &[u32], value: Value) -> Result<Column> {
    let name = column.name().clone();
    let len = column.len();
    let mismatch = || Error::Query(format!("cannot write into column `{name}`"));
    let dtype = column.dtype().clone();
    let value_validity = |offset: usize| match &value {
        Value::Scalar(scalar) => !scalar.is_na(),
        Value::Vector(vector) => vector
            .validity()
            .is_none_or(|validity| validity.get_bit(offset)),
    };
    let value_has_na = match &value {
        Value::Scalar(scalar) => scalar.is_na(),
        Value::Vector(vector) => vector.validity().is_some(),
    };
    let update_validity = |validity: Option<Bitmap>| -> Option<Bitmap> {
        if validity.is_none() && !value_has_na {
            return None;
        }
        let mut bits = match validity {
            Some(validity) => validity.make_mut(),
            None => {
                let mut bits = MutableBitmap::with_capacity(len);
                bits.extend_constant(len, true);
                bits
            }
        };
        for (offset, row) in rows.iter().enumerate() {
            bits.set(*row as usize, value_validity(offset));
        }
        let bits: Bitmap = bits.into();
        (bits.unset_bits() > 0).then_some(bits)
    };
    match (&dtype, &value) {
        (
            DataType::Int32,
            Value::Scalar(Scalar::Integer(_)) | Value::Vector(Vector::Integer { .. }),
        ) => {
            let (values, validity) = take_primitive::<Int32Type>(column);
            let mut values = values.into_mut().right_or_else(|buffer| buffer.to_vec());
            match &value {
                Value::Scalar(Scalar::Integer(scalar)) => {
                    let scalar = scalar.unwrap_or(0);
                    scatter_values(&mut values, rows, |_| scalar);
                }
                Value::Vector(Vector::Integer {
                    values: written, ..
                }) if written.len() == rows.len() => {
                    scatter_values(&mut values, rows, |offset| written[offset]);
                }
                _ => return Err(mismatch()),
            }
            let validity = update_validity(validity);
            Ok(Vector::Integer {
                values: Buffer::from(values),
                validity,
            }
            .into_column(name))
        }
        (
            DataType::Float64,
            Value::Scalar(Scalar::Double(_)) | Value::Vector(Vector::Double { .. }),
        ) => {
            let (values, validity) = take_primitive::<Float64Type>(column);
            let mut values = values.into_mut().right_or_else(|buffer| buffer.to_vec());
            match &value {
                Value::Scalar(Scalar::Double(scalar)) => {
                    let scalar = scalar.unwrap_or(0.0);
                    scatter_values(&mut values, rows, |_| scalar);
                }
                Value::Vector(Vector::Double {
                    values: written, ..
                }) if written.len() == rows.len() => {
                    scatter_values(&mut values, rows, |offset| written[offset]);
                }
                _ => return Err(mismatch()),
            }
            let validity = update_validity(validity);
            Ok(Vector::Double {
                values: Buffer::from(values),
                validity,
            }
            .into_column(name))
        }
        (
            DataType::Boolean,
            Value::Scalar(Scalar::Logical(_)) | Value::Vector(Vector::Logical { .. }),
        ) => {
            let chunked: BooleanChunked = column
                .take_materialized_series()
                .take_inner::<BooleanType>();
            let chunked = chunked.rechunk().into_owned();
            let (values, validity) = match chunked.downcast_into_iter().next() {
                Some(array) => {
                    let (_, values, validity) = array.into_inner();
                    (values, validity)
                }
                None => (Bitmap::new(), None),
            };
            let mut values = values.make_mut();
            for (offset, row) in rows.iter().enumerate() {
                let written = match &value {
                    Value::Scalar(Scalar::Logical(scalar)) => scalar.unwrap_or(false),
                    Value::Vector(Vector::Logical { values, .. }) => values.get_bit(offset),
                    _ => return Err(mismatch()),
                };
                values.set(*row as usize, written);
            }
            let validity = update_validity(validity);
            Ok(Vector::Logical {
                values: values.into(),
                validity,
            }
            .into_column(name))
        }
        _ => Err(mismatch()),
    }
}

/// Writes `written(offset)` into `values[rows[offset]]` for every offset. A long, strictly
/// ascending row list is written in parallel: the rows are cut into runs, and each run writes
/// into the stretch of `values` from its first row up to the next run's first row, which no
/// other run touches.
fn scatter_values<T: Copy + Send>(
    values: &mut [T],
    rows: &[u32],
    written: impl Fn(usize) -> T + Sync,
) {
    let serial = |values: &mut [T], base: usize, start: usize, rows: &[u32]| {
        for (offset, row) in rows.iter().enumerate() {
            values[*row as usize - base] = written(start + offset);
        }
    };
    // A row past the end fails the serial loop's bounds check, which is the failure to keep: cut
    // into runs, the rows after it would be skipped without a word.
    let in_range = rows
        .last()
        .is_some_and(|last| (*last as usize) < values.len());
    if rows.len() < PARALLEL_ROWS || !in_range || !rows.is_sorted_by(|left, right| left < right) {
        return serial(values, 0, 0, rows);
    }
    let mut runs = Vec::with_capacity(rows.len().div_ceil(CHUNK_ROWS));
    let mut rest = values;
    let mut base = 0;
    for (index, run) in rows.chunks(CHUNK_ROWS).enumerate() {
        let next = rows
            .get((index + 1) * CHUNK_ROWS)
            .map_or(base + rest.len(), |row| *row as usize);
        // The rows ascend and the last one is in range, so every run's first row is too.
        let (stretch, after) = rest.split_at_mut(next - base);
        runs.push((stretch, base, index * CHUNK_ROWS, run));
        rest = after;
        base = next;
    }
    THREAD_POOL.install(|| {
        runs.into_par_iter()
            .for_each(|(stretch, base, start, run)| serial(stretch, base, start, run));
    });
}

/// A numeric column's values and validity, owned: unshared buffers stay unshared, so the caller
/// can write into them.
fn take_primitive<T>(column: Column) -> (Buffer<T::Native>, Option<Bitmap>)
where
    T: polars::prelude::PolarsNumericType,
{
    let chunked: ChunkedArray<T> = column.take_materialized_series().take_inner::<T>();
    let chunked = if chunked.chunks().len() > 1 {
        chunked.rechunk().into_owned()
    } else {
        chunked
    };
    match chunked.downcast_into_iter().next() {
        Some(array) => {
            let (_, values, validity) = array.into_inner();
            (values, validity)
        }
        None => (Buffer::from(Vec::new()), None),
    }
}

/// One value per row, computed by `value`.
pub(crate) fn fill_rows<R: Send>(length: usize, value: impl Fn(usize) -> R + Sync) -> Vec<R> {
    fill(length, |start, out| {
        for (offset, slot) in out.iter_mut().enumerate() {
            slot.write(value(start + offset));
        }
    })
}

/// What `run` gives for each of `count` tasks, in their order. The tasks share the work of `rows`
/// rows: they run in parallel, or one after another on the calling thread when the rows are too
/// few to pay for that.
pub(crate) fn tasks<R: Send>(
    rows: usize,
    count: usize,
    run: impl Fn(usize) -> R + Send + Sync,
) -> Vec<R> {
    if rows < PARALLEL_ROWS {
        (0..count).map(run).collect()
    } else {
        THREAD_POOL.install(|| (0..count).into_par_iter().map(run).collect())
    }
}

/// What `run` gives for each chunk of `rows` rows, in their order, as [`tasks`] runs them.
pub(crate) fn chunks<R: Send>(rows: usize, run: impl Fn(Range<usize>) -> R + Sync) -> Vec<R> {
    tasks(rows, rows.div_ceil(CHUNK_ROWS), |chunk| {
        run(chunk * CHUNK_ROWS..((chunk + 1) * CHUNK_ROWS).min(rows))
    })
}

/// Hands `update` each chunk of `values` with the row it starts at, in parallel when the values
/// are many. No chunk is empty.
pub(crate) fn update_chunks<T: Send>(values: &mut [T], update: impl Fn(usize, &mut [T]) + Sync) {
    if values.is_empty() {
        return;
    }
    if values.len() < PARALLEL_ROWS {
        update(0, values);
    } else {
        THREAD_POOL.install(|| {
            values
                .par_chunks_mut(CHUNK_ROWS)
                .enumerate()
                .for_each(|(index, chunk)| update(index * CHUNK_ROWS, chunk));
        });
    }
}

/// Sorts the values, in parallel when they are many.
pub(crate) fn sort<T: Ord + Send>(values: &mut [T]) {
    if values.len() < PARALLEL_ROWS {
        values.sort_unstable();
    } else {
        THREAD_POOL.install(|| values.par_sort_unstable());
    }
}

/// Builds a vector of `len` elements in parallel chunks: `write(start, out)` fills the elements
/// from `start` on.
pub(crate) fn fill<R: Send>(
    len: usize,
    write: impl Fn(usize, &mut [MaybeUninit<R>]) + Sync,
) -> Vec<R> {
    let mut out = Vec::with_capacity(len);
    let spare = &mut out.spare_capacity_mut()[..len];
    if len < PARALLEL_ROWS {
        write(0, spare);
    } else {
        THREAD_POOL.install(|| {
            spare
                .par_chunks_mut(CHUNK_ROWS)
                .enumerate()
                .for_each(|(index, chunk)| write(index * CHUNK_ROWS, chunk));
        });
    }
    // SAFETY: every element in `0..len` was written: the chunks cover the spare capacity.
    unsafe { out.set_len(len) };
    out
}

fn map_values<T: Copy + Sync, R: Send>(values: &[T], apply: impl Fn(T) -> R + Sync) -> Vec<R> {
    fill(values.len(), |start, out| {
        let end = start + out.len();
        for (slot, value) in out.iter_mut().zip(&values[start..end]) {
            slot.write(apply(*value));
        }
    })
}

fn zip_map<T, R>(
    len: usize,
    left: &Side<T>,
    right: &Side<T>,
    apply: impl Fn(T, T) -> R + Sync,
) -> Vec<R>
where
    T: Copy + Sync + Send + Default,
    R: Send,
{
    fill(len, |start, out| {
        let end = start + out.len();
        match (left, right) {
            (Side::Array(lhs), Side::Array(rhs)) => {
                for ((slot, lhs), rhs) in out.iter_mut().zip(&lhs[start..end]).zip(&rhs[start..end])
                {
                    slot.write(apply(*lhs, *rhs));
                }
            }
            (Side::Array(lhs), Side::Scalar(rhs)) => {
                let rhs = rhs.unwrap_or_default();
                for (slot, lhs) in out.iter_mut().zip(&lhs[start..end]) {
                    slot.write(apply(*lhs, rhs));
                }
            }
            (Side::Scalar(lhs), Side::Array(rhs)) => {
                let lhs = lhs.unwrap_or_default();
                for (slot, rhs) in out.iter_mut().zip(&rhs[start..end]) {
                    slot.write(apply(lhs, *rhs));
                }
            }
            (Side::Scalar(lhs), Side::Scalar(rhs)) => {
                let (lhs, rhs) = (lhs.unwrap_or_default(), rhs.unwrap_or_default());
                for slot in out.iter_mut() {
                    slot.write(apply(lhs, rhs));
                }
            }
        }
    })
}

/// Packs one bit per row, eight rows per byte, in parallel: `write(start_row, bytes)` fills the
/// bytes covering the rows from `start_row` on.
fn pack(len: usize, write: impl Fn(usize, &mut [MaybeUninit<u8>]) + Sync) -> Bitmap {
    let bytes = fill(len.div_ceil(8), |start_byte, out| {
        write(start_byte * 8, out)
    });
    Bitmap::from_u8_vec(bytes, len)
}

/// Packs `test` of each value into `out`, eight values per byte. Full bytes come from fixed
/// eight-value arrays, which LLVM unrolls into branch-free compares; a loop over a slice of
/// unknown length compiles to one branch per bit and runs several times slower.
fn pack_into<T: Copy>(out: &mut [MaybeUninit<u8>], values: &[T], test: impl Fn(T) -> bool) {
    let (chunks, rest) = values.as_chunks::<8>();
    for (slot, chunk) in out.iter_mut().zip(chunks) {
        let mut byte = 0u8;
        for (bit, value) in chunk.iter().enumerate() {
            byte |= u8::from(test(*value)) << bit;
        }
        slot.write(byte);
    }
    if let Some(slot) = out.get_mut(chunks.len())
        && !rest.is_empty()
    {
        let mut byte = 0u8;
        for (bit, value) in rest.iter().enumerate() {
            byte |= u8::from(test(*value)) << bit;
        }
        slot.write(byte);
    }
}

/// [`pack_into`] for a test of two equally long slices, value by value.
fn pack_pairs<T: Copy>(
    out: &mut [MaybeUninit<u8>],
    lhs: &[T],
    rhs: &[T],
    test: impl Fn(T, T) -> bool,
) {
    let (left, left_rest) = lhs.as_chunks::<8>();
    let (right, right_rest) = rhs.as_chunks::<8>();
    for ((slot, lhs), rhs) in out.iter_mut().zip(left).zip(right) {
        let mut byte = 0u8;
        for (bit, (lhs, rhs)) in lhs.iter().zip(rhs).enumerate() {
            byte |= u8::from(test(*lhs, *rhs)) << bit;
        }
        slot.write(byte);
    }
    if let Some(slot) = out.get_mut(left.len())
        && !left_rest.is_empty()
    {
        let mut byte = 0u8;
        for (bit, (lhs, rhs)) in left_rest.iter().zip(right_rest).enumerate() {
            byte |= u8::from(test(*lhs, *rhs)) << bit;
        }
        slot.write(byte);
    }
}

/// One bit per row, set where `test(row)` holds, computed in parallel.
pub(crate) fn pack_rows(len: usize, test: impl Fn(usize) -> bool + Sync) -> Bitmap {
    pack(len, |start, out| {
        for (index, slot) in out.iter_mut().enumerate() {
            let first = start + index * 8;
            let mut byte = 0u8;
            for (bit, row) in (first..(first + 8).min(len)).enumerate() {
                byte |= u8::from(test(row)) << bit;
            }
            slot.write(byte);
        }
    })
}

pub(crate) fn pack_map<T: Copy + Sync>(
    len: usize,
    values: &[T],
    test: impl Fn(T) -> bool + Sync,
) -> Bitmap {
    pack(len, |start, out| {
        let end = (start + out.len() * 8).min(len);
        pack_into(out, &values[start..end], &test);
    })
}

fn pack_zip<T>(
    len: usize,
    left: &Side<T>,
    right: &Side<T>,
    test: impl Fn(T, T) -> bool + Sync,
) -> Bitmap
where
    T: Copy + Sync + Send + Default,
{
    pack(len, |start, out| {
        let end = (start + out.len() * 8).min(len);
        match (left, right) {
            (Side::Array(lhs), Side::Array(rhs)) => {
                pack_pairs(out, &lhs[start..end], &rhs[start..end], &test);
            }
            (Side::Array(lhs), Side::Scalar(rhs)) => {
                let rhs = rhs.unwrap_or_default();
                pack_into(out, &lhs[start..end], |lhs| test(lhs, rhs));
            }
            (Side::Scalar(lhs), Side::Array(rhs)) => {
                let lhs = lhs.unwrap_or_default();
                pack_into(out, &rhs[start..end], |rhs| test(lhs, rhs));
            }
            (Side::Scalar(lhs), Side::Scalar(rhs)) => {
                let bit = test(lhs.unwrap_or_default(), rhs.unwrap_or_default());
                for (index, slot) in out.iter_mut().enumerate() {
                    let rows = (end - start).saturating_sub(index * 8).min(8);
                    slot.write(if bit { ((1u16 << rows) - 1) as u8 } else { 0 });
                }
            }
        }
    })
}

fn any<T: Copy + Sync>(values: &[T], test: impl Fn(T) -> bool + Sync) -> bool {
    if values.len() < PARALLEL_ROWS {
        values.iter().any(|value| test(*value))
    } else {
        THREAD_POOL.install(|| values.par_iter().any(|value| test(*value)))
    }
}

/// Folds the `i32::MIN` marker an integer kernel writes for an `NA` result into the validity.
fn mark_na(values: &[i32], validity: Option<Bitmap>) -> Option<Bitmap> {
    if !any(values, |value| value == i32::MIN) {
        return validity;
    }
    let marked = pack_map(values.len(), values, |value| value != i32::MIN);
    and(validity.as_ref(), Some(&marked))
}

pub(crate) fn and(left: Option<&Bitmap>, right: Option<&Bitmap>) -> Option<Bitmap> {
    match (left, right) {
        (None, None) => None,
        (Some(bits), None) | (None, Some(bits)) => Some(bits.clone()),
        (Some(left), Some(right)) => Some(left & right),
    }
}

/// The column's values at `rows`, in that order, as a column named `name`. A row whose bit in `keep`
/// is unset becomes `NA`, and its entry in `rows` may be any row. Logical, integer, double, factor
/// and single-chunk string columns gather in parallel chunks; other columns go through Polars'
/// `take`.
pub(crate) fn gather_column(
    column: &Column,
    rows: &[u32],
    keep: Option<&Bitmap>,
    name: PlSmallStr,
) -> Result<Column> {
    if column.is_empty() {
        return Ok(Column::full_null(name, rows.len(), column.dtype()));
    }
    if let Some(vector) = Vector::of(column) {
        let gathered = vector.gather(rows);
        let validity = and(gathered.validity(), keep);
        let gathered = match gathered {
            Vector::Logical { values, .. } => Vector::Logical { values, validity },
            Vector::Integer { values, .. } => Vector::Integer { values, validity },
            Vector::Double { values, .. } => Vector::Double { values, validity },
        };
        return Ok(gathered.into_column(name));
    }
    if factor::is_factor(column.dtype())
        && let Some(codes) = Codes::of(column)
    {
        let gathered = codes.gather(rows);
        let validity = and(gathered.validity.as_ref(), keep);
        let gathered = Codes {
            values: gathered.values,
            validity,
        };
        return Ok(factor::from_gathered(name, column.dtype(), gathered).into_column());
    }
    if let Ok(strings) = column.as_materialized_series().str()
        && let [chunk] = strings.chunks().as_slice()
        && let Some(array) = chunk.as_any().downcast_ref::<Utf8ViewArray>()
    {
        // A string column's 16-byte views either hold the string inline or point into the
        // array's data buffers, so gathering the views and sharing the buffers gathers the
        // strings without copying any of their bytes.
        let views = gather_values(array.views(), rows);
        let validity = array.validity().map(|validity| gather_bits(validity, rows));
        let validity = and(validity.as_ref(), keep);
        // SAFETY: every view is a valid view of `array`, so it stays valid over the same
        // buffers.
        let gathered = unsafe {
            Utf8ViewArray::new_unchecked_unknown_md(
                array.dtype().clone(),
                views,
                array.data_buffers().clone(),
                validity,
                Some(array.total_buffer_len()),
            )
        };
        return Ok(StringChunked::with_chunk(name, gathered).into_column());
    }
    let index = IdxCa::with_chunk(
        PlSmallStr::EMPTY,
        PrimitiveArray::new(
            ArrowDataType::UInt32,
            Buffer::from(rows.to_vec()),
            keep.cloned(),
        ),
    );
    Ok(column.take(&index)?.with_name(name))
}

pub(crate) fn gather_values<T: Copy + Send + Sync>(values: &[T], rows: &[u32]) -> Buffer<T> {
    Buffer::from(fill(rows.len(), |start, out| {
        let end = start + out.len();
        for (slot, row) in out.iter_mut().zip(&rows[start..end]) {
            slot.write(values[*row as usize]);
        }
    }))
}

pub(crate) fn gather_bits(bits: &Bitmap, rows: &[u32]) -> Bitmap {
    pack(rows.len(), |start, out| {
        let end = (start + out.len() * 8).min(rows.len());
        pack_into(out, &rows[start..end], |row| bits.get_bit(row as usize));
    })
}

/// Rows grouped by code, each group in row order: the rows with code `c` are
/// `rows[bounds[c]..bounds[c + 1]]`.
#[derive(Debug)]
pub(crate) struct Buckets {
    bounds: Vec<u32>,
    rows: Vec<u32>,
}

impl Buckets {
    /// Groups the rows by code. `codes()` gives one code per row, in row order, and a row whose
    /// code is `radix` or more joins no bucket. Each task owns an equal share of the code range
    /// and reads every row's code for the codes it owns, so the tasks count and place rows
    /// without sharing a counter, and every bucket fills in row order. Reading the codes once
    /// per task is sequential and cheap next to the writes, which land all over the buckets and
    /// are what the tasks divide between them.
    pub(crate) fn of<I>(codes: impl Fn() -> I + Sync, len: usize, radix: u32) -> Buckets
    where
        I: Iterator<Item = u32>,
    {
        let radix = radix as usize;
        let tasks = if len < PARALLEL_ROWS {
            1
        } else {
            THREAD_POOL.current_num_threads().max(1)
        };
        let share = radix.div_ceil(tasks).max(1);
        // Code `c` is counted in `bounds[c + 2]`, so the running sum leaves the start of bucket
        // `c` in `bounds[c + 1]`. Placing a row advances that entry, which ends as the bucket's
        // end, and the entry before it has ended as its start. The bounds are therefore counted,
        // advanced and read in one array, with no second copy to advance.
        let mut bounds = vec![0u32; radix + 2];
        let count = |task: usize, counts: &mut [u32]| {
            let low = (task * share) as u32;
            for code in codes() {
                // A code below `low` wraps past the end of the share.
                if let Some(count) = counts.get_mut(code.wrapping_sub(low) as usize) {
                    *count += 1;
                }
            }
        };
        match tasks {
            1 => count(0, &mut bounds[2..]),
            _ => THREAD_POOL.install(|| {
                bounds[2..]
                    .par_chunks_mut(share)
                    .enumerate()
                    .for_each(|(task, counts)| count(task, counts));
            }),
        }
        for code in 0..radix {
            bounds[code + 2] += bounds[code + 1];
        }
        let mut rows = vec![0u32; bounds[radix + 1] as usize];
        let out = Shared(rows.as_mut_ptr());
        let place = |task: usize, next: &mut [u32]| {
            let low = (task * share) as u32;
            for (row, code) in codes().enumerate() {
                if let Some(slot) = next.get_mut(code.wrapping_sub(low) as usize) {
                    // SAFETY: the slot counts up from its bucket's start to its end, which lie
                    // inside `rows`, and only this task owns the bucket.
                    unsafe { out.write(*slot as usize, row as u32) };
                    *slot += 1;
                }
            }
        };
        match tasks {
            1 => place(0, &mut bounds[1..=radix]),
            _ => THREAD_POOL.install(|| {
                bounds[1..=radix]
                    .par_chunks_mut(share)
                    .enumerate()
                    .for_each(|(task, next)| place(task, next));
            }),
        }
        Buckets { bounds, rows }
    }

    /// The rows with `code`, ascending. A code no row has, or one past the radix, has none.
    pub(crate) fn get(&self, code: u32) -> &[u32] {
        let code = code as usize;
        // The last two bounds belong to no bucket, as `of` explains.
        if code + 2 >= self.bounds.len() {
            return &[];
        }
        &self.rows[self.bounds[code] as usize..self.bounds[code + 1] as usize]
    }
}

/// The least and the greatest valid value, or `(i32::MAX, i32::MIN)` when there is none.
pub(crate) fn integer_range(values: &[i32], validity: Option<&Bitmap>) -> (i32, i32) {
    let range = |start: usize, values: &[i32]| {
        let mut low = i32::MAX;
        let mut high = i32::MIN;
        match validity {
            None => {
                for value in values {
                    low = low.min(*value);
                    high = high.max(*value);
                }
            }
            Some(validity) => {
                for (offset, value) in values.iter().enumerate() {
                    if validity.get_bit(start + offset) {
                        low = low.min(*value);
                        high = high.max(*value);
                    }
                }
            }
        }
        (low, high)
    };
    chunks(values.len(), |rows| range(rows.start, &values[rows]))
        .into_iter()
        .fold((i32::MAX, i32::MIN), |left, right| {
            (left.0.min(right.0), left.1.max(right.1))
        })
}

/// Wraps a pointer so parallel tasks can write disjoint elements of one buffer.
#[derive(Clone, Copy)]
pub(crate) struct Shared<T>(pub(crate) *mut T);
// SAFETY: tasks only write disjoint elements, as each use documents.
unsafe impl<T: Send> Send for Shared<T> {}
unsafe impl<T: Send> Sync for Shared<T> {}

impl<T> Shared<T> {
    /// # Safety
    /// `index` must be in bounds, and no other task may access that element concurrently.
    pub(crate) unsafe fn write(self, index: usize, value: T) {
        // SAFETY: guaranteed by the caller.
        unsafe { self.0.add(index).write(value) }
    }
}

#[cfg(test)]
mod tests {
    use {
        super::{integer_divide, modulo},
        crate::convert::{NA_REAL, is_na_real},
        numeric::long_double::{real_integer_divide, real_modulo},
    };

    #[test]
    fn division_gives_what_r_gives() {
        // (a, b, a %/% b, a %% b), as GNU R 4.6.2 prints them with `%.17g`.
        let cases = [
            (1.0, 0.2, 4.0, 0.19999999999999996),
            (5.0, 0.1, 49.0, 0.09999999999999973),
            (0.3, 0.1, 2.0, 0.09999999999999998),
            (-7.0, 2.0, -4.0, 1.0),
            (7.0, -2.0, -4.0, -1.0),
            (-7.0, -2.0, 3.0, -1.0),
            (-7.5, 2.0, -4.0, 0.5),
            (1e17, 7.0, 14285714285714284.0, 5.0),
            // The exact floor, -33333333333333334, is halfway between two doubles.
            (1e17, -3.0, -33333333333333336.0, -2.0),
            (2f64.powi(60), 3.0, 3.843071682022823e17, 1.0),
            (1e20, 3.0, 3.333333333333333e19, 1.0),
            (-1.0, f64::INFINITY, -1.0, f64::INFINITY),
            (1.0, f64::NEG_INFINITY, -1.0, f64::NEG_INFINITY),
            (2.0, f64::INFINITY, 0.0, 2.0),
            (0.0, -1.0, 0.0, 0.0),
            (-0.5, 1.0, -1.0, 0.5),
            (5.5, 0.0, f64::INFINITY, f64::NAN),
            (f64::INFINITY, 2.0, f64::INFINITY, f64::NAN),
            (1e300, 1e-300, f64::INFINITY, f64::NAN),
            // Large quotients, where R's extended-precision steps drift from the exact remainder.
            (1e308, 5.0, 2e307, 0.0),
            (1e308, -5.0, -2e307, 0.0),
            (1e17, 0.1, 1e18, 0.045_312_500_000_000_31),
            (4.94e-324, -1.0, -1.0, 0.0),
        ];
        for (a, b, quotient, remainder) in cases {
            assert!(same(integer_divide(a, b), quotient), "{a} %/% {b}");
            assert!(same(modulo(a, b), remainder), "{a} %% {b}");
        }
        assert!(is_na_real(modulo(f64::NAN, NA_REAL)));
        assert!(is_na_real(modulo(NA_REAL, f64::NAN)));
        assert!(!is_na_real(modulo(NA_REAL, 0.0)));
    }

    /// The table's `%/%` and `%%` agree with the interpreter's to the bit on every pair.
    #[test]
    fn division_agrees_with_the_interpreter() {
        let values = operands();
        for &a in &values {
            for &b in &values {
                assert!(
                    same(integer_divide(a, b), real_integer_divide(a, b)),
                    "{a:e} %/% {b:e}: {:e}, R {:e}",
                    integer_divide(a, b),
                    real_integer_divide(a, b)
                );
                assert!(
                    same(modulo(a, b), real_modulo(a, b)),
                    "{a:e} %% {b:e}: {:e}, R {:e}",
                    modulo(a, b),
                    real_modulo(a, b)
                );
            }
        }
    }

    /// Special values, then whole numbers, fractions on a grid, and doubles across the whole
    /// exponent range, of either sign, from a fixed seed.
    fn operands() -> Vec<f64> {
        let mut values = vec![
            0.0,
            -0.0,
            1.0,
            -1.0,
            0.5,
            -0.5,
            3.0,
            -3.0,
            0.1,
            0.3,
            7.0,
            1e17,
            -1e17,
            1e20,
            9007199254740993.0,
            4503599627370496.5,
            1e300,
            -1e300,
            1e-300,
            5e-324,
            f64::MAX,
            f64::MIN_POSITIVE,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NAN,
            NA_REAL,
            9_223_372_036_854_775_808.0,
            18_446_744_073_709_551_616.0,
        ];
        let mut state: u64 = 0x2545_F491_4F6C_DD1D;
        for _ in 0..400 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let magnitude = match state % 4 {
                0 => ((state >> 8) % 1000) as f64,
                1 => ((state >> 8) % 100_000) as f64 / 64.0,
                2 => f64::from_bits(state >> 2) % 1e25,
                _ => ((state >> 11) as f64) * 2f64.powi((state % 64) as i32 - 32),
            };
            values.push(if state & (1 << 7) != 0 {
                -magnitude
            } else {
                magnitude
            });
        }
        values
    }

    /// The same result: the same bits, except that a `NaN` matches any `NaN` that is `NA`
    /// exactly when it is.
    fn same(ours: f64, theirs: f64) -> bool {
        match (ours.is_nan(), theirs.is_nan()) {
            (true, true) => is_na_real(ours) == is_na_real(theirs),
            (false, false) => ours.to_bits() == theirs.to_bits(),
            _ => false,
        }
    }
}
