//! The query IR for `tbl[i, j, by]`, and its lowering to a Polars lazy plan.
//!
//! The interpreter builds a [`Query`] from the R call: `i` becomes [`Rows`], `j` becomes
//! [`Select`], and `by` or `keyby` become the grouping. Lowering is typed. Every expression is
//! typed against the table's [`Schema`] first, which checks column references and gives each
//! operation its R semantics (integer overflow to `NA`, `/` producing a double, `NA` propagating
//! through an aggregate unless `na.rm = TRUE`), and only then becomes a Polars expression. The
//! planner then sees the whole query, so every aggregation, data.table's GForce set included,
//! runs as a grouped Polars kernel rather than as R code once per group.

use {
    crate::{
        ColumnType, Error, Result, RowIndex, Schema, Table,
        convert::{NA_REAL, is_na_real},
        factor::{self, Levels},
        group, join,
        kernel::{Evaluator, Vector, integer_divide, modulo, scatter, scatters, selected_rows},
        ops::{gather_frame, order_rows},
    },
    polars::prelude::{
        AnyValue, AsOfOptions, AsofStrategy, ChunkAgg, ChunkFull, Column, DataFrame, DataType,
        Duration, ExplodeOptions, Expr as PolarsExpr, Field, Float64Chunked, Int32Chunked,
        IntoColumn, IntoLazy, JoinType, LazyFrame, MaintainOrderJoin, NULL, NamedFrom, PlSmallStr,
        RoundMode, Scalar, Series, SortMultipleOptions, StringChunked, StrptimeOptions, TimeUnit,
        TimeZone, UnionArgs, by_name, coalesce, col, concat, concat_str, int_range, len, lit,
        pearson_corr, when,
    },
    polars_arrow::bitmap::{Bitmap, MutableBitmap},
    std::{collections::HashSet, fmt, sync::Arc},
};

/// One `tbl[i, j, by]` call.
#[derive(Clone, Debug, Default)]
pub struct Query {
    pub rows: Rows,
    pub select: Select,
    /// The grouping columns, named. `by = g` is `("g", Column("g"))`, and `by = .(y = year(d))`
    /// names a computed group.
    pub by: Vec<(PlSmallStr, Expr)>,
    /// `keyby` rather than `by`: the result is sorted by the groups and keyed on them, where `by`
    /// keeps the groups in order of first appearance.
    pub keyed: bool,
}

/// The `i` part: which rows, in which order.
#[derive(Clone, Debug, Default)]
pub enum Rows {
    #[default]
    All,
    /// A logical row filter. An `NA` drops the row, as in data.table.
    Filter(Expr),
    /// `tbl[order(a, -b)]`. The sort is stable and puts `NA` last, as `order` does.
    Order(Vec<SortKey>),
    /// Zero-based row positions, already resolved from R's one-based or negative indexing.
    Positions(Vec<u32>),
    /// `x[i, on = ...]` with another table as `i`.
    Join(Join),
}

#[derive(Clone, Debug)]
pub struct SortKey {
    pub expr: Expr,
    pub descending: bool,
}

/// A join of the subject `x` with the table in `i`. The result follows data.table: one row per
/// match, in `i`'s order and then `x`'s, with `x`'s columns first and `i`'s other columns after
/// them. [`join_layout`] gives the exact columns.
#[derive(Clone, Debug)]
pub struct Join {
    /// `i`, the table whose rows are looked up in `x`.
    pub other: Table,
    /// The conditions a row of `x` must meet to match a row of `i`, all of them. Empty means `x`'s
    /// key, matched for equality in order against `i`'s key when `i` is keyed and against its
    /// leading columns otherwise, as data.table matches a join without `on`.
    pub on: Vec<On>,
    /// `nomatch = NULL`: drop the rows of `i` that match nothing, which makes the join inner.
    pub drop_unmatched: bool,
    pub roll: Roll,
    pub mult: Mult,
    /// `by = .EACHI`: `j` runs once for each row of `i` over the rows of `x` it matched, and the
    /// result starts with the join columns. A row of `i` that matched nothing sees a single row of
    /// `NA`s in `x`'s columns, with `.N` as 0. The query's own `by` must be empty.
    pub each_i: bool,
}

impl Join {
    /// An equi join on `on`, keeping every match and the rows of `i` that matched nothing.
    pub fn new(other: Table, on: Vec<On>) -> Join {
        Join {
            other,
            on,
            drop_unmatched: false,
            roll: Roll::None,
            mult: Mult::All,
            each_i: false,
        }
    }
}

/// One condition of `on`: `x op i`, comparing a column of `x` with a column of `i`.
/// `on = .(id, t >= lo)` is `id == id` and `t >= lo`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct On {
    pub x: PlSmallStr,
    pub op: Comparison,
    pub i: PlSmallStr,
}

impl On {
    pub fn equal(x: impl Into<PlSmallStr>, i: impl Into<PlSmallStr>) -> On {
        On {
            x: x.into(),
            op: Comparison::Equal,
            i: i.into(),
        }
    }

    pub fn new(x: impl Into<PlSmallStr>, op: Comparison, i: impl Into<PlSmallStr>) -> On {
        On {
            x: x.into(),
            op,
            i: i.into(),
        }
    }
}

/// The operator of a join condition. An ordering compares numbers only, as data.table's non-equi
/// joins do: an `NA` or `NaN` meets an inclusive operator (`<=`, `>=`) against the same missing
/// value and nothing else, and never meets a strict one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Comparison {
    Equal,
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
}

impl Comparison {
    pub fn symbol(self) -> &'static str {
        match self {
            Comparison::Equal => "==",
            Comparison::Less => "<",
            Comparison::LessEqual => "<=",
            Comparison::Greater => ">",
            Comparison::GreaterEqual => ">=",
        }
    }
}

/// data.table's `mult =` argument: which of several rows of `x` matching one row of `i` to keep.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Mult {
    #[default]
    All,
    First,
    Last,
}

/// data.table's `roll =` argument. The last join column is the one that rolls.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Roll {
    #[default]
    None,
    /// `roll = TRUE` (last observation carried forward), or a positive number limiting how far.
    Backward(Option<f64>),
    /// `roll = -Inf` (next observation carried backward), or a negative number limiting how far.
    Forward(Option<f64>),
    /// `roll = "nearest"`.
    Nearest,
}

/// The `j` part.
#[derive(Clone, Debug, Default)]
pub enum Select {
    /// No `j`: the selected rows, all columns.
    #[default]
    All,
    /// `.(a = e1, b = e2)` or `list(...)`: a table with these columns, after the groups.
    Columns(Vec<(PlSmallStr, Expr)>),
    /// A bare expression such as `tbl[, x]` or `tbl[, sum(x)]` without `by`: a vector.
    Value(Expr),
    /// `:=`. `None` deletes the column, as `x := NULL` does.
    Assign(Vec<(PlSmallStr, Option<Expr>)>),
}

/// An expression inside a query. Polars' own expression type is imported as `PolarsExpr`, which
/// this lowers to.
#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    Column(PlSmallStr),
    Integer(i32),
    Double(f64),
    Logical(bool),
    Character(String),
    /// A date literal, whole days since 1970-01-01.
    Date(i32),
    /// A date-time literal: microseconds since 1970-01-01 UTC, and the time zone it prints in.
    Datetime {
        micros: i64,
        zone: Option<PlSmallStr>,
    },
    /// A whole R vector, one value per row of the table it meets: `Expr.lit(c(...))`, or a vector
    /// passed to a verb.
    Values(Values),
    /// A function of its arguments, such as `is_in`.
    Call(Function, Vec<Expr>),
    /// A typed `NA`.
    Na(ColumnType),
    Unary(UnaryOp, Box<Expr>),
    Binary(BinaryOp, Box<Expr>, Box<Expr>),
    Aggregate {
        function: Aggregate,
        arg: Box<Expr>,
        na_rm: bool,
    },
    /// `.N`, the number of rows in the group.
    Count,
    /// `head(x, n)`, which keeps the group's first `n` values rather than collapsing them.
    Head(Box<Expr>, usize),
    /// `cor(x, y)`, Pearson's correlation.
    Correlation(Box<Expr>, Box<Expr>),
    /// `fifelse(test, yes, no)` and `ifelse`.
    IfElse(Box<Expr>, Box<Expr>, Box<Expr>),
    /// `Expr.over(x, keys)`: `x` computed within each group of rows sharing the keys' values, one
    /// value per row, so an aggregation gives every row its group's result.
    Window(Box<Expr>, Vec<PlSmallStr>),
    /// `Expr.rank(x)`: each value's position in the sorted values, from 1, with ties in row order,
    /// as `frank(ties.method = "first")` ranks. `NA` ranks last.
    Rank {
        arg: Box<Expr>,
        descending: bool,
    },
}

/// The values of an R vector, held as a column.
#[derive(Clone, Debug)]
pub struct Values(pub Series);

impl PartialEq for Values {
    fn eq(&self, other: &Values) -> bool {
        self.0.equals_missing(&other.0)
    }
}

/// A function of [`Expr::Call`]. Each computes a row from the same row of its arguments, except
/// `Shift`, `CumSum` and `RowIndex`, which read the rows in order. Options are part of the
/// function; values that may differ per row are arguments.
#[derive(Clone, Debug, PartialEq)]
pub enum Function {
    /// `is_in(x, values)`: whether each value of `x` is one of `values`. A missing value is in
    /// `values` when they hold one, as R's `%in%` decides, so the result is never `NA`.
    IsIn,
    /// `str_contains(x, pattern)`: whether the text matches the regular expression, or holds
    /// the literal text.
    Contains {
        literal: bool,
    },
    /// `str_starts_with(x, prefix)`.
    StartsWith,
    /// `str_ends_with(x, suffix)`.
    EndsWith,
    /// `str_replace(x, pattern, replacement)`: the first match replaced, or every match when
    /// `all` holds.
    Replace {
        all: bool,
        literal: bool,
    },
    /// `str_slice(x)`: the characters from `start`, counted from 1, or from the end when
    /// negative, through `length` of them or to the end.
    Slice {
        start: i64,
        length: Option<u64>,
    },
    Uppercase,
    Lowercase,
    /// `concat_str(...)`: the arguments as text, pasted with `separator`. A missing value in any
    /// argument makes the row `NA`.
    ConcatStr {
        separator: PlSmallStr,
    },
    Year,
    Month,
    Day,
    /// `dt_offset_by(x)`: a date or date-time moved by a calendar duration such as `"1mo"`.
    OffsetBy {
        by: PlSmallStr,
    },
    /// `dt_to_string(x)`: a date or date-time as text in a strftime format.
    Format {
        format: PlSmallStr,
    },
    /// `str_to_date(x)`: text parsed as dates in a strftime format, `NA` where it does not
    /// parse.
    ToDate {
        format: PlSmallStr,
    },
    /// `fill_null(x, value)`: `x`, with `value` where `x` is `NA`. `NaN` is a value.
    FillNull,
    /// `coalesce(...)`: the first argument that is not `NA`.
    Coalesce,
    /// `cast(x)`: the values converted as R's `as.*` converts them.
    Cast(ColumnType),
    /// `shift(x)`: each row takes the value `n` rows before it (after it when negative), `NA`
    /// where there is none.
    Shift(i64),
    /// `cum_sum(x)`: the running total in row order, skipping `NA`.
    CumSum,
    /// The row's position, from `offset`.
    RowIndex(i64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnaryOp {
    Negate,
    Not,
    IsNa,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinaryOp {
    Add,
    Subtract,
    Multiply,
    Divide,
    Power,
    IntegerDivide,
    Modulo,
    Equal,
    NotEqual,
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
    And,
    Or,
}

/// The aggregations data.table's GForce optimizes, which all run as grouped Polars kernels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Aggregate {
    Sum,
    Mean,
    Min,
    Max,
    First,
    Last,
    Median,
    Sd,
    Var,
    /// R's `length(x)`: every value, missing or not.
    Length,
    /// The values that are not missing (`sum(!is.na(x))`), as Polars' `count` counts.
    Count,
    /// The distinct values, `NA` counting as one (`length(unique(x))`).
    NUnique,
}

/// Shorthands for building expressions in tests and in the interpreter's lowering.
pub mod build {
    use super::{Aggregate, BinaryOp, Expr};

    pub fn column(name: &str) -> Expr {
        Expr::Column(name.into())
    }

    pub fn aggregate(function: Aggregate, arg: Expr) -> Expr {
        Expr::Aggregate {
            function,
            arg: Box::new(arg),
            na_rm: false,
        }
    }

    pub fn binary(op: BinaryOp, left: Expr, right: Expr) -> Expr {
        Expr::Binary(op, Box::new(left), Box::new(right))
    }
}

/// What a query produces.
#[derive(Debug)]
pub enum Output {
    Table(Table),
    Vector(Series),
    /// A `:=` query, which updated the subject in place. R returns the subject invisibly.
    Updated,
}

/// What a query gives back: its output, and the warnings it raised on the way, which the
/// interpreter signals as R warnings after the query succeeds.
#[derive(Debug)]
pub struct Executed {
    pub output: Output,
    pub warnings: Vec<Warning>,
}

/// A warning a query raises while still succeeding, as data.table warns in the same places.
#[derive(Clone, Debug, PartialEq)]
pub enum Warning {
    /// A grouped `sum` of integers, written as a column of `j` or of `:=` on its own, had a total
    /// beyond the integer range, so the column holds doubles.
    SumWidened { column: PlSmallStr },
    /// `:=` wrote numbers into a narrower column without replacing its type, and the conversion
    /// changed at least one of them: a double truncated or out of an integer's range, or a number
    /// other than 0 or 1 read as a logical. `value` is the first changed value as written, and
    /// `stored` what the column holds in its place.
    Converted {
        column: PlSmallStr,
        to: ColumnType,
        value: String,
        stored: String,
    },
    /// `:=` wrote strings into a logical or numeric column without replacing its type, so they
    /// were parsed as R's `as.logical`, `as.integer` or `as.double` would. data.table warns on
    /// every such write, whatever the strings hold.
    Parsed { column: PlSmallStr, to: ColumnType },
    /// `melt`'s measure columns mixed text with numbers or logicals, so the value column holds
    /// their text.
    MeltCoerced,
    /// `dcast` had no aggregate, but some cell got several values, so it counts them instead.
    CastCounted,
    /// `min` or `max` with `na.rm = TRUE`, written as a column of `j`, found a group with no
    /// values left, which gets `NA`. Base R and data.table warn there too.
    NoValues { column: PlSmallStr },
}

impl fmt::Display for Warning {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Warning::SumWidened { column } => write!(
                formatter,
                "a group's sum in `{column}` is too large for an integer, so `{column}` holds doubles"
            ),
            Warning::Converted {
                column,
                to,
                value,
                stored,
            } => write!(
                formatter,
                "column `{column}` holds {}, so the assigned value {value} became {stored}",
                holds(*to)
            ),
            Warning::Parsed { column, to } => write!(
                formatter,
                "column `{column}` holds {holds}, so the assigned strings were converted to {holds}",
                holds = holds(*to)
            ),
            Warning::MeltCoerced => formatter.write_str(
                "the measure columns mix text with other values, so the value column holds text",
            ),
            Warning::NoValues { column } => write!(
                formatter,
                "a group of `{column}` has no values left after removing `NA`s, so its minimum or \
                 maximum is `NA`"
            ),
            Warning::CastCounted => formatter.write_str(
                "some cells get several values and no aggregate was given, so each cell counts \
                 its values; pass `fun.aggregate` to choose another",
            ),
        }
    }
}

fn holds(kind: ColumnType) -> &'static str {
    match kind {
        ColumnType::Logical => "logicals",
        ColumnType::Integer => "integers",
        ColumnType::Double => "doubles",
        ColumnType::Character => "strings",
        ColumnType::Factor => "factor levels",
        ColumnType::Date => "dates",
        ColumnType::Datetime => "date-times",
    }
}

/// Runs `query` against `table`. A `:=` query updates `table` in place, so the caller must pass
/// an unshared table, forking a shared one first, as copy-on-modify requires; every other query
/// leaves `table` unchanged.
pub fn execute(table: &mut Table, query: Query) -> Result<Executed> {
    execute_with(table, query, true)
}

/// [`execute`] with every query running as a Polars plan, bypassing the kernels. Both must give
/// the same answer, which the differential tests check through this.
#[doc(hidden)]
pub fn execute_with_plans_only(table: &mut Table, query: Query) -> Result<Executed> {
    execute_with(table, query, false)
}

/// The subject's columns `query` reads, or `None` when it reads all of them: without `j` or with
/// a join, the result carries every column. A `:=` reads the columns it assigns, since an update
/// through `i` keeps their other rows.
pub fn referenced_columns(query: &Query) -> Option<HashSet<PlSmallStr>> {
    let mut columns = HashSet::new();
    match &query.rows {
        Rows::All | Rows::Positions(_) => {}
        Rows::Filter(condition) => column_references(condition, &mut columns),
        Rows::Order(keys) => keys
            .iter()
            .for_each(|key| column_references(&key.expr, &mut columns)),
        Rows::Join(_) => return None,
    }
    match &query.select {
        Select::All => return None,
        Select::Columns(items) => items
            .iter()
            .for_each(|(_, expr)| column_references(expr, &mut columns)),
        Select::Value(expr) => column_references(expr, &mut columns),
        Select::Assign(items) => {
            for (name, expr) in items {
                columns.insert(name.clone());
                if let Some(expr) = expr {
                    column_references(expr, &mut columns);
                }
            }
        }
    }
    query
        .by
        .iter()
        .for_each(|(_, expr)| column_references(expr, &mut columns));
    Some(columns)
}

fn execute_with(table: &mut Table, query: Query, kernels: bool) -> Result<Executed> {
    let query = bind_group_columns(query);
    let sums = grouped_integer_sums(&table.schema(), table.key(), &query)?;
    let extremes = dropped_extremes(&query);
    let mut warnings = Vec::new();
    let output = run(table, query, kernels, &mut warnings)?;
    let schema = match &output {
        Output::Table(result) => {
            warnings.extend(
                extremes
                    .into_iter()
                    .filter(|column| {
                        result
                            .frame()
                            .column(column)
                            .is_ok_and(|values| values.null_count() > 0)
                    })
                    .map(|column| Warning::NoValues { column }),
            );
            result.schema()
        }
        Output::Updated => table.schema(),
        Output::Vector(_) => return Ok(Executed { output, warnings }),
    };
    warnings.extend(
        sums.into_iter()
            .filter(|column| schema.column(column) == Some(ColumnType::Double))
            .map(|column| Warning::SumWidened { column }),
    );
    Ok(Executed { output, warnings })
}

/// The columns a grouped query computes as a `sum` of integers on its own, which data.table's
/// grouped sum widens to doubles with a warning when a total overflows. A sum nested in an
/// expression, or one in `by = .EACHI`, widens silently, as in data.table. A `:=` sum written into
/// an existing column takes that column's type instead. After a join, `j` reads the joined rows,
/// whose join columns carry `i`'s types.
fn grouped_integer_sums(
    schema: &Schema,
    key: &[PlSmallStr],
    query: &Query,
) -> Result<Vec<PlSmallStr>> {
    if query.by.is_empty() {
        return Ok(Vec::new());
    }
    let rows_schema = match &query.rows {
        Rows::Join(join) => {
            join_rows_schema(schema, &join.other.schema(), &join_columns(join, key)?)?
        }
        _ => schema.clone(),
    };
    let typer = Typer {
        schema: &rows_schema,
    };
    let integer_sum = |expr: &Expr| -> Result<bool> {
        Ok(match expr {
            Expr::Aggregate {
                function: Aggregate::Sum,
                arg,
                ..
            } => typer.expr(arg)? != ColumnType::Double,
            _ => false,
        })
    };
    let mut sums = Vec::new();
    match &query.select {
        Select::All => {}
        Select::Value(expr) => {
            if integer_sum(expr)? {
                sums.push(PlSmallStr::from_static("V1"));
            }
        }
        Select::Columns(columns) => {
            for (name, expr) in columns {
                if integer_sum(expr)? {
                    sums.push(name.clone());
                }
            }
        }
        Select::Assign(assignments) => {
            for (name, expr) in assignments {
                if let Some(expr) = expr
                    && schema.column(name).is_none()
                    && integer_sum(expr)?
                {
                    sums.push(name.clone());
                }
            }
        }
    }
    Ok(sums)
}

/// The columns of `j` that are a `min` or `max` with `na.rm = TRUE`, whose `NA` result means a
/// group had no values left.
fn dropped_extremes(query: &Query) -> Vec<PlSmallStr> {
    let value;
    let columns = match &query.select {
        Select::Columns(columns) => columns.as_slice(),
        // A grouped bare `j` is the column `V1`.
        Select::Value(expr) if !query.by.is_empty() => {
            value = [(PlSmallStr::from_static("V1"), expr.clone())];
            value.as_slice()
        }
        _ => return Vec::new(),
    };
    columns
        .iter()
        .filter(|(_, expr)| {
            matches!(
                expr,
                Expr::Aggregate {
                    function: Aggregate::Min | Aggregate::Max,
                    na_rm: true,
                    ..
                }
            )
        })
        .map(|(name, _)| name.clone())
        .collect()
}

/// data.table evaluates `j` once per group with each grouping column bound to the group's single
/// value, so by `b`, `sum(a) * b` is one value per group and `sum(b)` and `length(b)` read that
/// one value. A reference in `j` to a column grouped under its own name therefore reads the
/// group's first value, which every row of the group shares.
fn bind_group_columns(mut query: Query) -> Query {
    let keys: Vec<PlSmallStr> = query
        .by
        .iter()
        .filter(|(name, expr)| matches!(expr, Expr::Column(source) if source == name))
        .map(|(name, _)| name.clone())
        .collect();
    if keys.is_empty() {
        return query;
    }
    fn bind(expr: &mut Expr, keys: &[PlSmallStr]) {
        match expr {
            Expr::Column(name) if keys.contains(name) => {
                let column = std::mem::replace(expr, Expr::Count);
                *expr = Expr::Aggregate {
                    function: Aggregate::First,
                    arg: Box::new(column),
                    na_rm: false,
                };
            }
            Expr::Column(_)
            | Expr::Integer(_)
            | Expr::Double(_)
            | Expr::Logical(_)
            | Expr::Character(_)
            | Expr::Na(_)
            | Expr::Date(_)
            | Expr::Datetime { .. }
            | Expr::Values(_)
            | Expr::Count => {}
            Expr::Call(_, args) => {
                for arg in args {
                    bind(arg, keys);
                }
            }
            Expr::Unary(_, arg)
            | Expr::Head(arg, _)
            | Expr::Rank { arg, .. }
            | Expr::Window(arg, _) => bind(arg, keys),
            Expr::Aggregate { arg, .. } => bind(arg, keys),
            Expr::Binary(_, left, right) | Expr::Correlation(left, right) => {
                bind(left, keys);
                bind(right, keys);
            }
            Expr::IfElse(test, yes, no) => {
                bind(test, keys);
                bind(yes, keys);
                bind(no, keys);
            }
        }
    }
    match &mut query.select {
        Select::All => {}
        Select::Value(expr) => bind(expr, &keys),
        Select::Columns(columns) => {
            for (_, expr) in columns {
                bind(expr, &keys);
            }
        }
        Select::Assign(assignments) => {
            for expr in assignments.iter_mut().filter_map(|(_, expr)| expr.as_mut()) {
                bind(expr, &keys);
            }
        }
    }
    query
}

fn run(
    table: &mut Table,
    query: Query,
    kernels: bool,
    warnings: &mut Vec<Warning>,
) -> Result<Output> {
    let schema = table.schema();
    if let Select::Assign(assignments) = &query.select {
        return assign(
            table,
            &schema,
            &query.rows,
            &query.by,
            assignments,
            kernels,
            warnings,
        )
        .map(|()| Output::Updated);
    }
    if let Rows::Join(join) = &query.rows {
        let on = join_columns(join, table.key())?;
        let types = comparison_types(&schema, &join.other.schema(), join, &on)?;
        if let Some((mut x, i)) = prefixed_copies(table, join, &on, &query)? {
            let query = Query {
                rows: Rows::Join(Join {
                    other: i,
                    on,
                    ..join.clone()
                }),
                ..query
            };
            return run(&mut x, query, kernels, warnings);
        }
        if join.each_i {
            return each_i(table, on, query, kernels, warnings);
        }
        if kernels && let Some(frame) = join::join(table, join, &on, &types)? {
            let mut joined = Table::from_normalized(frame);
            let query = Query {
                rows: Rows::All,
                ..query
            };
            if matches!(query.select, Select::All) && query.by.is_empty() {
                return Ok(Output::Table(joined));
            }
            return run(&mut joined, query, kernels, warnings);
        }
    }
    if matches!(query.rows, Rows::Join(_)) && nests_integer_sum(&schema, &query.select)? {
        // One plan would fix a nested sum's type before seeing its totals, so the join runs
        // first and the sum is staged over the joined rows, as it is after the join kernel.
        let joined = plan(
            table,
            Query {
                rows: query.rows.clone(),
                ..Query::default()
            },
        )?
        .collect()?;
        let query = Query {
            rows: Rows::All,
            ..query
        };
        return run(&mut Table::new(joined)?, query, kernels, warnings);
    }
    let value = matches!(query.select, Select::Value(_)) && query.by.is_empty();
    let keyed = query.keyed;
    let key: Vec<PlSmallStr> = if keyed {
        query.by.iter().map(|(name, _)| name.clone()).collect()
    } else {
        Vec::new()
    };
    // Removing rows keeps the remaining ones sorted, and so do positions that never go back, so
    // the subject's key still holds.
    let keeps_rows = matches!(query.select, Select::All)
        && match &query.rows {
            Rows::All | Rows::Filter(_) => true,
            Rows::Positions(positions) => positions.is_sorted(),
            Rows::Order(_) | Rows::Join(_) => false,
        };
    let mut kernel = None;
    if kernels {
        kernel = match group::aggregate(table, &schema, &query)? {
            Some(frame) => Some(frame),
            None => computed_columns(table, &schema, &query)?,
        };
        let whole_rows = matches!(query.select, Select::All);
        if kernel.is_none()
            && (query.by.is_empty() || !whole_rows)
            && let Some(rows) = selected(table, &schema, &query.rows)?
        {
            if !whole_rows {
                let subset = gather_frame(&referenced(table.frame(), &query)?, &rows)?;
                let query = Query {
                    rows: Rows::All,
                    ..query
                };
                return run(
                    &mut Table::from_normalized(subset),
                    query,
                    kernels,
                    warnings,
                );
            }
            kernel = Some(gather_frame(table.frame(), &rows)?);
        }
    }
    let frame = match kernel {
        Some(frame) => frame,
        None => match staged(table, &schema, &query)? {
            Some(frame) => frame,
            None => narrow_sums(plan(table, query)?.collect()?)?,
        },
    };
    if value {
        let column = frame
            .columns()
            .first()
            .ok_or_else(|| Error::Query("the query selected nothing".to_string()))?;
        return Ok(Output::Vector(column.as_materialized_series().clone()));
    }
    let mut result = Table::new(frame)?;
    if keyed {
        result = result.with_key(key);
    } else if keeps_rows {
        result = result.with_key(table.key().to_vec());
    }
    Ok(Output::Table(result))
}

/// The rows a filter, an order or positions select, in their order, or `None` when the kernels do
/// not cover them and the plan has to select them.
fn selected(table: &Table, schema: &Schema, rows: &Rows) -> Result<Option<Vec<u32>>> {
    let (frame, height) = (table.frame(), table.height());
    let evaluator = Evaluator {
        frame,
        schema,
        rows: None,
    };
    match rows {
        Rows::All | Rows::Join(_) => Ok(None),
        Rows::Filter(filter) => {
            expect_logical(Typer { schema }.expr(filter)?, "a row filter")?;
            let filter = evaluator.eval(filter);
            Ok(filter.and_then(|filter| selected_rows(filter, height)))
        }
        Rows::Order(keys) => {
            let mut by = Vec::with_capacity(keys.len());
            for key in keys {
                Typer { schema }.expr(&key.expr)?;
                let column = match &key.expr {
                    Expr::Column(name) => frame.column(name)?.clone(),
                    expr => {
                        let mut names = HashSet::new();
                        column_references(expr, &mut names);
                        let value = evaluator.eval(expr);
                        let vector = value.and_then(|value| value.into_vector(height));
                        // A constant has one value, not one per row, which is the plan's to
                        // report.
                        let Some(vector) = vector.filter(|_| !names.is_empty()) else {
                            return Ok(None);
                        };
                        vector.into_column(PlSmallStr::EMPTY)
                    }
                };
                by.push((column, key.descending));
            }
            order_rows(&by, height)
        }
        // A position past the end is the plan's to report.
        Rows::Positions(positions) => Ok(positions
            .iter()
            .all(|row| (*row as usize) < height)
            .then(|| positions.clone())),
    }
}

/// The columns `j` and `by` read, so that a query gathers only those of the rows it selects. A
/// query that reads none keeps one, which carries the number of rows.
fn referenced(frame: &DataFrame, query: &Query) -> Result<DataFrame> {
    let mut names = HashSet::new();
    match &query.select {
        Select::Columns(columns) => {
            for (_, expr) in columns {
                column_references(expr, &mut names);
            }
        }
        Select::Value(expr) => column_references(expr, &mut names),
        Select::All | Select::Assign(_) => return Ok(frame.clone()),
    }
    for (_, expr) in &query.by {
        column_references(expr, &mut names);
    }
    if names.is_empty() {
        names.extend(frame.columns().first().map(|column| column.name().clone()));
    }
    let columns = frame.columns().iter();
    let columns = columns.filter(|column| names.contains(column.name()));
    Ok(DataFrame::new(frame.height(), columns.cloned().collect())?)
}

/// The columns of a query over every row that computes them row by row, or `None` when an output
/// is outside what the kernels cover, or when all of them collapse, which gives one row.
fn computed_columns(table: &Table, schema: &Schema, query: &Query) -> Result<Option<DataFrame>> {
    let (frame, height) = (table.frame(), table.height());
    if !query.by.is_empty() || !matches!(query.rows, Rows::All) {
        return Ok(None);
    }
    let value = PlSmallStr::from_static("V1");
    let outputs: Vec<(&PlSmallStr, &Expr)> = match &query.select {
        Select::Columns(columns) => columns.iter().map(|(name, expr)| (name, expr)).collect(),
        Select::Value(expr) => vec![(&value, expr)],
        Select::All | Select::Assign(_) => return Ok(None),
    };
    let names: HashSet<&PlSmallStr> = outputs.iter().map(|(name, _)| *name).collect();
    if names.len() != outputs.len() || outputs.iter().all(|(_, expr)| collapses(expr)) {
        return Ok(None);
    }
    let evaluator = Evaluator {
        frame,
        schema,
        rows: None,
    };
    let mut columns = Vec::with_capacity(outputs.len());
    for (name, expr) in outputs {
        Typer { schema }.expr(expr)?;
        columns.push(match expr {
            Expr::Column(source) => frame.column(source)?.clone().with_name(name.clone()),
            Expr::Character(text) => {
                StringChunked::full(name.clone(), text.as_str(), height).into_column()
            }
            _ => {
                let value = evaluator.eval(expr);
                let Some(vector) = value.and_then(|value| value.into_vector(height)) else {
                    return Ok(None);
                };
                vector.into_column(name.clone())
            }
        });
    }
    Ok(Some(DataFrame::new(height, columns)?))
}

/// `j` and `by` can name either side of a join by prefix: `x.t` is `x`'s own `t`, even where the
/// joined `t` carries `i`'s values, and `i.lo` is `i`'s `lo`, even where a condition consumed it.
/// A prefixed name the join's layout does not already hold becomes a copy of that column, added
/// to its side under the prefixed name, so the join carries it like any other column. Returns the
/// two sides with the copies, or `None` when no copy is needed.
fn prefixed_copies(
    table: &Table,
    join: &Join,
    on: &[On],
    query: &Query,
) -> Result<Option<(Table, Table)>> {
    let mut referenced = HashSet::new();
    match &query.select {
        Select::Columns(columns) => {
            for (_, expr) in columns {
                column_references(expr, &mut referenced);
            }
        }
        Select::Value(expr) => column_references(expr, &mut referenced),
        Select::All | Select::Assign(_) => {}
    }
    for (_, expr) in &query.by {
        column_references(expr, &mut referenced);
    }
    let (x_names, i_frame) = (table.frame().get_column_names(), join.other.frame());
    let i_names = i_frame.get_column_names();
    let layout = join_layout(&x_names, &i_names, on);
    let mut x_copies = Vec::new();
    let mut i_copies = Vec::new();
    for name in referenced {
        if layout.iter().any(|column| column.name == name) {
            continue;
        }
        if let Some(source) = name.strip_prefix(X_PREFIX)
            && x_names.iter().any(|column| column.as_str() == source)
        {
            x_copies.push((name.clone(), PlSmallStr::from(source)));
        } else if let Some(source) = name.strip_prefix(I_PREFIX)
            && i_names.iter().any(|column| column.as_str() == source)
        {
            i_copies.push((name.clone(), PlSmallStr::from(source)));
        }
    }
    if x_copies.is_empty() && i_copies.is_empty() {
        return Ok(None);
    }
    let with_copies = |side: &Table, copies: &[(PlSmallStr, PlSmallStr)]| -> Result<Table> {
        let mut frame = side.frame().clone();
        for (name, source) in copies {
            let column = frame.column(source)?.clone().with_name(name.clone());
            frame.with_column(column)?;
        }
        Ok(Table::from_normalized(frame).with_key(side.key().to_vec()))
    };
    Ok(Some((
        with_copies(table, &x_copies)?,
        with_copies(&join.other, &i_copies)?,
    )))
}

/// Every column name `expr` reads, window keys included.
pub(crate) fn column_references(expr: &Expr, names: &mut impl Extend<PlSmallStr>) {
    match expr {
        Expr::Column(name) => names.extend([name.clone()]),
        Expr::Unary(_, arg)
        | Expr::Head(arg, _)
        | Expr::Aggregate { arg, .. }
        | Expr::Rank { arg, .. } => column_references(arg, names),
        Expr::Binary(_, left, right) | Expr::Correlation(left, right) => {
            column_references(left, names);
            column_references(right, names);
        }
        Expr::IfElse(test, yes, no) => {
            column_references(test, names);
            column_references(yes, names);
            column_references(no, names);
        }
        Expr::Window(arg, keys) => {
            column_references(arg, names);
            names.extend(keys.iter().cloned());
        }
        Expr::Call(_, args) => {
            for arg in args {
                column_references(arg, names);
            }
        }
        Expr::Integer(_)
        | Expr::Double(_)
        | Expr::Logical(_)
        | Expr::Character(_)
        | Expr::Date(_)
        | Expr::Datetime { .. }
        | Expr::Values(_)
        | Expr::Na(_)
        | Expr::Count => {}
    }
}

/// `by = .EACHI`: the join runs first, with `i`'s rows numbered and `x`'s rows marked, and then
/// `j` runs grouped by the row of `i` and the join columns. An unmatched row of `i` joins to a row
/// of `NA`s without the mark, so counting the marks gives its `.N` of 0.
fn each_i(
    table: &Table,
    on: Vec<On>,
    query: Query,
    kernels: bool,
    warnings: &mut Vec<Warning>,
) -> Result<Output> {
    let Query {
        rows: Rows::Join(join),
        select,
        by,
        ..
    } = query
    else {
        return Err(Error::Query("`by = .EACHI` needs a join".to_string()));
    };
    if !by.is_empty() {
        return Err(Error::Query(
            "`by = .EACHI` cannot be combined with other groups".to_string(),
        ));
    }
    let columns = match select {
        Select::Columns(columns) => columns,
        Select::Value(expr) => vec![(PlSmallStr::from_static("V1"), expr)],
        Select::All | Select::Assign(_) => {
            return Err(Error::Query("`by = .EACHI` needs a `j`".to_string()));
        }
    };
    let mut x = table.frame().clone();
    x.with_column(Column::new(MATCHED.into(), vec![1i32; x.height()]))?;
    let mut i = join.other.frame().clone();
    let i_rows = i32::try_from(i.height())
        .map_err(|_| Error::Query("`by = .EACHI` takes at most 2^31 rows of `i`".to_string()))?;
    i.with_column(Column::new(
        ROW_OF_I.into(),
        (0..i_rows).collect::<Vec<i32>>(),
    ))?;
    let i = Table::from_normalized(i);
    let layout = join_layout(&x.get_column_names(), &i.frame().get_column_names(), &on);
    let rows = Rows::Join(Join {
        other: i,
        on,
        each_i: false,
        ..join
    });
    let mut x = Table::from_normalized(x);
    let Output::Table(joined) = run(
        &mut x,
        Query {
            rows,
            ..Query::default()
        },
        kernels,
        warnings,
    )?
    else {
        return Err(Error::Query("a join gave no table".to_string()));
    };
    let mut groups: Vec<&JoinColumn> = layout
        .iter()
        .filter(|column| column.condition.is_some())
        .collect();
    groups.sort_by_key(|column| column.condition);
    let mut by = vec![(
        PlSmallStr::from_static(ROW_OF_I),
        Expr::Column(ROW_OF_I.into()),
    )];
    by.extend(
        groups
            .into_iter()
            .map(|column| (column.name.clone(), Expr::Column(column.name.clone()))),
    );
    let i_columns: Vec<&PlSmallStr> = layout
        .iter()
        .filter(|column| column.side == Side::I && column.condition.is_none())
        .map(|column| &column.name)
        .collect();
    let x_columns: Vec<&PlSmallStr> = layout
        .iter()
        .filter(|column| column.side == Side::X)
        .map(|column| &column.name)
        .collect();
    let select = columns
        .iter()
        .map(|(name, expr)| {
            (
                name.clone(),
                per_row_of_i(expr, &x_columns, &i_columns, true),
            )
        })
        .collect();
    let grouped = Query {
        rows: Rows::All,
        select: Select::Columns(select),
        by,
        keyed: false,
    };
    // The join returns each row of `i`'s matches together, so a change of row number starts one.
    let rows_of_i = joined
        .frame()
        .column(ROW_OF_I)?
        .as_materialized_series()
        .i32()?
        .clone();
    let mut previous = None;
    let first: Vec<bool> = rows_of_i
        .iter()
        .map(|row| {
            let starts = row != previous;
            previous = row;
            starts
        })
        .collect();
    let mut frame = joined.frame().clone();
    frame.with_column(Column::new(FIRST_OF_ROW.into(), first))?;
    let mut joined = Table::from_normalized(frame);
    let Output::Table(result) = run(&mut joined, grouped, kernels, warnings)? else {
        return Err(Error::Query("a grouping gave no table".to_string()));
    };
    Ok(Output::Table(Table::new(result.frame().drop(ROW_OF_I)?)?))
}

/// A hidden column of `x` holding 1 in every row, which tells a matched row from an unmatched one
/// after a join.
const MATCHED: &str = "\u{1}matched";
/// A hidden column numbering the rows of `i` for `by = .EACHI`, apart from the plans' [`I_ROW`].
const ROW_OF_I: &str = "\u{1}row_of_i";
/// A hidden logical column marking the first joined row of each row of `i`.
const FIRST_OF_ROW: &str = "\u{1}first_of_row";

/// `j` rewritten for `by = .EACHI`. In data.table `j` runs once per row of `i`, where each column
/// of `i` is that row's one value, so the rewrite reproduces three things over the joined rows:
/// `.N` counts the rows of `x` the row matched, as `sum(matched, na.rm = TRUE)`; a column of `i`
/// outside an aggregate becomes the group's `first`, since every row of a group carries the same
/// row of `i`; and an aggregate that reads no column of `x` sees one value rather than one per
/// match (`single_value`).
fn per_row_of_i(
    expr: &Expr,
    x_columns: &[&PlSmallStr],
    i_columns: &[&PlSmallStr],
    outside_aggregate: bool,
) -> Expr {
    let rewrite = |arg: &Expr| Box::new(per_row_of_i(arg, x_columns, i_columns, outside_aggregate));
    let reads_x = |arg: &Expr| {
        let mut names = HashSet::new();
        column_references(arg, &mut names);
        x_columns.iter().any(|column| names.contains(*column))
    };
    match expr {
        Expr::Count => Expr::Aggregate {
            function: Aggregate::Sum,
            arg: Box::new(Expr::Column(MATCHED.into())),
            na_rm: true,
        },
        Expr::Column(name) if outside_aggregate && i_columns.contains(&name) => Expr::Aggregate {
            function: Aggregate::First,
            arg: Box::new(expr.clone()),
            na_rm: false,
        },
        // `.N` is one value per row of `i` too, but it is computed from the matches, so the
        // aggregate applies to the rewritten count rather than to the group's raw first row.
        Expr::Aggregate { function, arg, .. } if !reads_x(arg) && reads_count(arg) => {
            one_value(*function, per_row_of_i(arg, x_columns, i_columns, true))
        }
        Expr::Aggregate {
            function,
            arg,
            na_rm,
        } if !reads_x(arg) => single_value(*function, arg, *na_rm),
        Expr::Aggregate {
            function,
            arg,
            na_rm,
        } => Expr::Aggregate {
            function: *function,
            arg: Box::new(per_row_of_i(arg, x_columns, i_columns, false)),
            na_rm: *na_rm,
        },
        Expr::Correlation(left, right) if !reads_x(left) && !reads_x(right) => {
            Expr::Na(ColumnType::Double)
        }
        Expr::Correlation(left, right) => Expr::Correlation(
            Box::new(per_row_of_i(left, x_columns, i_columns, false)),
            Box::new(per_row_of_i(right, x_columns, i_columns, false)),
        ),
        Expr::Unary(op, arg) => Expr::Unary(*op, rewrite(arg)),
        Expr::Head(arg, rows) => Expr::Head(rewrite(arg), *rows),
        Expr::Binary(op, left, right) => Expr::Binary(*op, rewrite(left), rewrite(right)),
        Expr::IfElse(test, yes, no) => Expr::IfElse(rewrite(test), rewrite(yes), rewrite(no)),
        Expr::Rank { arg, descending } => Expr::Rank {
            arg: rewrite(arg),
            descending: *descending,
        },
        Expr::Window(arg, keys) => Expr::Window(rewrite(arg), keys.clone()),
        Expr::Call(function, args) => Expr::Call(
            function.clone(),
            args.iter().map(|arg| *rewrite(arg)).collect(),
        ),
        Expr::Integer(_)
        | Expr::Double(_)
        | Expr::Logical(_)
        | Expr::Character(_)
        | Expr::Date(_)
        | Expr::Datetime { .. }
        | Expr::Values(_)
        | Expr::Na(_)
        | Expr::Column(_) => expr.clone(),
    }
}

/// Whether `expr` reads `.N`.
fn reads_count(expr: &Expr) -> bool {
    match expr {
        Expr::Count => true,
        Expr::Aggregate { arg, .. } | Expr::Unary(_, arg) | Expr::Head(arg, _) => reads_count(arg),
        Expr::Binary(_, left, right) | Expr::Correlation(left, right) => {
            reads_count(left) || reads_count(right)
        }
        Expr::IfElse(test, yes, no) => reads_count(test) || reads_count(yes) || reads_count(no),
        Expr::Rank { arg, .. } | Expr::Window(arg, _) => reads_count(arg),
        Expr::Call(_, args) => args.iter().any(reads_count),
        Expr::Integer(_)
        | Expr::Double(_)
        | Expr::Logical(_)
        | Expr::Character(_)
        | Expr::Date(_)
        | Expr::Datetime { .. }
        | Expr::Values(_)
        | Expr::Na(_)
        | Expr::Column(_) => false,
    }
}

/// `function` applied to `value`, an expression that already has one value per group, with R's
/// result type: a `sum` is at least an integer, a `mean` a double, and the spread of one value
/// is `NA`.
fn one_value(function: Aggregate, value: Expr) -> Expr {
    match function {
        Aggregate::Length | Aggregate::NUnique => Expr::Integer(1),
        Aggregate::Count => Expr::Binary(
            BinaryOp::Subtract,
            Box::new(Expr::Integer(1)),
            Box::new(Expr::Unary(UnaryOp::IsNa, Box::new(value))),
        ),
        Aggregate::Sd | Aggregate::Var => Expr::Na(ColumnType::Double),
        Aggregate::Sum => Expr::Binary(BinaryOp::Add, Box::new(value), Box::new(Expr::Integer(0))),
        Aggregate::Mean => Expr::Binary(
            BinaryOp::Multiply,
            Box::new(value),
            Box::new(Expr::Double(1.0)),
        ),
        Aggregate::Min
        | Aggregate::Max
        | Aggregate::First
        | Aggregate::Last
        | Aggregate::Median => value,
    }
}

/// An aggregate over one value, the row of `i`'s, computed over a group that repeats it once per
/// match. With `na.rm` the aggregate keeps only the group's first row, so an `NA` is removed as R
/// removes it. Without, the group's first value stands in for the aggregate, with R's result type:
/// a `sum` is at least an integer and a `mean` a double, and the spread of one value is `NA`.
fn single_value(function: Aggregate, arg: &Expr, na_rm: bool) -> Expr {
    let first = || Expr::Aggregate {
        function: Aggregate::First,
        arg: Box::new(arg.clone()),
        na_rm: false,
    };
    match function {
        Aggregate::Length
        | Aggregate::Count
        | Aggregate::NUnique
        | Aggregate::Sd
        | Aggregate::Var => one_value(function, first()),
        _ if na_rm => Expr::Aggregate {
            function,
            arg: Box::new(Expr::IfElse(
                Box::new(Expr::Column(FIRST_OF_ROW.into())),
                Box::new(arg.clone()),
                Box::new(Expr::Na(ColumnType::Logical)),
            )),
            na_rm: true,
        },
        _ => one_value(function, first()),
    }
}

/// R's integer `sum` is an integer when the total fits and a double when it does not, as both
/// base R and data.table's grouped sum return. The lowering sums integers in 64 bits, and frames
/// never hold `Int64` otherwise, so every `Int64` column of a result is such a sum.
fn narrow_sums(frame: DataFrame) -> Result<DataFrame> {
    let height = frame.height();
    let mut columns = Vec::with_capacity(frame.width());
    for column in frame.into_columns() {
        if column.dtype() != &DataType::Int64 {
            columns.push(column);
            continue;
        }
        let values = column.as_materialized_series().i64()?;
        // `i32::MIN` is R's `NA_integer_`, so a total of exactly that is out of range too.
        let fits = |value: Option<i64>| {
            value.is_none_or(|value| value > i64::from(i32::MIN) && value <= i64::from(i32::MAX))
        };
        let target = if fits(values.min()) && fits(values.max()) {
            DataType::Int32
        } else {
            DataType::Float64
        };
        columns.push(column.cast(&target)?);
    }
    Ok(DataFrame::new(height, columns)?)
}

/// Evaluates a query whose output nests an integer `sum` inside an expression, such as
/// `sum(v) - 1L`, in two stages: the aggregates first, each integer sum narrowed to an integer or a
/// double once its totals are known, and then the expressions over them. A single plan would have
/// to fix the sum's type before seeing the data, and R's sum is a double exactly when a total
/// overflows. `None` when the query has no such sum or an output does not collapse per group.
fn staged(table: &Table, schema: &Schema, query: &Query) -> Result<Option<DataFrame>> {
    let outputs: Vec<(PlSmallStr, &Expr)> = match &query.select {
        Select::Value(expr) => vec![(PlSmallStr::from_static("V1"), expr)],
        Select::Columns(columns) => columns
            .iter()
            .map(|(name, expr)| (name.clone(), expr))
            .collect(),
        Select::All | Select::Assign(_) => return Ok(None),
    };
    if !nests_integer_sum(schema, &query.select)? || matches!(query.rows, Rows::Join(_)) {
        return Ok(None);
    }
    let mut aggregates = Vec::new();
    let mut rewritten = Vec::with_capacity(outputs.len());
    for (name, expr) in &outputs {
        match group::rewrite(expr, &mut aggregates) {
            Some(expr) => rewritten.push((name.clone(), expr)),
            None => return Ok(None),
        }
    }
    let nulls = NullCounts::of(table.frame());
    let (plan, rows_schema) = rows(
        table.frame().clone().lazy(),
        schema,
        table.key(),
        &nulls,
        &query.rows,
    )?;
    let lower = Lowering {
        schema: &rows_schema,
        nulls: &nulls,
    };
    let temporaries: Vec<(PlSmallStr, Expr)> = aggregates
        .into_iter()
        .enumerate()
        .map(|(index, expr)| (group::temporary(index), expr))
        .collect();
    let first = if query.by.is_empty() {
        let mut exprs = Vec::with_capacity(temporaries.len());
        for (name, expr) in &temporaries {
            exprs.push(lower.expr(expr)?.alias(name.clone()));
        }
        plan.select(exprs)
    } else {
        grouped(plan, &lower, &query.by, query.keyed, &temporaries)?
    };
    let first = narrow_sums(first.collect()?)?;
    let first_schema = Table::new(first.clone())?.schema();
    let first_nulls = NullCounts::of(&first);
    let lower = Lowering {
        schema: &first_schema,
        nulls: &first_nulls,
    };
    let mut exprs = Vec::with_capacity(query.by.len() + rewritten.len());
    for (name, _) in &query.by {
        exprs.push(col(name.clone()));
    }
    for (name, expr) in &rewritten {
        exprs.push(lower.expr(expr)?.alias(name.clone()));
    }
    Ok(Some(first.lazy().select(exprs).collect()?))
}

/// Whether an output of `j` nests an integer `sum` inside an expression, as `sum(v) - 1L` does.
fn nests_integer_sum(schema: &Schema, select: &Select) -> Result<bool> {
    let typer = Typer { schema };
    let outputs: Vec<&Expr> = match select {
        Select::Value(expr) => vec![expr],
        Select::Columns(columns) => columns.iter().map(|(_, expr)| expr).collect(),
        Select::All | Select::Assign(_) => return Ok(false),
    };
    for expr in outputs {
        if !matches!(expr, Expr::Aggregate { .. }) && has_integer_sum(&typer, expr)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether `expr` sums an integer or logical vector anywhere.
fn has_integer_sum(typer: &Typer, expr: &Expr) -> Result<bool> {
    Ok(match expr {
        Expr::Aggregate {
            function: Aggregate::Sum,
            arg,
            ..
        } => typer.expr(arg)? != ColumnType::Double,
        Expr::Aggregate { arg, .. }
        | Expr::Unary(_, arg)
        | Expr::Head(arg, _)
        | Expr::Rank { arg, .. }
        | Expr::Window(arg, _) => has_integer_sum(typer, arg)?,
        Expr::Binary(_, left, right) | Expr::Correlation(left, right) => {
            has_integer_sum(typer, left)? || has_integer_sum(typer, right)?
        }
        Expr::IfElse(test, yes, no) => {
            has_integer_sum(typer, test)?
                || has_integer_sum(typer, yes)?
                || has_integer_sum(typer, no)?
        }
        Expr::Call(_, args) => {
            for arg in args {
                if has_integer_sum(typer, arg)? {
                    return Ok(true);
                }
            }
            false
        }
        Expr::Integer(_)
        | Expr::Double(_)
        | Expr::Logical(_)
        | Expr::Character(_)
        | Expr::Date(_)
        | Expr::Datetime { .. }
        | Expr::Values(_)
        | Expr::Na(_)
        | Expr::Column(_)
        | Expr::Count => false,
    })
}

/// Collects the integer `sum`s inside an expression.
fn integer_sums(typer: &Typer, expr: &Expr, sums: &mut Vec<Expr>) -> Result<()> {
    match expr {
        Expr::Aggregate {
            function: Aggregate::Sum,
            arg,
            ..
        } if typer.expr(arg)? != ColumnType::Double => sums.push(expr.clone()),
        Expr::Aggregate { arg, .. }
        | Expr::Unary(_, arg)
        | Expr::Head(arg, _)
        | Expr::Rank { arg, .. }
        | Expr::Window(arg, _) => {
            integer_sums(typer, arg, sums)?;
        }
        Expr::Binary(_, left, right) | Expr::Correlation(left, right) => {
            integer_sums(typer, left, sums)?;
            integer_sums(typer, right, sums)?;
        }
        Expr::IfElse(test, yes, no) => {
            integer_sums(typer, test, sums)?;
            integer_sums(typer, yes, sums)?;
            integer_sums(typer, no, sums)?;
        }
        Expr::Call(_, args) => {
            for arg in args {
                integer_sums(typer, arg, sums)?;
            }
        }
        Expr::Integer(_)
        | Expr::Double(_)
        | Expr::Logical(_)
        | Expr::Character(_)
        | Expr::Date(_)
        | Expr::Datetime { .. }
        | Expr::Values(_)
        | Expr::Na(_)
        | Expr::Column(_)
        | Expr::Count => {}
    }
    Ok(())
}

/// The expression with each integer `sum(x)` taken over doubles, as `sum(x * 1.0)`, which is what
/// R's `sum` returns when the total overflows.
fn double_sums(typer: &Typer, expr: &Expr) -> Result<Expr> {
    let double = |arg: &Expr| double_sums(typer, arg).map(Box::new);
    Ok(match expr {
        Expr::Aggregate {
            function: Aggregate::Sum,
            arg,
            na_rm,
        } if typer.expr(arg)? != ColumnType::Double => Expr::Aggregate {
            function: Aggregate::Sum,
            arg: Box::new(Expr::Binary(
                BinaryOp::Multiply,
                double(arg)?,
                Box::new(Expr::Double(1.0)),
            )),
            na_rm: *na_rm,
        },
        Expr::Aggregate {
            function,
            arg,
            na_rm,
        } => Expr::Aggregate {
            function: *function,
            arg: double(arg)?,
            na_rm: *na_rm,
        },
        Expr::Unary(op, arg) => Expr::Unary(*op, double(arg)?),
        Expr::Head(arg, count) => Expr::Head(double(arg)?, *count),
        Expr::Binary(op, left, right) => Expr::Binary(*op, double(left)?, double(right)?),
        Expr::Correlation(left, right) => Expr::Correlation(double(left)?, double(right)?),
        Expr::IfElse(test, yes, no) => Expr::IfElse(double(test)?, double(yes)?, double(no)?),
        Expr::Rank { arg, descending } => Expr::Rank {
            arg: double(arg)?,
            descending: *descending,
        },
        Expr::Window(arg, keys) => Expr::Window(double(arg)?, keys.clone()),
        Expr::Call(function, args) => Expr::Call(
            function.clone(),
            args.iter()
                .map(|arg| double_sums(typer, arg))
                .collect::<Result<_>>()?,
        ),
        Expr::Integer(_)
        | Expr::Double(_)
        | Expr::Logical(_)
        | Expr::Character(_)
        | Expr::Date(_)
        | Expr::Datetime { .. }
        | Expr::Values(_)
        | Expr::Na(_)
        | Expr::Column(_)
        | Expr::Count => expr.clone(),
    })
}

/// The lazy plan for a query that does not assign, so tests and `explain` can inspect what the
/// planner receives.
pub fn plan(table: &Table, query: Query) -> Result<LazyFrame> {
    let query = bind_group_columns(query);
    if let Rows::Join(join) = &query.rows
        && join.each_i
    {
        return Err(Error::Query(
            "`by = .EACHI` runs as a join and then a grouping, so it has no single plan"
                .to_string(),
        ));
    }
    let schema = table.schema();
    let key = table.key().to_vec();
    let frame = table.frame().clone();
    let nulls = NullCounts::of(&frame);
    let (plan, schema) = rows(frame.lazy(), &schema, &key, &nulls, &query.rows)?;
    // A join changes which columns may hold nulls, so its output is treated as nullable.
    let nulls = if matches!(query.rows, Rows::Join(_)) {
        NullCounts::default()
    } else {
        nulls
    };
    let lower = Lowering {
        schema: &schema,
        nulls: &nulls,
    };
    match query.select {
        Select::All => {
            if !query.by.is_empty() {
                return Err(Error::Query("`by` needs a `j`".to_string()));
            }
            Ok(plan)
        }
        Select::Value(expr) if query.by.is_empty() => {
            Ok(plan.select([lower.expr(&expr)?.alias("V1")]))
        }
        Select::Value(expr) => grouped(
            plan,
            &lower,
            &query.by,
            query.keyed,
            &[(PlSmallStr::from_static("V1"), expr)],
        ),
        Select::Columns(columns) if query.by.is_empty() => {
            let mut exprs = Vec::with_capacity(columns.len());
            for (name, expr) in &columns {
                exprs.push(lower.expr(expr)?.alias(name.clone()));
            }
            Ok(plan.select(exprs))
        }
        Select::Columns(columns) => grouped(plan, &lower, &query.by, query.keyed, &columns),
        Select::Assign(_) => Err(Error::Query(
            "a `:=` query updates the table and has no plan of its own".to_string(),
        )),
    }
}

/// The type of each column a query produces, or of the vector it returns: the runtime
/// counterpart of the checker's result types, used to check a query before it runs. `key` is the
/// subject's key, which a join without `on` matches on.
///
/// An integer `sum` types as integer, although it yields a double when the total overflows.
pub fn result_type(schema: &Schema, key: &[PlSmallStr], query: &Query) -> Result<ResultType> {
    let typer = Typer { schema };
    let rows_schema = match &query.rows {
        Rows::Join(join) => {
            let i_schema = join.other.schema();
            let on = join_columns(join, key)?;
            comparison_types(schema, &i_schema, join, &on)?;
            join_rows_schema(schema, &i_schema, &on)?
        }
        Rows::Filter(filter) => {
            expect_logical(typer.expr(filter)?, "a row filter")?;
            schema.clone()
        }
        Rows::Order(keys) => {
            for key in keys {
                typer.expr(&key.expr)?;
            }
            schema.clone()
        }
        Rows::All | Rows::Positions(_) => schema.clone(),
    };
    let typer = Typer {
        schema: &rows_schema,
    };
    let mut columns = Vec::new();
    let each_i = matches!(&query.rows, Rows::Join(join) if join.each_i);
    if let Rows::Join(join) = &query.rows
        && join.each_i
    {
        if !query.by.is_empty() || matches!(query.select, Select::All | Select::Assign(_)) {
            return Err(Error::Query(
                "`by = .EACHI` needs a `j` and no other groups".to_string(),
            ));
        }
        let on = join_columns(join, key)?;
        let mut groups: Vec<JoinColumn> =
            join_layout(&schema.names(), &join.other.schema().names(), &on)
                .into_iter()
                .filter(|column| column.condition.is_some())
                .collect();
        groups.sort_by_key(|column| column.condition);
        for column in groups {
            columns.push((column.name.clone(), typer.expr(&Expr::Column(column.name))?));
        }
    }
    for (name, expr) in &query.by {
        columns.push((name.clone(), typer.expr(expr)?));
    }
    match &query.select {
        Select::All => Ok(ResultType::Table(match &query.rows {
            Rows::Join(join) => {
                join_schema(schema, &join.other.schema(), &join_columns(join, key)?)?
            }
            _ => rows_schema,
        })),
        Select::Value(expr) if query.by.is_empty() && !each_i => {
            Ok(ResultType::Vector(typer.expr(expr)?))
        }
        Select::Value(expr) => {
            columns.push((PlSmallStr::from_static("V1"), typer.expr(expr)?));
            Ok(ResultType::Table(Schema { columns }))
        }
        Select::Columns(selected) => {
            for (name, expr) in selected {
                columns.push((name.clone(), typer.expr(expr)?));
            }
            Ok(ResultType::Table(Schema { columns }))
        }
        Select::Assign(assignments) => {
            let mut columns = schema.columns.clone();
            for (name, expr) in assignments {
                match expr {
                    None => columns.retain(|(column, _)| column != name),
                    Some(expr) => {
                        let replaces = matches!(query.rows, Rows::All)
                            && query.by.is_empty()
                            && !collapses(expr);
                        let kind = typer.expr(expr)?;
                        match columns.iter_mut().find(|(column, _)| column == name) {
                            Some((_, existing)) => {
                                *existing = assigned_type(Some(*existing), kind, replaces)?;
                            }
                            None => columns.push((name.clone(), kind)),
                        }
                    }
                }
            }
            Ok(ResultType::Table(Schema { columns }))
        }
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum ResultType {
    Table(Schema),
    Vector(ColumnType),
}

/// Applies `i` to the plan and returns the schema of the rows it selects.
fn rows(
    plan: LazyFrame,
    schema: &Schema,
    key: &[PlSmallStr],
    nulls: &NullCounts,
    rows: &Rows,
) -> Result<(LazyFrame, Schema)> {
    let lower = Lowering { schema, nulls };
    Ok(match rows {
        Rows::All => (plan, schema.clone()),
        Rows::Filter(filter) => {
            expect_logical(Typer { schema }.expr(filter)?, "a row filter")?;
            (plan.filter(lower.expr(filter)?), schema.clone())
        }
        Rows::Order(keys) => {
            let typer = Typer { schema };
            let mut exprs = Vec::with_capacity(keys.len());
            let mut descending = Vec::with_capacity(keys.len());
            for key in keys {
                let mut value = lower.expr(&key.expr)?;
                // Polars sorts `NaN` above every number, so a descending sort would put it first,
                // where R's `order` puts it last with `NA`. Sorting on the value with `NaN` read as
                // null fixes that and keeps a single key on Polars' fast single-column sort.
                if typer.expr(&key.expr)? == ColumnType::Double {
                    value = value.fill_nan(lit(NULL));
                }
                exprs.push(value);
                descending.push(key.descending);
            }
            // The planner removes a sort whose order it judges unobserved, and it misjudges a
            // selected `ifelse` between two literals, which then lists its rows unsorted.
            let plan = plan.with_check_order(false);
            let options = SortMultipleOptions::default()
                .with_order_descending_multi(descending)
                .with_nulls_last(true)
                .with_maintain_order(true);
            (plan.sort_by_exprs(exprs, options), schema.clone())
        }
        Rows::Positions(positions) => {
            let index = Series::new(PlSmallStr::from_static("index"), positions.as_slice());
            let frame = plan.collect()?;
            let taken = frame.take(index.idx()?)?;
            (taken.lazy(), schema.clone())
        }
        Rows::Join(join) => {
            let on = join_columns(join, key)?;
            let i_schema = join.other.schema();
            let types = comparison_types(schema, &i_schema, join, &on)?;
            let i_plan = join.other.frame().clone().lazy();
            let joined = if on.iter().all(|condition| condition.op == Comparison::Equal) {
                join_plan(plan, schema, i_plan, &i_schema, join, &on, &types)?
            } else {
                non_equi_plan(plan, schema, i_plan, &i_schema, join, &on, &types)?
            };
            (joined, join_schema(schema, &i_schema, &on)?)
        }
    })
}

/// The conditions a join matches on. Without `on`, `x`'s key columns pair for equality in order
/// with `i`'s key columns, or with its leading columns when `i` has no key, and a shorter `i`
/// joins on a prefix of `x`'s key.
fn join_columns(join: &Join, key: &[PlSmallStr]) -> Result<Vec<On>> {
    if !join.on.is_empty() {
        return Ok(join.on.clone());
    }
    if key.is_empty() {
        return Err(Error::Query(
            "a join needs `on =` or a keyed table".to_string(),
        ));
    }
    let i_columns: Vec<&PlSmallStr> = if join.other.key().is_empty() {
        join.other.frame().get_column_names()
    } else {
        join.other.key().iter().collect()
    };
    Ok(key
        .iter()
        .zip(i_columns)
        .map(|(x_column, i_column)| On::equal(x_column.clone(), i_column.clone()))
        .collect())
}

/// Checks a join's conditions against both schemas, and gives for each condition the type both
/// sides compare in when their types differ. Integers meet doubles as doubles, two factors, or a
/// factor and a string, meet as strings, since factor codes index different level sets, and two
/// date-times meet in UTC, since their zones may differ.
fn comparison_types(
    x: &Schema,
    i: &Schema,
    join: &Join,
    on: &[On],
) -> Result<Vec<Option<DataType>>> {
    if join.roll != Roll::None && on.iter().any(|condition| condition.op != Comparison::Equal) {
        return Err(Error::Query(
            "a rolling join needs every join condition to be `==`".to_string(),
        ));
    }
    let numeric = |kind: ColumnType| {
        matches!(
            kind,
            ColumnType::Logical | ColumnType::Integer | ColumnType::Double
        )
    };
    on.iter()
        .map(|condition| {
            let x_type = x
                .column(&condition.x)
                .ok_or_else(|| Error::NoColumn(condition.x.to_string()))?;
            let i_type = i
                .column(&condition.i)
                .ok_or_else(|| Error::NoColumn(condition.i.to_string()))?;
            if condition.op != Comparison::Equal && !(numeric(x_type) && numeric(i_type)) {
                let (column, kind) = if numeric(x_type) {
                    (&condition.i, i_type)
                } else {
                    (&condition.x, x_type)
                };
                return Err(Error::Query(format!(
                    "the join condition `{} {} {}` compares numbers, but `{column}` is {}",
                    condition.x,
                    condition.op.symbol(),
                    condition.i,
                    kind.name()
                )));
            }
            Ok(match (x_type, i_type) {
                (ColumnType::Factor, ColumnType::Factor | ColumnType::Character)
                | (ColumnType::Character, ColumnType::Factor) => Some(DataType::String),
                (ColumnType::Integer, ColumnType::Double)
                | (ColumnType::Double, ColumnType::Integer) => Some(DataType::Float64),
                // A date-time's zone only changes how it prints, so two zones meet as UTC.
                (ColumnType::Datetime, ColumnType::Datetime) => Some(DataType::Datetime(
                    TimeUnit::Microseconds,
                    Some(TimeZone::UTC),
                )),
                (x_type, i_type) if x_type == i_type => None,
                (x_type, i_type) => {
                    return Err(Error::Query(format!(
                        "cannot join {} column `{}` to {} column `{}`",
                        x_type.name(),
                        condition.x,
                        i_type.name(),
                        condition.i
                    )));
                }
            })
        })
        .collect()
}

/// Which input a column of a join's output takes its values from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Side {
    X,
    I,
}

/// One column of a join's output.
#[derive(Clone, Debug)]
pub(crate) struct JoinColumn {
    pub(crate) name: PlSmallStr,
    pub(crate) side: Side,
    /// The column of `side` the values come from.
    pub(crate) source: PlSmallStr,
    /// The index of the condition whose `i` values the column carries, for a join column.
    pub(crate) condition: Option<usize>,
}

/// data.table's layout of a join's output, the single description the plan, the kernel and the
/// result type all follow. `x`'s columns come first, and a column a condition compares carries the
/// values of `i`'s column in its first condition. A further condition on the same column of `x`
/// adds a column `name.1`, `name.2`, ... after `x`'s columns, carrying that condition's `i`
/// values. Then come `i`'s columns no condition uses, an `i.` prefix marking a name `x` has.
/// A name that still repeats takes a further numeric suffix.
pub(crate) fn join_layout(x: &[&PlSmallStr], i: &[&PlSmallStr], on: &[On]) -> Vec<JoinColumn> {
    let mut layout = Vec::with_capacity(x.len() + i.len());
    for column in x {
        let condition = on.iter().position(|condition| condition.x == **column);
        layout.push(match condition {
            Some(index) => JoinColumn {
                name: (*column).clone(),
                side: Side::I,
                source: on[index].i.clone(),
                condition,
            },
            None => JoinColumn {
                name: (*column).clone(),
                side: Side::X,
                source: (*column).clone(),
                condition: None,
            },
        });
    }
    for (index, condition) in on.iter().enumerate() {
        let earlier = on[..index]
            .iter()
            .filter(|earlier| earlier.x == condition.x)
            .count();
        if earlier > 0 {
            layout.push(JoinColumn {
                name: format!("{}.{earlier}", condition.x).into(),
                side: Side::I,
                source: condition.i.clone(),
                condition: Some(index),
            });
        }
    }
    for column in i {
        if on.iter().any(|condition| condition.i == **column) {
            continue;
        }
        let name = if x.contains(column) {
            format!("{I_PREFIX}{column}").into()
        } else {
            (*column).clone()
        };
        layout.push(JoinColumn {
            name,
            side: Side::I,
            source: (*column).clone(),
            condition: None,
        });
    }
    // A generated name can collide with a real column, as `t.1` does when `x` has a column
    // `t.1`, so a repeated name takes the first free numeric suffix, as R's `make.unique` does.
    let mut taken: HashSet<PlSmallStr> = layout.iter().map(|column| column.name.clone()).collect();
    let mut seen = HashSet::with_capacity(layout.len());
    for column in &mut layout {
        if seen.insert(column.name.clone()) {
            continue;
        }
        let name = (1..)
            .map(|suffix| PlSmallStr::from(format!("{}.{suffix}", column.name)))
            .find(|name| !taken.contains(name))
            .unwrap_or_else(|| column.name.clone());
        taken.insert(name.clone());
        seen.insert(name.clone());
        column.name = name;
    }
    layout
}

/// The prefix data.table gives a column of `i` whose name `x` already uses.
pub(crate) const I_PREFIX: &str = "i.";
/// The prefix that names `x`'s own column inside a join's `j`.
const X_PREFIX: &str = "x.";
/// The suffix Polars gives the clashing column of the right side, chosen so that it cannot
/// collide with a real column name.
const CLASH_SUFFIX: &str = "\u{1}x";
/// A hidden column numbering the rows of `i`.
const I_ROW: &str = "\u{1}i_row";
/// A hidden column numbering the rows of `x`.
const X_ROW: &str = "\u{1}x_row";

fn join_plan(
    x: LazyFrame,
    x_schema: &Schema,
    i: LazyFrame,
    i_schema: &Schema,
    join: &Join,
    on: &[On],
    types: &[Option<DataType>],
) -> Result<LazyFrame> {
    let mut x = x;
    let mut i = i;
    // The result's join column is cast back to `i`'s type, because it carries `i`'s values.
    let mut restore = Vec::new();
    for (condition, common) in on.iter().zip(types) {
        let Some(common) = common else {
            continue;
        };
        let i_dtype = column_dtype(&i, &condition.i)?;
        x = x.with_column(factor::cast_expr(col(condition.x.clone()), common.clone()));
        i = i.with_column(factor::cast_expr(col(condition.i.clone()), common.clone()));
        restore.push((condition.i.clone(), i_dtype));
    }
    let left_on: Vec<PolarsExpr> = on
        .iter()
        .map(|condition| col(condition.i.clone()))
        .collect();
    let right_on: Vec<PolarsExpr> = on
        .iter()
        .map(|condition| col(condition.x.clone()))
        .collect();
    let rolling = match join.roll {
        Roll::None => None,
        Roll::Backward(limit) => Some((AsofStrategy::Backward, limit)),
        Roll::Forward(limit) => Some((AsofStrategy::Forward, limit)),
        Roll::Nearest => Some((AsofStrategy::Nearest, None)),
    };
    // `mult = "first"` or `"last"` keeps one match per row of `i`, and the matches of a row are
    // adjacent in the join's output, so a numbered `i` tells where each row's matches start and end.
    let i = if join.mult == Mult::All && rolling.is_none() {
        i
    } else {
        i.with_row_index(I_ROW, None)
    };
    // data.table matches an `NA` key to an `NA` key, which Polars does only when asked.
    let exact = |i: LazyFrame, how: JoinType| {
        i.join_builder()
            .with(x.clone())
            .left_on(left_on.clone())
            .right_on(right_on.clone())
            .how(how)
            .join_nulls(true)
            .maintain_order(MaintainOrderJoin::LeftRight)
            .suffix(CLASH_SUFFIX)
            .finish()
    };
    let joined = match rolling {
        None => keep_mult(
            exact(
                i,
                if join.drop_unmatched {
                    JoinType::Inner
                } else {
                    JoinType::Left
                },
            ),
            join.mult,
        ),
        Some((strategy, tolerance)) => {
            let rolled = on
                .last()
                .ok_or_else(|| Error::Query("a rolling join needs a join column".to_string()))?;
            let (x_roll, i_roll) = (&rolled.x, &rolled.i);
            let groups = &on[..on.len() - 1];
            // Polars' as-of join puts a row whose group key is null in no group, but data.table
            // matches `NA` with `NA`. Each group column is therefore grouped by two columns on
            // both sides: whether it is missing, and its value with a missing value filled by one
            // constant of its type.
            let mut by_names: Vec<PlSmallStr> = Vec::with_capacity(groups.len() * 2);
            let mut x_by: Vec<PolarsExpr> = Vec::with_capacity(groups.len() * 2);
            let mut i_by: Vec<PolarsExpr> = Vec::with_capacity(groups.len() * 2);
            for (index, condition) in groups.iter().enumerate() {
                let dtype = column_dtype(&i, &condition.i)?;
                let filled = |value: PolarsExpr| match &dtype {
                    DataType::String => value.fill_null(lit("")),
                    DataType::Categorical(..) | DataType::Enum(..) => {
                        value.cast(DataType::String).fill_null(lit(""))
                    }
                    other => value.fill_null(lit(0).cast(other.clone())),
                };
                let (missing, value) = (
                    PlSmallStr::from(format!("\u{1}by_missing{index}")),
                    PlSmallStr::from(format!("\u{1}by_value{index}")),
                );
                for (side, column) in [(&mut x_by, &condition.x), (&mut i_by, &condition.i)] {
                    side.push(col(column.clone()).is_null().alias(missing.clone()));
                    side.push(filled(col(column.clone())).alias(value.clone()));
                }
                by_names.push(missing);
                by_names.push(value);
            }
            let x_grouped = x.clone().with_columns(x_by);
            let options = AsOfOptions {
                strategy,
                tolerance: tolerance.map(|limit| Scalar::from(limit.abs())),
                tolerance_str: None,
                left_by: (!by_names.is_empty()).then(|| by_names.clone()),
                right_by: (!by_names.is_empty()).then(|| by_names.clone()),
                allow_eq: true,
                check_sortedness: false,
            };
            // A row of `i` with an exact match gets every match, as an equi-join does, and only
            // the others roll, each to a single row: the last of the rolled-to value's rows when
            // rolling forward and the first when rolling backward, which is the row an as-of join
            // picks.
            let matched = keep_mult(exact(i.clone(), JoinType::Inner), join.mult);
            let unmatched = i
                .with_columns(i_by)
                .join_builder()
                .with(x.clone().select(right_on.clone()))
                .left_on(left_on.clone())
                .right_on(right_on.clone())
                .how(JoinType::Anti)
                .join_nulls(true)
                .finish();
            // An as-of join walks both sides in order of the rolling column within each group, so
            // `i` is sorted first and restored to its own order afterwards. `x` is sorted the same
            // way, which is free when it is keyed on these columns.
            let mut sort_i: Vec<PolarsExpr> = groups
                .iter()
                .map(|condition| col(condition.i.clone()))
                .collect();
            sort_i.push(col(i_roll.clone()));
            let mut sort_x: Vec<PolarsExpr> = groups
                .iter()
                .map(|condition| col(condition.x.clone()))
                .collect();
            sort_x.push(col(x_roll.clone()));
            let options_sort = SortMultipleOptions::default()
                .with_maintain_order(true)
                .with_nulls_last(true);
            // Marks the rows of `x` so that an unmatched row of `i` is told apart from a match
            // whose values are `NA`.
            const MATCHED: &str = "\u{1}matched";
            let x = x_grouped
                .with_column(lit(true).alias(MATCHED))
                .sort_by_exprs(sort_x, options_sort.clone());
            let mut rolled = unmatched
                .sort_by_exprs(sort_i, options_sort)
                .join_builder()
                .with(x)
                .left_on([col(i_roll.clone())])
                .right_on([col(x_roll.clone())])
                .how(JoinType::AsOf(Box::new(options)))
                .suffix(CLASH_SUFFIX)
                .finish();
            if join.drop_unmatched {
                rolled = rolled.filter(col(MATCHED).is_not_null());
            }
            concat(
                [matched, rolled.drop(by_name([MATCHED], true, false))],
                UnionArgs {
                    diagonal: true,
                    ..Default::default()
                },
            )?
            .sort(
                [I_ROW],
                SortMultipleOptions::default().with_maintain_order(true),
            )
        }
    };
    Ok(joined.select(layout_exprs(x_schema, i_schema, on, &restore)))
}

/// The plan for a join with an ordering condition. It is the reference the join kernel is tested
/// against, since the kernel runs every such join: the rows of `i` pair with the rows of `x` that
/// meet the equality conditions (every row of `x` when there are none), the pairs that fail an
/// ordering condition drop, and the surviving rows of `x` gather in `i`'s order and then `x`'s.
fn non_equi_plan(
    x: LazyFrame,
    x_schema: &Schema,
    i: LazyFrame,
    i_schema: &Schema,
    join: &Join,
    on: &[On],
    types: &[Option<DataType>],
) -> Result<LazyFrame> {
    let x = x.with_row_index(X_ROW, None);
    let i = i.with_row_index(I_ROW, None);
    let key = |side: &str, index: usize| format!("\u{1}{side}{index}");
    let mut x_keys = vec![col(X_ROW)];
    let mut i_keys = vec![col(I_ROW)];
    let (mut left_on, mut right_on) = (Vec::new(), Vec::new());
    let mut holds = lit(true);
    for (index, (condition, common)) in on.iter().zip(types).enumerate() {
        let (x_key, i_key) = (key("x", index), key("i", index));
        let common = match condition.op {
            Comparison::Equal => common.clone(),
            _ => Some(DataType::Float64),
        };
        let (mut x_value, mut i_value) = (col(condition.x.clone()), col(condition.i.clone()));
        if let Some(common) = common {
            x_value = factor::cast_expr(x_value, common.clone());
            i_value = factor::cast_expr(i_value, common);
        }
        x_keys.push(x_value.alias(x_key.clone()));
        i_keys.push(i_value.alias(i_key.clone()));
        let (x_value, i_value) = (col(x_key.clone()), col(i_key.clone()));
        let ordered = |compare: PolarsExpr| {
            x_value
                .clone()
                .is_not_nan()
                .and(i_value.clone().is_not_nan())
                .and(compare)
        };
        let same_missing = (x_value.clone().is_null().and(i_value.clone().is_null()))
            .or(x_value.clone().is_nan().and(i_value.clone().is_nan()));
        let met = match condition.op {
            Comparison::Equal => {
                left_on.push(col(i_key));
                right_on.push(col(x_key));
                continue;
            }
            Comparison::Less => ordered(x_value.clone().lt(i_value.clone())),
            Comparison::Greater => ordered(x_value.clone().gt(i_value.clone())),
            Comparison::LessEqual => {
                ordered(x_value.clone().lt_eq(i_value.clone())).or(same_missing)
            }
            Comparison::GreaterEqual => {
                ordered(x_value.clone().gt_eq(i_value.clone())).or(same_missing)
            }
        };
        holds = holds.and(met.fill_null(lit(false)));
    }
    if left_on.is_empty() {
        // Every row of `i` pairs with every row of `x`.
        const ALL: &str = "\u{1}all";
        x_keys.push(lit(0i32).alias(ALL));
        i_keys.push(lit(0i32).alias(ALL));
        left_on.push(col(ALL));
        right_on.push(col(ALL));
    }
    let pairs = i
        .clone()
        .select(i_keys)
        .join_builder()
        .with(x.clone().select(x_keys))
        .left_on(left_on)
        .right_on(right_on)
        .how(JoinType::Inner)
        .join_nulls(true)
        .suffix(CLASH_SUFFIX)
        .finish()
        .filter(holds)
        .select([col(I_ROW), col(X_ROW)]);
    let matched = i
        .join_builder()
        .with(pairs)
        .left_on([col(I_ROW)])
        .right_on([col(I_ROW)])
        .how(if join.drop_unmatched {
            JoinType::Inner
        } else {
            JoinType::Left
        })
        .finish()
        .sort(
            [I_ROW, X_ROW],
            SortMultipleOptions::default()
                .with_nulls_last(true)
                .with_maintain_order(true),
        );
    let joined = keep_mult(matched, join.mult)
        .join_builder()
        .with(x)
        .left_on([col(X_ROW)])
        .right_on([col(X_ROW)])
        .how(JoinType::Left)
        .maintain_order(MaintainOrderJoin::Left)
        .suffix(CLASH_SUFFIX)
        .finish();
    Ok(joined.select(layout_exprs(x_schema, i_schema, on, &[])))
}

/// `mult = "first"` or `"last"`: keeps one row of each run of equal [`I_ROW`]s.
fn keep_mult(joined: LazyFrame, mult: Mult) -> LazyFrame {
    let neighbour = match mult {
        Mult::All => return joined,
        Mult::First => 1,
        Mult::Last => -1,
    };
    joined.filter(
        col(I_ROW)
            .neq(col(I_ROW).shift(lit(neighbour)))
            .fill_null(lit(true)),
    )
}

/// The final selection of a join plan in which `i` is the left side, so a column of `x` whose
/// name `i` also has carries Polars' clash suffix. `restore` casts a join column back to `i`'s
/// type after it was matched in a common one.
fn layout_exprs(
    x_schema: &Schema,
    i_schema: &Schema,
    on: &[On],
    restore: &[(PlSmallStr, DataType)],
) -> Vec<PolarsExpr> {
    join_layout(&x_schema.names(), &i_schema.names(), on)
        .into_iter()
        .map(|column| {
            let value = match column.side {
                Side::X if i_schema.column(&column.source).is_some() => {
                    col(format!("{}{CLASH_SUFFIX}", column.source))
                }
                Side::X => col(column.source.clone()),
                Side::I => match restore
                    .iter()
                    .find(|(restored, _)| *restored == column.source)
                {
                    Some((_, dtype)) => {
                        factor::cast_expr(col(column.source.clone()), dtype.clone())
                    }
                    None => col(column.source.clone()),
                },
            };
            value.alias(column.name)
        })
        .collect()
}

fn column_dtype(i: &LazyFrame, column: &str) -> Result<DataType> {
    let schema = i.clone().collect_schema()?;
    Ok(schema
        .get(column)
        .ok_or_else(|| Error::NoColumn(column.to_string()))?
        .clone())
}

/// The schema of a join's output, following [`join_layout`].
fn join_schema(x: &Schema, i: &Schema, on: &[On]) -> Result<Schema> {
    let columns = join_layout(&x.names(), &i.names(), on)
        .into_iter()
        .map(|column| {
            let side = match column.side {
                Side::X => x,
                Side::I => i,
            };
            let kind = side
                .column(&column.source)
                .ok_or_else(|| Error::NoColumn(column.source.to_string()))?;
            Ok((column.name, kind))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Schema { columns })
}

/// The columns `j` and `by` can read after a join: its output, and every column of either side
/// by prefix, as [`prefixed_copies`] provides them.
fn join_rows_schema(x: &Schema, i: &Schema, on: &[On]) -> Result<Schema> {
    let mut schema = join_schema(x, i, on)?;
    for (prefix, side) in [(X_PREFIX, x), (I_PREFIX, i)] {
        for (name, kind) in &side.columns {
            let prefixed = PlSmallStr::from(format!("{prefix}{name}"));
            if schema.column(&prefixed).is_none() {
                schema.columns.push((prefixed, *kind));
            }
        }
    }
    Ok(schema)
}

fn grouped(
    plan: LazyFrame,
    lower: &Lowering,
    by: &[(PlSmallStr, Expr)],
    keyed: bool,
    columns: &[(PlSmallStr, Expr)],
) -> Result<LazyFrame> {
    let mut groups = Vec::with_capacity(by.len());
    for (name, expr) in by {
        groups.push(lower.expr(expr)?.alias(name.clone()));
    }
    let mut aggregations = Vec::with_capacity(columns.len());
    let mut expands = Vec::new();
    for (name, expr) in columns {
        if !collapses(expr) {
            expands.push(name.clone());
        }
        aggregations.push(lower.expr(expr)?.alias(name.clone()));
    }
    // data.table keeps groups in order of first appearance for `by` and sorts them for `keyby`.
    let mut result = if keyed {
        let names: Vec<PlSmallStr> = by.iter().map(|(name, _)| name.clone()).collect();
        plan.group_by(groups)
            .agg(aggregations)
            .sort(names, SortMultipleOptions::default().with_nulls_last(false))
    } else {
        plan.group_by_stable(groups).agg(aggregations)
    };
    if !expands.is_empty() {
        result = result.explode(
            by_name(expands, true, false),
            ExplodeOptions {
                empty_as_null: false,
                keep_nulls: true,
            },
        );
    }
    Ok(result)
}

/// Whether an expression yields one value per group. One that does not (`head`, or a plain
/// column) yields a list per group, which is exploded into rows as data.table recycles it.
pub(crate) fn collapses(expr: &Expr) -> bool {
    match expr {
        Expr::Aggregate { .. } | Expr::Count | Expr::Correlation(..) => true,
        Expr::Integer(_)
        | Expr::Double(_)
        | Expr::Logical(_)
        | Expr::Character(_)
        | Expr::Date(_)
        | Expr::Datetime { .. }
        | Expr::Na(_) => true,
        Expr::Column(_)
        | Expr::Values(_)
        | Expr::Head(..)
        | Expr::Rank { .. }
        | Expr::Window(..) => false,
        Expr::Call(function, args) => match (function, args.as_slice()) {
            (Function::IsIn, [x, _]) => collapses(x),
            (function, _) if function.reads_order() => false,
            _ => args.iter().all(collapses),
        },
        Expr::Unary(_, arg) => collapses(arg),
        Expr::Binary(_, left, right) => collapses(left) && collapses(right),
        Expr::IfElse(test, yes, no) => collapses(test) && collapses(yes) && collapses(no),
    }
}

/// Whether an expression is given values rather than computed from the frame's rows, so that as
/// the values of `is_in` it is the same set whichever rows the frame holds.
pub(crate) fn is_constant(expr: &Expr) -> bool {
    matches!(
        expr,
        Expr::Integer(_)
            | Expr::Double(_)
            | Expr::Logical(_)
            | Expr::Character(_)
            | Expr::Date(_)
            | Expr::Datetime { .. }
            | Expr::Na(_)
            | Expr::Values(_)
    )
}

/// Lowers `:=`. Each new column is computed by one projection of the plan, and then replaces or
/// joins the table's column list in place, so the columns not assigned are never touched. The
/// whole update is computed before the table changes, so an update that fails leaves it intact.
fn assign(
    table: &mut Table,
    schema: &Schema,
    rows: &Rows,
    by: &[(PlSmallStr, Expr)],
    assignments: &[(PlSmallStr, Option<Expr>)],
    kernels: bool,
    warnings: &mut Vec<Warning>,
) -> Result<()> {
    let typer = Typer { schema };
    // A new column whose value nests an integer `sum`, such as `sum(v) - 1L`, is a double when a
    // total overflows, because R's `sum` then returns a double. The value is computed as written
    // and again with each such sum taken over doubles, and probes holding the sums themselves, kept
    // in 64 bits, tell which of the two to keep once the totals are known.
    let mut alternatives = Vec::new();
    for (index, (name, expr)) in assignments.iter().enumerate() {
        let Some(expr) = expr else { continue };
        let plain_sum = matches!(
            expr,
            Expr::Aggregate {
                function: Aggregate::Sum,
                ..
            }
        );
        if schema.column(name).is_none() && !plain_sum && has_integer_sum(&typer, expr)? {
            let mut probes = Vec::new();
            integer_sums(&typer, expr, &mut probes)?;
            alternatives.push((index, double_sums(&typer, expr)?, probes));
        }
    }
    if kernels
        && by.is_empty()
        && alternatives.is_empty()
        && assign_with_kernels(table, schema, rows, assignments)?
    {
        return drop_removed(table, assignments);
    }
    let frame = table.frame().clone();
    let nulls = NullCounts::of(&frame);
    let lower = Lowering {
        schema,
        nulls: &nulls,
    };
    let filter = match rows {
        Rows::All => None,
        Rows::Filter(filter) => {
            expect_logical(typer.expr(filter)?, "a row filter")?;
            Some(lower.expr(filter)?)
        }
        _ => {
            return Err(Error::Query(
                "`:=` takes a logical row filter or no `i`".to_string(),
            ));
        }
    };
    let mut groups = Vec::with_capacity(by.len());
    for (name, expr) in by {
        groups.push(lower.expr(expr)?.alias(name.clone()));
    }
    let whole = filter.is_none() && groups.is_empty();
    let mut targets = Vec::with_capacity(assignments.len());
    // For each alternative, the index of the target it may replace.
    let mut replaced = Vec::with_capacity(alternatives.len());
    // A value written into a narrower column, with the index of its target: it is computed again
    // in its own type, and comparing the two finds a value the conversion changed.
    let mut conversions = Vec::new();
    for (index, (name, expr)) in assignments.iter().enumerate() {
        if alternatives
            .iter()
            .any(|(alternative, _, _)| *alternative == index)
        {
            replaced.push(targets.len());
        }
        let existing = schema.column(name);
        let Some(expr) = expr else {
            if existing.is_none() {
                return Err(Error::Query(format!(
                    "cannot remove `{name}`: the table has no such column"
                )));
            }
            continue;
        };
        let replaces = whole && !collapses(expr);
        let natural = typer.expr(expr)?;
        let kind = assigned_type(existing, natural, replaces)?;
        if existing.is_some() && parses(natural, kind) {
            warnings.push(Warning::Parsed {
                column: name.clone(),
                to: kind,
            });
        } else if existing.is_some() && narrows(natural, kind) {
            conversions.push((targets.len(), expr, natural));
        }
        let levels = match existing {
            Some(ColumnType::Factor) if !replaces => {
                factor::levels(frame.column(name)?.dtype()).cloned()
            }
            _ => None,
        };
        // A new column holding an integer sum is a double when a total overflows, as data.table's
        // gsum makes it, so the sum stays 64-bit until the result is narrowed below. Written into
        // an existing column, the value is coerced to that column's type instead.
        let widens = existing.is_none()
            && matches!(
                expr,
                Expr::Aggregate {
                    function: Aggregate::Sum,
                    arg,
                    ..
                } if typer.expr(arg)? != ColumnType::Double
            );
        targets.push(Target {
            name: name.clone(),
            expr,
            kind,
            natural,
            levels,
            widens,
        });
    }
    let primaries = targets.len();
    let mut hidden = 0;
    let mut hidden_name = || {
        hidden += 1;
        PlSmallStr::from(format!("\u{1}assign{hidden}"))
    };
    for (_, doubled, probes) in &alternatives {
        targets.push(Target {
            name: hidden_name(),
            expr: doubled,
            kind: typer.expr(doubled)?,
            natural: typer.expr(doubled)?,
            levels: None,
            widens: false,
        });
        for probe in probes {
            targets.push(Target {
                name: hidden_name(),
                expr: probe,
                kind: ColumnType::Integer,
                natural: ColumnType::Integer,
                levels: None,
                widens: true,
            });
        }
    }
    for (_, expr, natural) in &conversions {
        targets.push(Target {
            name: hidden_name(),
            expr,
            kind: *natural,
            natural: *natural,
            levels: None,
            widens: false,
        });
    }
    let result = match &filter {
        _ if targets.is_empty() => None,
        // An aggregate, or a group, must see only the selected rows, which an expression over the
        // whole frame would not, so such an update computes on the filtered rows and scatters the
        // results back. A row-wise update keeps the cheaper `when(filter)` form below.
        Some(filter)
            if !groups.is_empty() || targets.iter().any(|target| !row_wise(target.expr)) =>
        {
            Some(assign_filtered(
                &frame,
                &lower,
                filter.clone(),
                &groups,
                &targets,
            )?)
        }
        _ => {
            let mut computed = Vec::with_capacity(targets.len());
            for target in &targets {
                let mut value = lower.expr(target.expr)?;
                if !groups.is_empty() {
                    value = value.over(groups.clone())?;
                }
                value = target.store(value);
                if let Some(filter) = &filter {
                    let otherwise = if schema.column(&target.name).is_some() {
                        target.store(col(target.name.clone()))
                    } else {
                        target.store(lit(NULL))
                    };
                    value = when(filter.clone()).then(value).otherwise(otherwise);
                }
                computed.push(value.alias(target.name.clone()));
            }
            // `with_columns` broadcasts a value that collapses to one row, where `select` would not.
            let names: Vec<PolarsExpr> = targets
                .iter()
                .map(|target| col(target.name.clone()))
                .collect();
            Some(
                frame
                    .lazy()
                    .with_columns(computed)
                    .select(names)
                    .collect()?,
            )
        }
    };
    let mut columns = Vec::with_capacity(primaries);
    if let Some(result) = result {
        let result = narrow_sums(result)?;
        let mut computed = result.into_columns();
        let mut extras = computed.split_off(primaries).into_iter();
        for ((_, _, probes), target) in alternatives.iter().zip(replaced) {
            let doubled = extras.next();
            let overflowed = extras
                .by_ref()
                .take(probes.len())
                .any(|probe| probe.dtype() == &DataType::Float64);
            if let (true, Some(doubled), Some(slot)) =
                (overflowed, doubled, computed.get_mut(target))
            {
                let name = slot.name().clone();
                *slot = doubled.with_name(name);
            }
        }
        for ((target, _, _), natural) in conversions.iter().zip(extras) {
            if let Some(stored) = computed.get(*target)
                && let Some(warning) = conversion_warning(stored, &natural, targets[*target].kind)?
            {
                warnings.push(warning);
            }
        }
        for (column, target) in computed.into_iter().zip(&targets) {
            columns.push(match &target.levels {
                Some(levels) => relevel(column, levels)?,
                None => column,
            });
        }
    }
    for column in columns {
        table.set_column(column)?;
    }
    drop_removed(table, assignments)
}

fn drop_removed(table: &mut Table, assignments: &[(PlSmallStr, Option<Expr>)]) -> Result<()> {
    for (name, expr) in assignments {
        if expr.is_none() {
            table.drop_column(name)?;
        }
    }
    Ok(())
}

/// A row-wise `:=` into logical, integer or double columns, evaluated by the kernels instead of
/// a Polars plan. A filtered update writes the selected rows into the column's buffer in place,
/// so a loop of small updates costs what the rows it touches cost, not the whole column. Gives
/// `false`, having changed nothing, when an expression or a target is outside what the kernels
/// cover, and the caller then runs the Polars plan.
fn assign_with_kernels(
    table: &mut Table,
    schema: &Schema,
    rows: &Rows,
    assignments: &[(PlSmallStr, Option<Expr>)],
) -> Result<bool> {
    let typer = Typer { schema };
    let height = table.height();
    let filtered = match rows {
        Rows::All => false,
        Rows::Filter(filter) => {
            expect_logical(typer.expr(filter)?, "a row filter")?;
            true
        }
        _ => return Ok(false),
    };
    // What the types alone decide is checked before the rows are selected, so an update the plan
    // has to run builds no row index on the way there.
    let mut targets = Vec::with_capacity(assignments.len());
    for (name, expr) in assignments {
        let existing = schema.column(name);
        let Some(expr) = expr else {
            if existing.is_none() {
                return Err(Error::Query(format!(
                    "cannot remove `{name}`: the table has no such column"
                )));
            }
            continue;
        };
        if !row_wise(expr) || matches!(existing, Some(ColumnType::Factor | ColumnType::Character)) {
            return Ok(false);
        }
        let replaces = !filtered && !collapses(expr);
        let natural = typer.expr(expr)?;
        let kind = assigned_type(existing, natural, replaces)?;
        // A narrowing or parsing write may warn, which the plan's update checks for.
        if existing.is_some() && (narrows(natural, kind) || parses(natural, kind)) {
            return Ok(false);
        }
        targets.push((name, expr, kind, existing.is_some()));
    }
    let indexed = match rows {
        Rows::Filter(filter) => indexed_rows(table, schema, filter),
        _ => None,
    };
    let scanned = match rows {
        Rows::Filter(filter) if indexed.is_none() => {
            let evaluator = Evaluator {
                frame: table.frame(),
                schema,
                rows: None,
            };
            let Some(selected) = evaluator
                .eval(filter)
                .and_then(|value| selected_rows(value, height))
            else {
                return Ok(false);
            };
            Some(selected)
        }
        _ => None,
    };
    let selected = match &indexed {
        Some((index, value)) => Some(index.rows(*value)),
        None => scanned.as_deref(),
    };
    // Every value is computed before any column changes, because each one reads the table as it
    // was before the update. A value the kernels cannot write into its rows is found here too,
    // while the table still holds every column.
    let mut values = Vec::with_capacity(targets.len());
    {
        let evaluator = Evaluator {
            frame: table.frame(),
            schema,
            rows: selected,
        };
        for (name, expr, kind, exists) in targets {
            let Some(value) = evaluator.eval(expr).and_then(|value| value.cast(kind)) else {
                return Ok(false);
            };
            if let Some(selected) = selected {
                let stored = match exists {
                    true => table.frame().column(name)?.dtype().clone(),
                    false => dtype(kind),
                };
                if !scatters(&stored, selected.len(), &value) {
                    return Ok(false);
                }
            }
            values.push((name, kind, exists, value));
        }
    }
    for (name, kind, exists, value) in values {
        let column = match selected {
            None => value
                .into_vector(height)
                .ok_or_else(|| Error::Query(format!("cannot write into column `{name}`")))?
                .into_column(name.clone()),
            Some(selected) => {
                let column = if exists {
                    table.take_column(name)?
                } else {
                    // A new column is `NA` outside the selected rows.
                    Vector::null(kind, height)
                        .ok_or_else(|| Error::Query(format!("cannot write into column `{name}`")))?
                        .into_column(name.clone())
                };
                scatter(column, selected, value)?
            }
        };
        table.put_column(column)?;
    }
    Ok(true)
}

/// The rows a filter of the shape `column == literal` selects, read from the column's row index
/// when the table holds one. The index lists exactly the rows whose value equals the literal: a
/// missing value is in no bucket, as `NA == literal` selects no row.
fn indexed_rows(table: &mut Table, schema: &Schema, filter: &Expr) -> Option<(Arc<RowIndex>, i64)> {
    let Expr::Binary(BinaryOp::Equal, left, right) = filter else {
        return None;
    };
    let (name, literal) = match (&**left, &**right) {
        (Expr::Column(name), literal) | (literal, Expr::Column(name)) => (name, literal),
        _ => return None,
    };
    let value = match (schema.column(name)?, literal) {
        (ColumnType::Integer, Expr::Integer(value)) if *value != i32::MIN => i64::from(*value),
        (ColumnType::Integer, Expr::Double(value))
            if value.fract() == 0.0 && value.abs() < f64::from(i32::MAX) =>
        {
            *value as i64
        }
        (ColumnType::Factor, Expr::Character(label)) => {
            let dtype = table.frame().column(name).ok()?.dtype();
            match factor::levels(dtype)?.position(label) {
                Some(code) => i64::from(code),
                // No row holds a label the factor lacks.
                None => -1,
            }
        }
        _ => return None,
    };
    Some((table.row_index(name)?, value))
}

/// One column that `:=` writes.
struct Target<'a> {
    name: PlSmallStr,
    expr: &'a Expr,
    kind: ColumnType,
    /// The type the value computes to before it is stored as `kind`.
    natural: ColumnType,
    /// The levels of an existing factor column that the value is written into by label. A label
    /// the factor lacks becomes a new level, as data.table adds it.
    levels: Option<Arc<Levels>>,
    /// The value is an integer sum kept in 64 bits, narrowed once its totals are known.
    widens: bool,
}

impl Target<'_> {
    /// The value as the column stores it. A factor written into an existing factor goes through
    /// its labels, and a factor that becomes the whole column keeps its own levels.
    fn store(&self, value: PolarsExpr) -> PolarsExpr {
        match (&self.levels, self.kind) {
            _ if self.widens => value.cast(DataType::Int64),
            (Some(_), _) => factor::text_expr(value),
            (None, ColumnType::Factor) => value,
            (None, kind) if self.natural == ColumnType::Factor => {
                convert(value, self.natural, kind)
            }
            (None, kind) if parses(self.natural, kind) => parse_strings(value, kind),
            // Polars casts NaN to `true`, where R's `as.logical(NaN)` is `NA`.
            (None, ColumnType::Logical) => when(value.clone().cast(DataType::Float64).is_nan())
                .then(lit(NULL).cast(DataType::Boolean))
                .otherwise(value.cast(DataType::Boolean)),
            (None, kind) => value.cast(dtype(kind)),
        }
    }
}

/// Whether writing a `natural` value into a `kind` column parses strings.
fn parses(natural: ColumnType, kind: ColumnType) -> bool {
    natural == ColumnType::Character
        && matches!(
            kind,
            ColumnType::Logical | ColumnType::Integer | ColumnType::Double
        )
}

/// Strings parsed as R parses them into `kind`: `as.logical` knows only the spellings of `TRUE`
/// and `FALSE`, `as.numeric` reads what [`parse_number`] reads, and `as.integer` truncates that
/// number toward zero, so `"3.7"` is 3. Anything else is `NA`.
fn parse_strings(value: PolarsExpr, kind: ColumnType) -> PolarsExpr {
    match kind {
        ColumnType::Logical => {
            let spelled = |spellings: [&str; 4]| {
                let mut test = lit(false);
                for spelling in spellings {
                    test = test.or(value.clone().eq(lit(spelling)));
                }
                test
            };
            when(spelled(["TRUE", "true", "True", "T"]))
                .then(lit(true))
                .when(spelled(["FALSE", "false", "False", "F"]))
                .then(lit(false))
                .otherwise(lit(NULL).cast(DataType::Boolean))
        }
        ColumnType::Integer => value.map(
            |column| {
                // Under an `i`, the rows left alone arrive here already numbers.
                if column.dtype() != &DataType::String {
                    return column.cast(&DataType::Int32);
                }
                let name = column.name().clone();
                let strings = column.as_materialized_series().str()?;
                let parsed: Int32Chunked = strings
                    .iter()
                    .map(|text| {
                        let number = parse_number(text?)?;
                        // `i32::MIN` is R's `NA_integer_`, so it is out of range too.
                        (number.is_finite()
                            && number > f64::from(i32::MIN)
                            && number < f64::from(i32::MAX) + 1.0)
                            .then(|| number.trunc() as i32)
                    })
                    .collect();
                Ok(parsed.with_name(name).into_column())
            },
            |_, field| Ok(Field::new(field.name().clone(), DataType::Int32)),
        ),
        _ => value.map(
            |column| {
                if column.dtype() != &DataType::String {
                    return column.cast(&DataType::Float64);
                }
                let name = column.name().clone();
                let strings = column.as_materialized_series().str()?;
                let parsed: Float64Chunked =
                    strings.iter().map(|text| parse_number(text?)).collect();
                Ok(parsed.with_name(name).into_column())
            },
            |_, field| Ok(Field::new(field.name().clone(), DataType::Float64)),
        ),
    }
}

/// Whether writing a `natural` value into a `kind` column can change it: a double into an integer
/// column, or a number into a logical one.
fn narrows(natural: ColumnType, kind: ColumnType) -> bool {
    matches!(
        (natural, kind),
        (ColumnType::Double, ColumnType::Integer)
            | (
                ColumnType::Integer | ColumnType::Double,
                ColumnType::Logical
            )
    )
}

/// The warning for the first value a narrowing write changed, comparing the value computed in its
/// own type, `natural`, with what the column stores.
fn conversion_warning(
    stored: &Column,
    natural: &Column,
    to: ColumnType,
) -> Result<Option<Warning>> {
    let (natural_values, stored_values) = (
        natural.cast(&DataType::Float64)?,
        stored.cast(&DataType::Float64)?,
    );
    let changed = natural_values
        .as_materialized_series()
        .f64()?
        .iter()
        .zip(stored_values.as_materialized_series().f64()?.iter())
        .position(|pair| match pair {
            (Some(value), Some(kept)) => value != kept,
            // NaN has no integer or logical form, so it becomes NA without a warning, as in R.
            (Some(value), None) => !value.is_nan(),
            (None, _) => false,
        });
    let Some(row) = changed else {
        return Ok(None);
    };
    let text = |value: AnyValue| match value {
        AnyValue::Null => "NA".to_string(),
        AnyValue::Boolean(value) => if value { "TRUE" } else { "FALSE" }.to_string(),
        AnyValue::Float64(value) => r_double(value),
        value => value.to_string(),
    };
    Ok(Some(Warning::Converted {
        column: stored.name().clone(),
        to,
        value: text(natural.get(row)?),
        stored: text(stored.get(row)?),
    }))
}

/// Text read as a number as R's `as.numeric` reads it: C white space around the number is
/// allowed, `Inf`, `infinity` and `NaN` in any case and hexadecimal (`0x1.8p3`) are numbers, and
/// anything else is `NA`. Decimals are correctly rounded.
fn parse_number(text: &str) -> Option<f64> {
    let body = text.trim_matches(|character: char| {
        matches!(character, ' ' | '\t' | '\n' | '\u{b}' | '\u{c}' | '\r')
    });
    let (negative, magnitude) = match body.as_bytes().first()? {
        b'-' => (true, &body[1..]),
        b'+' => (false, &body[1..]),
        _ => (false, body),
    };
    let value = match magnitude.get(..2) {
        Some("0x" | "0X") => hexadecimal(&magnitude[2..])?,
        // Rust's reader accepts one sign of its own, which would let `-+1` through.
        _ if magnitude.starts_with(['+', '-']) => return None,
        _ => magnitude.parse::<f64>().ok()?,
    };
    Some(if negative { -value } else { value })
}

/// The digits of a hexadecimal number after its `0x`: hexadecimal digits with an optional
/// point, then an optional `p` and a decimal power of two. The result is correctly rounded,
/// except that R reads a power of two below -1023 as zero whatever the digits, because it
/// divides by that power computed as a double, which overflows.
fn hexadecimal(text: &str) -> Option<f64> {
    let (digits, power) = match text.find(['p', 'P']) {
        Some(at) => (&text[..at], Some(&text[at + 1..])),
        None => (text, None),
    };
    let power: i64 = match power {
        None => 0,
        Some(power) => {
            let unsigned = power.strip_prefix(['+', '-']).unwrap_or(power);
            if unsigned.is_empty() || !unsigned.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            // A power beyond any double's range only needs its sign and a large size.
            let size = unsigned.parse::<i64>().unwrap_or(i64::MAX).min(1 << 20);
            if power.starts_with('-') { -size } else { size }
        }
    };
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    if whole.is_empty() && fraction.is_empty() {
        return None;
    }
    // The leading 64 bits of the digits, the power of two they are scaled by, and whether any
    // nonzero digit fell below them.
    let mut significand: u64 = 0;
    let mut exponent = power;
    let mut sticky = false;
    for (position, digit) in whole.bytes().chain(fraction.bytes()).enumerate() {
        let value = u64::from(char::from(digit).to_digit(16)?);
        let in_fraction = position >= whole.len();
        if significand >> 60 == 0 {
            significand = significand << 4 | value;
            exponent -= 4 * i64::from(in_fraction);
        } else {
            sticky |= value != 0;
            exponent += 4 * i64::from(!in_fraction);
        }
    }
    if significand == 0 || power < -1023 {
        return Some(0.0);
    }
    Some(compose(significand, sticky, exponent))
}

/// `significand * 2^exponent`, plus a little more when `sticky` says digits were cut off,
/// rounded to the nearest double, ties to even, through the subnormal range and into infinity.
fn compose(significand: u64, sticky: bool, exponent: i64) -> f64 {
    let leading = significand.leading_zeros();
    let significand = significand << leading;
    // The power of two of the leading bit.
    let top = exponent + 63 - i64::from(leading);
    if top > 1023 {
        return f64::INFINITY;
    }
    // A subnormal result keeps fewer than the 53 bits of a normal one.
    let kept = 53 - (-1022 - top).max(0);
    if kept < 0 {
        return 0.0;
    }
    let dropped = 64 - kept as u32;
    let (mut rounded, rest) = match dropped {
        64 => (0, significand),
        _ => (significand >> dropped, significand << (64 - dropped)),
    };
    const HALF: u64 = 1 << 63;
    if rest > HALF || (rest == HALF && (sticky || rounded & 1 == 1)) {
        rounded += 1;
    }
    // `rounded` has at most 54 bits, and the scaled result is a double, so every product below
    // is exact unless it overflows to infinity.
    let mut value = rounded as f64;
    let mut scale = top - kept + 1;
    let power_of_two = |power: i64| f64::from_bits(((power + 1023) as u64) << 52);
    while scale < -1000 {
        value *= power_of_two(-1000);
        scale += 1000;
    }
    value * power_of_two(scale)
}

/// Formats a double as R's `as.character` does: fifteen significant digits without trailing
/// zeros, in fixed notation unless scientific notation (`1e+05`) is shorter.
fn r_double(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_string();
    }
    if value.is_infinite() {
        return if value > 0.0 { "Inf" } else { "-Inf" }.to_string();
    }
    if value == 0.0 {
        return "0".to_string();
    }
    let rounded = format!("{:.14e}", value.abs());
    let Some((mantissa, exponent)) = rounded.split_once('e') else {
        return rounded;
    };
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let digits: String = mantissa
        .chars()
        .filter(char::is_ascii_digit)
        .collect::<String>()
        .trim_end_matches('0')
        .to_string();
    let sign = if value < 0.0 { "-" } else { "" };
    let significant = digits.len() as i32;
    let fixed = if exponent < 0 {
        format!("0.{}{digits}", "0".repeat((-exponent - 1) as usize))
    } else if significant <= exponent + 1 {
        format!(
            "{digits}{}",
            "0".repeat((exponent + 1 - significant) as usize)
        )
    } else {
        let (whole, fraction) = digits.split_at((exponent + 1) as usize);
        format!("{whole}.{fraction}")
    };
    let (lead, rest) = digits.split_at(1);
    let point = if rest.is_empty() { "" } else { "." };
    let exponent_sign = if exponent < 0 { "-" } else { "+" };
    let scientific = format!("{lead}{point}{rest}e{exponent_sign}{:02}", exponent.abs());
    match scientific.len() < fixed.len() {
        true => format!("{sign}{scientific}"),
        false => format!("{sign}{fixed}"),
    }
}

/// The type of a column after `:=` writes a value of type `kind` into it. A value written into an
/// existing column takes that column's type, as data.table coerces it, unless the value replaces
/// the whole column (no `i`, no `by`, one value per row), which replaces its type as well.
fn assigned_type(
    existing: Option<ColumnType>,
    kind: ColumnType,
    replaces: bool,
) -> Result<ColumnType> {
    match existing {
        None => Ok(kind),
        Some(_) if replaces => Ok(kind),
        Some(ColumnType::Factor) => match kind {
            ColumnType::Character | ColumnType::Factor => Ok(ColumnType::Factor),
            other => Err(Error::Query(format!(
                "writing {other} values into a factor column is not supported"
            ))),
        },
        Some(existing) => Ok(existing),
    }
}

/// A string or factor column as a factor whose levels are `levels` followed by the labels they
/// lack, in order of first appearance.
///
/// The column's distinct labels are matched against `levels` as a whole, so the rows are only
/// read to find which of the missing labels comes first.
fn relevel(column: Column, levels: &Arc<Levels>) -> Result<Column> {
    let values = match factor::is_factor(column.dtype()) {
        true => column,
        false => factor::from_strings(column.as_materialized_series())?.into_column(),
    };
    let Some(own) = factor::levels(values.dtype()) else {
        unreachable!("the values are a factor");
    };
    const ABSENT: u32 = u32::MAX;
    let translation = own.translation(levels, ABSENT);
    let mut added: Vec<String> = Vec::new();
    if translation.contains(&ABSENT) {
        let mut seen = MutableBitmap::from_len_zeroed(own.len());
        let codes = values
            .as_materialized_series()
            .to_physical_repr()
            .cast(&DataType::UInt32)?;
        for code in codes.u32()?.iter().flatten() {
            if translation.get(code as usize) == Some(&ABSENT) && !seen.get(code as usize) {
                seen.set(code as usize, true);
                added.extend(own.get(code));
            }
        }
    }
    let levels = match added.is_empty() {
        true => levels.clone(),
        false => {
            let labels = levels.to_strings();
            Arc::new(Levels::from_labels(
                labels.iter().chain(&added).map(String::as_str),
            ))
        }
    };
    Ok(factor::recode(&values, &levels)?.into_column())
}

/// Whether an expression computes each row from that row alone, so that evaluating it over the
/// whole frame and keeping the selected rows gives the same values as evaluating it on them.
fn row_wise(expr: &Expr) -> bool {
    match expr {
        Expr::Aggregate { .. }
        | Expr::Count
        | Expr::Head(..)
        | Expr::Correlation(..)
        | Expr::Rank { .. }
        | Expr::Window(..)
        | Expr::Values(_) => false,
        Expr::Column(_)
        | Expr::Integer(_)
        | Expr::Double(_)
        | Expr::Logical(_)
        | Expr::Character(_)
        | Expr::Date(_)
        | Expr::Datetime { .. }
        | Expr::Na(_) => true,
        Expr::Call(function, args) => match (function, args.as_slice()) {
            (Function::IsIn, [x, values]) => row_wise(x) && is_constant(values),
            (function, _) if function.reads_order() => false,
            _ => args.iter().all(row_wise),
        },
        Expr::Unary(_, arg) => row_wise(arg),
        Expr::Binary(_, left, right) => row_wise(left) && row_wise(right),
        Expr::IfElse(test, yes, no) => row_wise(test) && row_wise(yes) && row_wise(no),
    }
}

/// The assigned columns of a filtered update that must be computed on the selected rows alone,
/// in the order of `targets`.
fn assign_filtered(
    frame: &DataFrame,
    lower: &Lowering,
    filter: PolarsExpr,
    groups: &[PolarsExpr],
    targets: &[Target],
) -> Result<DataFrame> {
    const ROW: &str = "\u{1}row";
    // Marks the rows the filter selected, so that an `NA` computed for one of them still replaces
    // the old value, while unselected rows keep theirs.
    const ROW_MATCHED: &str = "\u{1}matched";
    let mut values = vec![col(ROW), lit(true).alias(ROW_MATCHED)];
    for target in targets {
        let mut value = lower.expr(target.expr)?;
        if !groups.is_empty() {
            value = value.over(groups)?;
        }
        values.push(target.store(value).alias(target.name.clone()));
    }
    let selected = frame
        .clone()
        .lazy()
        .with_row_index(ROW, None)
        .filter(filter)
        .select(values);
    let mut keep = Vec::with_capacity(targets.len());
    for target in targets {
        let name = &target.name;
        let value = if lower.schema.column(name).is_some() {
            let computed = col(format!("{name}{CLASH_SUFFIX}"));
            when(col(ROW_MATCHED).is_not_null())
                .then(computed)
                .otherwise(target.store(col(name.clone())))
        } else {
            col(name.clone())
        };
        keep.push(value.alias(name.clone()));
    }
    Ok(frame
        .clone()
        .lazy()
        .with_row_index(ROW, None)
        .join_builder()
        .with(selected)
        .left_on([col(ROW)])
        .right_on([col(ROW)])
        .how(JoinType::Left)
        .maintain_order(MaintainOrderJoin::Left)
        .suffix(CLASH_SUFFIX)
        .finish()
        .select(keep)
        .collect()?)
}

/// The null count of each input column, read once per query from the chunks' metadata. A column
/// without nulls lets an aggregate skip the guard that makes `NA` propagate.
#[derive(Default)]
struct NullCounts(Vec<(PlSmallStr, usize)>);

impl NullCounts {
    fn of(frame: &DataFrame) -> NullCounts {
        NullCounts(
            frame
                .columns()
                .iter()
                .map(|column| (column.name().clone(), column.null_count()))
                .collect(),
        )
    }

    /// Whether `expr` may produce a null. Unknown columns, such as a join's output, may.
    fn may_be_null(&self, expr: &Expr) -> bool {
        match expr {
            Expr::Column(name) => self
                .0
                .iter()
                .find(|(column, _)| column == name)
                .is_none_or(|(_, count)| *count > 0),
            Expr::Na(_) => true,
            Expr::Integer(_)
            | Expr::Double(_)
            | Expr::Logical(_)
            | Expr::Character(_)
            | Expr::Date(_)
            | Expr::Datetime { .. }
            | Expr::Count
            | Expr::Call(Function::IsIn | Function::RowIndex(_), _)
            | Expr::Rank { .. } => false,
            Expr::Values(values) => values.0.null_count() > 0,
            Expr::Unary(UnaryOp::IsNa, _) => false,
            Expr::Unary(_, arg) | Expr::Head(arg, _) => self.may_be_null(arg),
            // Integer arithmetic overflows to NA, so it may always produce one.
            Expr::Binary(..)
            | Expr::Call(..)
            | Expr::Aggregate { .. }
            | Expr::Correlation(..)
            | Expr::IfElse(..)
            | Expr::Window(..) => true,
        }
    }
}

pub(crate) struct Typer<'a> {
    pub(crate) schema: &'a Schema,
}

impl Typer<'_> {
    /// The R type of an expression's elements, checking every column reference.
    pub(crate) fn expr(&self, expr: &Expr) -> Result<ColumnType> {
        Ok(match expr {
            Expr::Column(name) => self
                .schema
                .column(name)
                .ok_or_else(|| Error::NoColumn(name.to_string()))?,
            Expr::Integer(_) | Expr::Count => ColumnType::Integer,
            Expr::Double(_) => ColumnType::Double,
            Expr::Logical(_) => ColumnType::Logical,
            Expr::Character(_) => ColumnType::Character,
            Expr::Date(_) => ColumnType::Date,
            Expr::Datetime { .. } => ColumnType::Datetime,
            Expr::Values(values) => ColumnType::of(values.0.dtype()).ok_or_else(|| {
                Error::Query(format!("a vector of {} is not a column", values.0.dtype()))
            })?,
            Expr::Call(function, args) => self.call(function, args)?,
            Expr::Na(kind) => *kind,
            Expr::Unary(UnaryOp::Not, arg) => {
                expect_truthy(self.expr(arg)?, "`!`")?;
                ColumnType::Logical
            }
            Expr::Unary(UnaryOp::IsNa, arg) => {
                self.expr(arg)?;
                ColumnType::Logical
            }
            Expr::Unary(UnaryOp::Negate, arg) => arithmetic(self.expr(arg)?, ColumnType::Integer)?,
            Expr::Binary(op, left, right) => {
                let (left, right) = (self.expr(left)?, self.expr(right)?);
                let arithmetic = |left, right| match op {
                    BinaryOp::Add | BinaryOp::Subtract => date_arithmetic(*op, left, right),
                    _ => arithmetic(left, right),
                };
                match op {
                    BinaryOp::Add
                    | BinaryOp::Subtract
                    | BinaryOp::Multiply
                    | BinaryOp::IntegerDivide
                    | BinaryOp::Modulo => arithmetic(left, right)?,
                    BinaryOp::Divide | BinaryOp::Power => {
                        arithmetic(left, right)?;
                        ColumnType::Double
                    }
                    BinaryOp::Equal
                    | BinaryOp::NotEqual
                    | BinaryOp::Less
                    | BinaryOp::LessEqual
                    | BinaryOp::Greater
                    | BinaryOp::GreaterEqual => {
                        comparison(left, right)?;
                        ColumnType::Logical
                    }
                    BinaryOp::And | BinaryOp::Or => {
                        expect_truthy(left, "`&` and `|`")?;
                        expect_truthy(right, "`&` and `|`")?;
                        ColumnType::Logical
                    }
                }
            }
            Expr::Aggregate { function, arg, .. } => {
                let kind = self.expr(arg)?;
                match function {
                    Aggregate::Sum => arithmetic(kind, ColumnType::Integer)?,
                    Aggregate::Mean | Aggregate::Median | Aggregate::Sd | Aggregate::Var => {
                        arithmetic(kind, ColumnType::Integer)?;
                        ColumnType::Double
                    }
                    // R's `min` and `max` of logicals are integers.
                    Aggregate::Min | Aggregate::Max if kind == ColumnType::Logical => {
                        ColumnType::Integer
                    }
                    Aggregate::Min | Aggregate::Max | Aggregate::First | Aggregate::Last => kind,
                    Aggregate::Length | Aggregate::Count | Aggregate::NUnique => {
                        ColumnType::Integer
                    }
                }
            }
            Expr::Head(arg, _) => self.expr(arg)?,
            Expr::Correlation(left, right) => {
                arithmetic(self.expr(left)?, self.expr(right)?)?;
                ColumnType::Double
            }
            Expr::IfElse(test, yes, no) => {
                expect_logical(self.expr(test)?, "an `ifelse` test")?;
                if_else_type(yes, self.expr(yes)?, no, self.expr(no)?)
            }
            Expr::Rank { arg, .. } => {
                self.expr(arg)?;
                ColumnType::Integer
            }
            Expr::Window(arg, keys) => {
                for key in keys {
                    self.expr(&Expr::Column(key.clone()))?;
                }
                self.expr(arg)?
            }
        })
    }

    fn call(&self, function: &Function, args: &[Expr]) -> Result<ColumnType> {
        let kinds = args
            .iter()
            .map(|arg| self.expr(arg))
            .collect::<Result<Vec<_>>>()?;
        let name = function.name();
        let text = |kind: ColumnType| match kind {
            ColumnType::Character | ColumnType::Factor => Ok(()),
            other => Err(Error::Query(format!("`{name}` needs text, not {other}"))),
        };
        let temporal = |kind: ColumnType| match is_temporal(kind) {
            true => Ok(()),
            false => Err(Error::Query(format!(
                "`{name}` needs a Date or POSIXct, not {kind}"
            ))),
        };
        Ok(match (function, kinds.as_slice()) {
            (Function::IsIn, [x, values]) => {
                comparison(*x, *values)?;
                ColumnType::Logical
            }
            (
                Function::Contains { .. } | Function::StartsWith | Function::EndsWith,
                [x, pattern],
            ) => {
                text(*x)?;
                text(*pattern)?;
                checked_pattern(function, args)?;
                ColumnType::Logical
            }
            (Function::Replace { .. }, [x, pattern, replacement]) => {
                text(*x)?;
                text(*pattern)?;
                text(*replacement)?;
                checked_pattern(function, args)?;
                ColumnType::Character
            }
            (Function::Slice { .. } | Function::Uppercase | Function::Lowercase, [x]) => {
                text(*x)?;
                ColumnType::Character
            }
            (Function::ConcatStr { .. }, [_, ..]) => ColumnType::Character,
            (Function::Year | Function::Month | Function::Day, [x]) => {
                temporal(*x)?;
                ColumnType::Integer
            }
            (Function::OffsetBy { by }, [x]) => {
                temporal(*x)?;
                let duration = Duration::try_parse(by).map_err(|_| {
                    Error::Query(format!(
                        "`{name}` takes a duration such as \"1mo\" or \"-2d\", not \"{by}\""
                    ))
                })?;
                if *x == ColumnType::Date && duration.nanoseconds() != 0 {
                    return Err(Error::Query(format!(
                        "`{name}` moves a Date by whole days, weeks, months or years, not \"{by}\""
                    )));
                }
                *x
            }
            (Function::Format { .. }, [x]) => {
                temporal(*x)?;
                ColumnType::Character
            }
            (Function::ToDate { .. }, [x]) => {
                text(*x)?;
                ColumnType::Date
            }
            (Function::FillNull, [_, _]) | (Function::Coalesce, [_, ..]) => {
                coalesced_type(name, args, &kinds)?
            }
            (Function::Cast(target), [x]) => {
                if !castable(*x, *target) {
                    return Err(Error::Query(format!(
                        "`cast` cannot convert {x} to {target}"
                    )));
                }
                *target
            }
            (Function::Shift(_), [x]) => *x,
            (Function::CumSum, [x]) => match x {
                ColumnType::Logical | ColumnType::Integer => ColumnType::Integer,
                ColumnType::Double => ColumnType::Double,
                other => {
                    return Err(Error::Query(format!("`{name}` needs numbers, not {other}")));
                }
            },
            (Function::RowIndex(_), []) => ColumnType::Integer,
            (function, _) => {
                return Err(Error::Query(format!(
                    "`{}` takes {}, not {}",
                    function.name(),
                    function.arity(),
                    args.len()
                )));
            }
        })
    }
}

impl Function {
    /// The name of the function in the `Expr` API, without the `Expr.` prefix.
    pub fn name(&self) -> &'static str {
        match self {
            Function::IsIn => "is_in",
            Function::Contains { .. } => "str_contains",
            Function::StartsWith => "str_starts_with",
            Function::EndsWith => "str_ends_with",
            Function::Replace { all: false, .. } => "str_replace",
            Function::Replace { all: true, .. } => "str_replace_all",
            Function::Slice { .. } => "str_slice",
            Function::Uppercase => "str_to_uppercase",
            Function::Lowercase => "str_to_lowercase",
            Function::ConcatStr { .. } => "concat_str",
            Function::Year => "dt_year",
            Function::Month => "dt_month",
            Function::Day => "dt_day",
            Function::OffsetBy { .. } => "dt_offset_by",
            Function::Format { .. } => "dt_to_string",
            Function::ToDate { .. } => "str_to_date",
            Function::FillNull => "fill_null",
            Function::Coalesce => "coalesce",
            Function::Cast(_) => "cast",
            Function::Shift(_) => "shift",
            Function::CumSum => "cum_sum",
            Function::RowIndex(_) => "row_index",
        }
    }

    /// Whether the function is written on its own, as `coalesce(a, b)`, rather than as a method
    /// of its first argument.
    pub fn is_free(&self) -> bool {
        matches!(
            self,
            Function::ConcatStr { .. } | Function::Coalesce | Function::RowIndex(_)
        )
    }

    /// Whether the function reads the rows in order rather than one row at a time.
    pub fn reads_order(&self) -> bool {
        matches!(
            self,
            Function::Shift(_) | Function::CumSum | Function::RowIndex(_)
        )
    }

    fn arity(&self) -> &'static str {
        match self {
            Function::RowIndex(_) => "no arguments",
            Function::Slice { .. }
            | Function::Uppercase
            | Function::Lowercase
            | Function::Year
            | Function::Month
            | Function::Day
            | Function::OffsetBy { .. }
            | Function::Format { .. }
            | Function::ToDate { .. }
            | Function::Cast(_)
            | Function::Shift(_)
            | Function::CumSum => "1 argument",
            Function::IsIn
            | Function::Contains { .. }
            | Function::StartsWith
            | Function::EndsWith
            | Function::FillNull => "2 arguments",
            Function::Replace { .. } => "3 arguments",
            Function::ConcatStr { .. } | Function::Coalesce => "at least 1 argument",
        }
    }
}

/// The type of `coalesce` and `fill_null`: the common type of the arguments, leaving out a bare
/// `NA`, which only ever yields to the next argument. A date or date-time fills only from its own
/// type, because the common type of a date and a number is text, which nobody filling gaps wants.
fn coalesced_type(name: &str, args: &[Expr], kinds: &[ColumnType]) -> Result<ColumnType> {
    let given: Vec<ColumnType> = args
        .iter()
        .zip(kinds)
        .filter(|(arg, _)| !matches!(arg, Expr::Na(_)))
        .map(|(_, kind)| *kind)
        .collect();
    if let Some(temporal) = given.iter().find(|kind| is_temporal(**kind))
        && let Some(other) = given.iter().find(|kind| *kind != temporal)
    {
        return Err(Error::Query(format!(
            "`{name}` fills {temporal} values only from values of the same type, not from {other}"
        )));
    }
    Ok(given
        .into_iter()
        .reduce(supertype)
        .or_else(|| kinds.iter().copied().reduce(supertype))
        .unwrap_or(ColumnType::Logical))
}

/// A regular expression written as a literal, checked before the plan runs, so its mistake is
/// reported in R's terms rather than as a failed query.
fn checked_pattern(function: &Function, args: &[Expr]) -> Result<()> {
    let literal = match function {
        Function::Contains { literal } | Function::Replace { literal, .. } => *literal,
        _ => true,
    };
    match (literal, args.get(1)) {
        (false, Some(Expr::Character(pattern))) => {
            regex::Regex::new(pattern).map(|_| ()).map_err(|failure| {
                let reason = match failure {
                    regex::Error::Syntax(message) => message
                        .lines()
                        .rev()
                        .find_map(|line| line.strip_prefix("error: "))
                        .unwrap_or("it does not parse")
                        .to_owned(),
                    other => other.to_string(),
                };
                Error::Query(format!(
                    "`{}` cannot read the regular expression \"{pattern}\": {reason}",
                    function.name()
                ))
            })
        }
        _ => Ok(()),
    }
}

/// Whether `cast` converts a `from` value to `to`. R's `as.logical` of a date and `as.Date` of a
/// logical are errors, and a date-time is no target.
fn castable(from: ColumnType, to: ColumnType) -> bool {
    from == to
        || !matches!(
            (from, to),
            (ColumnType::Logical, ColumnType::Date)
                | (ColumnType::Date | ColumnType::Datetime, ColumnType::Logical)
                | (_, ColumnType::Datetime)
        )
}

/// A `from` value converted to `to` as R's `as.*` converts it: a logical as text is `"TRUE"`, a
/// double as text has fifteen significant digits, text that does not parse is `NA`, a number as a
/// logical is `TRUE` unless it is zero, and a number of days is floored to a date.
fn r_cast(value: PolarsExpr, from: ColumnType, to: ColumnType) -> Result<PolarsExpr> {
    let null = |kind: ColumnType| lit(NULL).cast(dtype(kind));
    Ok(match (from, to) {
        _ if from == to => value,
        (ColumnType::Factor, ColumnType::Integer) => factor::codes_expr(value),
        (ColumnType::Factor, ColumnType::Double) => {
            factor::codes_expr(value).cast(DataType::Float64)
        }
        (ColumnType::Factor, to) => r_cast(factor::text_expr(value), ColumnType::Character, to)?,
        (from, ColumnType::Factor) => {
            factor::factor_expr(r_cast(value, from, ColumnType::Character)?)
        }
        (ColumnType::Logical, ColumnType::Character) => when(value.clone())
            .then(lit("TRUE"))
            .otherwise(when(value.not()).then(lit("FALSE")).otherwise(null(to))),
        (ColumnType::Double, ColumnType::Character) => value.map(
            |column| {
                let text: StringChunked = column
                    .as_materialized_series()
                    .f64()?
                    .iter()
                    .map(|value| value.map(r_double))
                    .collect();
                Ok(text.with_name(column.name().clone()).into_column())
            },
            |_, field| Ok(Field::new(field.name().clone(), DataType::String)),
        ),
        (ColumnType::Datetime, ColumnType::Character) => value.dt().to_string("%Y-%m-%d %H:%M:%S"),
        (_, ColumnType::Character) => value.cast(DataType::String),
        (ColumnType::Character, ColumnType::Logical) => {
            let spelled = |spellings: [&str; 4]| {
                value.clone().is_in(
                    lit(Series::new(PlSmallStr::EMPTY, spellings)).implode(false),
                    false,
                )
            };
            when(spelled(["TRUE", "true", "T", "True"]))
                .then(lit(true))
                .when(spelled(["FALSE", "false", "F", "False"]))
                .then(lit(false))
                .otherwise(null(to))
        }
        (ColumnType::Double, ColumnType::Logical) => when(value.clone().is_nan())
            .then(null(to))
            .otherwise(value.neq(lit(0.0))),
        (_, ColumnType::Logical) => value.neq(lit(0)),
        (ColumnType::Character, ColumnType::Double) => value.map(
            |column| {
                let numbers: Float64Chunked = column
                    .as_materialized_series()
                    .str()?
                    .iter()
                    .map(|text| text.and_then(parse_number))
                    .collect();
                Ok(numbers.with_name(column.name().clone()).into_column())
            },
            |_, field| Ok(Field::new(field.name().clone(), DataType::Float64)),
        ),
        (ColumnType::Character, ColumnType::Integer) => {
            let number = r_cast(value, ColumnType::Character, ColumnType::Double)?;
            r_cast(number, ColumnType::Double, to)?
        }
        (ColumnType::Datetime, ColumnType::Integer | ColumnType::Double) => {
            let seconds = value.cast(DataType::Int64).cast(DataType::Float64) / lit(1e6);
            r_cast(seconds, ColumnType::Double, to)?
        }
        (ColumnType::Date, ColumnType::Double) => {
            value.cast(DataType::Int32).cast(DataType::Float64)
        }
        (_, ColumnType::Integer | ColumnType::Double) => value.cast(dtype(to)),
        (ColumnType::Character, ColumnType::Date) => value.str().to_date(StrptimeOptions {
            format: Some(PlSmallStr::from_static("%Y-%m-%d")),
            strict: false,
            exact: true,
            cache: true,
        }),
        (ColumnType::Datetime, ColumnType::Date) => value.dt().date(),
        (ColumnType::Integer, ColumnType::Date) => value.cast(DataType::Date),
        (ColumnType::Double, ColumnType::Date) => {
            checked_int32(value.floor().cast(DataType::Int64)).cast(DataType::Date)
        }
        (from, to) => {
            return Err(Error::Query(format!(
                "`cast` cannot convert {from} to {to}"
            )));
        }
    })
}

/// The result type of R arithmetic: logical promotes to integer, and anything with a double is
/// double. Characters and factors are refused, as R refuses them, and so are dates, which only
/// take the `+` and `-` of [`date_arithmetic`].
fn arithmetic(left: ColumnType, right: ColumnType) -> Result<ColumnType> {
    match (left, right) {
        (ColumnType::Date, _) | (_, ColumnType::Date) => Err(Error::Query(
            "a date only takes `+` and `-` with a number of days, or `-` with another date"
                .to_string(),
        )),
        (ColumnType::Datetime, _) | (_, ColumnType::Datetime) => Err(Error::Query(
            "a date-time only takes `+` and `-` with a number of seconds, or `-` with another date-time"
                .to_string(),
        )),
        (ColumnType::Character | ColumnType::Factor, _)
        | (_, ColumnType::Character | ColumnType::Factor) => Err(Error::Query(
            "arithmetic needs numeric or logical columns".to_string(),
        )),
        (ColumnType::Double, _) | (_, ColumnType::Double) => Ok(ColumnType::Double),
        _ => Ok(ColumnType::Integer),
    }
}

/// The result type of `+` or `-`, which also take dates: a date plus or minus a number of days is
/// a date, and the difference of two dates is their distance in whole days, an integer, where R
/// would give a `difftime`. A date-time takes seconds the same way, and the difference of two
/// date-times is their distance in seconds, a double.
fn date_arithmetic(op: BinaryOp, left: ColumnType, right: ColumnType) -> Result<ColumnType> {
    let days = |kind| {
        matches!(
            kind,
            ColumnType::Logical | ColumnType::Integer | ColumnType::Double
        )
    };
    match (op, left, right) {
        (BinaryOp::Subtract, ColumnType::Date, ColumnType::Date) => Ok(ColumnType::Integer),
        (BinaryOp::Subtract, ColumnType::Datetime, ColumnType::Datetime) => Ok(ColumnType::Double),
        (_, ColumnType::Datetime, other) if days(other) => Ok(ColumnType::Datetime),
        (BinaryOp::Add, other, ColumnType::Datetime) if days(other) => Ok(ColumnType::Datetime),
        (_, ColumnType::Date, other) if days(other) => Ok(ColumnType::Date),
        (BinaryOp::Add, other, ColumnType::Date) if days(other) => Ok(ColumnType::Date),
        _ => arithmetic(left, right),
    }
}

/// The type both of two column types coerce to, in R's order logical < integer < double <
/// character. A factor joined with anything else becomes character.
/// The type of `ifelse(test, yes, no)`: the branches' common type, except that a bare `NA`
/// branch takes a date or date-time from the other branch instead of turning it into text.
fn if_else_type(yes: &Expr, yes_kind: ColumnType, no: &Expr, no_kind: ColumnType) -> ColumnType {
    match (yes, no) {
        (Expr::Na(_), _) if is_temporal(no_kind) => no_kind,
        (_, Expr::Na(_)) if is_temporal(yes_kind) => yes_kind,
        _ => supertype(yes_kind, no_kind),
    }
}

fn is_temporal(kind: ColumnType) -> bool {
    matches!(kind, ColumnType::Date | ColumnType::Datetime)
}

fn supertype(left: ColumnType, right: ColumnType) -> ColumnType {
    fn rank(kind: ColumnType) -> u8 {
        match kind {
            ColumnType::Logical => 0,
            ColumnType::Integer => 1,
            ColumnType::Double => 2,
            ColumnType::Character
            | ColumnType::Factor
            | ColumnType::Date
            | ColumnType::Datetime => 3,
        }
    }
    if left == right {
        return left;
    }
    match rank(left).max(rank(right)) {
        0 => ColumnType::Logical,
        1 => ColumnType::Integer,
        2 => ColumnType::Double,
        _ => ColumnType::Character,
    }
}

/// The operands `!`, `&` and `|` accept: logical, or numeric with zero as `FALSE`, as in R.
fn expect_truthy(kind: ColumnType, what: &str) -> Result<()> {
    match kind {
        ColumnType::Logical | ColumnType::Integer | ColumnType::Double => Ok(()),
        other => Err(Error::Query(format!(
            "{what} needs logical or numeric operands, not {other}"
        ))),
    }
}

/// The type a comparison converts both sides to. R compares a number with a string by
/// formatting the number; ry formats logicals and integers as R does, but a double's R
/// formatting (`1e+06`, fifteen significant digits) has no Polars equivalent, so that mix is
/// refused rather than compared wrongly.
pub(crate) fn comparison(left: ColumnType, right: ColumnType) -> Result<ColumnType> {
    // Without this, a date against anything else would meet at character and compare as text.
    for temporal in [ColumnType::Date, ColumnType::Datetime] {
        if (left == temporal) != (right == temporal) {
            let other = if left == temporal { right } else { left };
            return Err(Error::Query(format!(
                "a {temporal} compares only with a {temporal}, not with {}",
                other.name()
            )));
        }
    }
    let textual = |kind| matches!(kind, ColumnType::Character | ColumnType::Factor);
    if (textual(left) && right == ColumnType::Double)
        || (left == ColumnType::Double && textual(right))
    {
        return Err(Error::Query(
            "comparing a double with a string is not supported".to_string(),
        ));
    }
    Ok(match supertype(left, right) {
        ColumnType::Factor => ColumnType::Character,
        other => other,
    })
}

fn expect_logical(kind: ColumnType, what: &str) -> Result<()> {
    match kind {
        ColumnType::Logical => Ok(()),
        other => Err(Error::Query(format!("{what} must be logical, not {other}"))),
    }
}

/// `value`, computed as a `from` value, converted to a `kind` one. A factor converts through its
/// labels, because Polars cannot cast an extension column.
fn convert(value: PolarsExpr, from: ColumnType, kind: ColumnType) -> PolarsExpr {
    match (from, kind) {
        (ColumnType::Factor, ColumnType::Factor) => value,
        (ColumnType::Factor, ColumnType::Character) => factor::text_expr(value),
        (ColumnType::Factor, kind) => factor::text_expr(value).cast(dtype(kind)),
        (_, kind) => value.cast(dtype(kind)),
    }
}

fn dtype(kind: ColumnType) -> DataType {
    match kind {
        ColumnType::Logical => DataType::Boolean,
        ColumnType::Integer => DataType::Int32,
        ColumnType::Double => DataType::Float64,
        // A factor result of `ifelse` and friends is character, as `supertype` decides, so this
        // arm only casts a factor column onto itself.
        ColumnType::Character | ColumnType::Factor => DataType::String,
        ColumnType::Date => DataType::Date,
        // The time zone only changes how a date-time prints, so a computed one has none, and
        // comparisons and arithmetic read the instant.
        ColumnType::Datetime => DataType::Datetime(TimeUnit::Microseconds, None),
    }
}

struct Lowering<'a> {
    pub(crate) schema: &'a Schema,
    nulls: &'a NullCounts,
}

impl Lowering<'_> {
    fn typer(&self) -> Typer<'_> {
        Typer {
            schema: self.schema,
        }
    }

    fn expr(&self, expr: &Expr) -> Result<PolarsExpr> {
        let typer = self.typer();
        Ok(match expr {
            Expr::Column(name) => {
                typer.expr(expr)?;
                col(name.clone())
            }
            Expr::Integer(value) => lit(*value),
            Expr::Double(value) => lit(*value),
            Expr::Logical(value) => lit(*value),
            Expr::Character(value) => lit(value.clone()),
            Expr::Date(days) => lit(*days).cast(DataType::Date),
            Expr::Datetime { micros, zone } => lit(*micros).cast(DataType::Datetime(
                TimeUnit::Microseconds,
                TimeZone::opt_try_new(zone.clone())?,
            )),
            // Polars broadcasts a scalar, not a column of one value, such as a single factor.
            Expr::Values(values) if values.0.len() == 1 => lit(values.0.clone()).first(),
            Expr::Values(values) => lit(values.0.clone()),
            Expr::Call(function, args) => self.call(function, args)?,
            Expr::Na(kind) => lit(polars::prelude::Null {}).cast(dtype(*kind)),
            Expr::Count => len().cast(DataType::Int32),
            Expr::Unary(UnaryOp::Not, arg) => self.logical(arg)?.not(),
            Expr::Unary(UnaryOp::IsNa, arg) => {
                let lowered = self.expr(arg)?;
                // R's `is.na` is also true for `NaN`.
                if typer.expr(arg)? == ColumnType::Double {
                    lowered.clone().is_null().or(lowered.is_nan())
                } else {
                    lowered.is_null()
                }
            }
            Expr::Unary(UnaryOp::Negate, arg) => {
                let kind = typer.expr(expr)?;
                lit(0).cast(dtype(kind)) - self.numeric(arg, kind)?
            }
            Expr::Binary(op, left, right) => self.binary(*op, left, right, typer.expr(expr)?)?,
            Expr::Aggregate {
                function,
                arg,
                na_rm,
            } => {
                let kind = typer.expr(arg)?;
                let mut value = self.expr(arg)?;
                if kind == ColumnType::Logical
                    && matches!(function, Aggregate::Min | Aggregate::Max)
                {
                    value = value.cast(DataType::Int32);
                }
                // `na.rm = TRUE` drops `NaN` as well as `NA`. Polars' reductions skip nulls on
                // their own, but `first` and `last` do not.
                let drops_missing = *na_rm || *function == Aggregate::Count;
                if drops_missing && kind == ColumnType::Double && *function != Aggregate::Length {
                    value = value.clone().filter(value.is_not_nan());
                } else if *na_rm && matches!(function, Aggregate::First | Aggregate::Last) {
                    value = value.drop_nulls();
                }
                let aggregated = match function {
                    // R's integer sum is exact: an integer when it fits and a double when it does
                    // not. It is summed in 64 bits here and narrowed once the result is known
                    // (see `narrow_sums`).
                    Aggregate::Sum if kind != ColumnType::Double => {
                        value.cast(DataType::Int64).sum()
                    }
                    // data.table's grouped sum of doubles adds each group's values in row order,
                    // and a cumulative sum is the Polars reduction that keeps that order, where
                    // `sum` adds pairwise and rounds differently.
                    Aggregate::Sum => value.cum_sum(false).last().fill_null(lit(0.0)),
                    // With `na.rm = TRUE` a group with no values left has the mean `0 / 0`, which
                    // is `NaN` in R, where Polars gives null.
                    Aggregate::Mean if *na_rm => {
                        let value = value.cast(DataType::Float64);
                        value.clone().sum() / value.count().cast(DataType::Float64)
                    }
                    Aggregate::Mean => {
                        let value = value.cast(DataType::Float64);
                        value.clone().cum_sum(false).last() / value.len().cast(DataType::Float64)
                    }
                    // R's `min` and `max` are `NaN` when an input is, where Polars skips it.
                    Aggregate::Min if kind == ColumnType::Double => value.nan_min(),
                    Aggregate::Max if kind == ColumnType::Double => value.nan_max(),
                    Aggregate::Min => value.min(),
                    Aggregate::Max => value.max(),
                    Aggregate::First => value.first(),
                    Aggregate::Last => value.last(),
                    Aggregate::Median => value.cast(DataType::Float64).median(),
                    Aggregate::Sd => value.cast(DataType::Float64).std(1),
                    Aggregate::Var => value.cast(DataType::Float64).var(1),
                    // The length of the argument, not of the group: a grouping column bound to
                    // its group's value has length one.
                    Aggregate::Length => value.len().cast(DataType::Int32),
                    // With `na_rm` set, a double's `NaN`s are already dropped, as `is.na` counts
                    // them missing.
                    Aggregate::Count => value.count().cast(DataType::Int32),
                    // Polars cannot hash a factor's extension column, so it counts the labels.
                    Aggregate::NUnique if kind == ColumnType::Factor => {
                        factor::text_expr(value).n_unique().cast(DataType::Int32)
                    }
                    Aggregate::NUnique => value.n_unique().cast(DataType::Int32),
                };
                let propagates = !na_rm
                    && !matches!(
                        function,
                        Aggregate::First
                            | Aggregate::Last
                            | Aggregate::Length
                            | Aggregate::Count
                            | Aggregate::NUnique
                    );
                if propagates && self.nulls.may_be_null(arg) {
                    when(self.expr(arg)?.null_count().gt(lit(0)))
                        .then(lit(polars::prelude::Null {}).cast(dtype(typer.expr(expr)?)))
                        .otherwise(aggregated)
                } else {
                    aggregated
                }
            }
            Expr::Head(arg, count) => self.expr(arg)?.head(Some(*count)),
            Expr::Correlation(left, right) => {
                // R's `cor` is `NA` where a standard deviation is zero or an input is `NaN`, where
                // Polars computes `NaN`.
                let (l, r) = (
                    self.numeric(left, ColumnType::Double)?,
                    self.numeric(right, ColumnType::Double)?,
                );
                let correlation = pearson_corr(l.clone(), r.clone());
                let mut undefined = correlation.clone().is_nan();
                // Polars skips `NA` pairs, where R's `cor` is `NA` as soon as one input is.
                if self.nulls.may_be_null(left) || self.nulls.may_be_null(right) {
                    undefined = undefined.or((l.null_count() + r.null_count()).gt(lit(0)));
                }
                when(undefined)
                    .then(lit(NULL).cast(DataType::Float64))
                    .otherwise(correlation)
            }
            Expr::IfElse(test, yes, no) => {
                let kind = typer.expr(expr)?;
                // Two factor branches stay factors; Polars refuses them if their levels differ,
                // as `fifelse` does.
                let branch = |value: PolarsExpr, from: ColumnType| match kind {
                    ColumnType::Factor => value,
                    kind => convert(value, from, kind),
                };
                let lowered = |branch_expr: &Expr| -> Result<PolarsExpr> {
                    Ok(match branch_expr {
                        Expr::Na(_) if is_temporal(kind) => lit(NULL).cast(dtype(kind)),
                        _ => branch(self.expr(branch_expr)?, typer.expr(branch_expr)?),
                    })
                };
                let (yes, no) = (lowered(yes)?, lowered(no)?);
                let test = self.expr(test)?;
                // An `NA` test gives `NA`, where Polars would take the `no` branch.
                when(test.clone().is_null())
                    .then(branch(lit(NULL), ColumnType::Logical))
                    .when(test)
                    .then(yes)
                    .otherwise(no)
            }
            // The row numbers sorted by the values, stably, list the rows in rank order, and
            // sorting those positions back gives each row its rank. The second sort has no ties.
            Expr::Rank { arg, descending } => {
                let value = self.expr(arg)?;
                // `is_null` is never null, so its running count is the row number.
                let rows = value.clone().is_null().cum_count(false);
                let options = SortMultipleOptions::default()
                    .with_order_descending(*descending)
                    .with_nulls_last(true)
                    .with_maintain_order(true);
                (rows.sort_by([value], options).arg_sort(false, false) + lit(1))
                    .cast(DataType::Int32)
            }
            Expr::Window(arg, keys) => {
                let keys: Vec<PolarsExpr> = keys.iter().map(|key| col(key.clone())).collect();
                self.expr(arg)?.over(keys)?
            }
        })
    }

    fn call(&self, function: &Function, args: &[Expr]) -> Result<PolarsExpr> {
        let typer = self.typer();
        let kind = typer.call(function, args)?;
        let text = |expr: &Expr| -> Result<PolarsExpr> {
            r_cast(self.expr(expr)?, typer.expr(expr)?, ColumnType::Character)
        };
        Ok(match (function, args) {
            (Function::IsIn, [x, values]) => {
                let target = comparison(typer.expr(x)?, typer.expr(values)?)?;
                self.compared(x, target)?
                    .is_in(self.compared(values, target)?.implode(false), true)
            }
            (Function::Contains { literal: true }, [x, pattern]) => {
                text(x)?.str().contains_literal(text(pattern)?)
            }
            (Function::Contains { literal: false }, [x, pattern]) => {
                text(x)?.str().contains(text(pattern)?, true)
            }
            (Function::StartsWith, [x, prefix]) => text(x)?.str().starts_with(text(prefix)?),
            (Function::EndsWith, [x, suffix]) => text(x)?.str().ends_with(text(suffix)?),
            (Function::Replace { all, literal }, [x, pattern, replacement]) => {
                let (pattern, replacement) = (text(pattern)?, text(replacement)?);
                match all {
                    true => text(x)?.str().replace_all(pattern, replacement, *literal),
                    false => text(x)?.str().replace(pattern, replacement, *literal),
                }
            }
            (Function::Slice { start, length }, [x]) => {
                // R counts characters from 1, and `substr` reads a start of 0 as 1.
                let offset = match *start {
                    start if start > 0 => start - 1,
                    0 => 0,
                    start => start,
                };
                let length = match length {
                    Some(length) => lit(*length),
                    None => lit(NULL).cast(DataType::UInt64),
                };
                text(x)?.str().slice(lit(offset), length)
            }
            (Function::Uppercase, [x]) => text(x)?.str().to_uppercase(),
            (Function::Lowercase, [x]) => text(x)?.str().to_lowercase(),
            (Function::ConcatStr { separator }, args) => {
                let parts = args.iter().map(text).collect::<Result<Vec<_>>>()?;
                concat_str(parts, separator, false)
            }
            (Function::Year, [x]) => self.expr(x)?.dt().year().cast(DataType::Int32),
            (Function::Month, [x]) => self.expr(x)?.dt().month().cast(DataType::Int32),
            (Function::Day, [x]) => self.expr(x)?.dt().day().cast(DataType::Int32),
            (Function::OffsetBy { by }, [x]) => self.expr(x)?.dt().offset_by(lit(by.clone())),
            (Function::Format { format }, [x]) => self.expr(x)?.dt().to_string(format),
            (Function::ToDate { format }, [x]) => text(x)?.str().to_date(StrptimeOptions {
                format: Some(format.clone()),
                strict: false,
                exact: true,
                cache: true,
            }),
            (Function::FillNull | Function::Coalesce, args) => {
                // Polars cannot coalesce extension columns, so factors fill by their labels.
                let target = match kind {
                    ColumnType::Factor => ColumnType::Character,
                    kind => kind,
                };
                let mut values = Vec::with_capacity(args.len());
                for arg in args {
                    if !matches!(arg, Expr::Na(_)) {
                        values.push(r_cast(self.expr(arg)?, typer.expr(arg)?, target)?);
                    }
                }
                let filled = match values.len() {
                    0 => lit(NULL).cast(dtype(target)),
                    1 => values.remove(0),
                    _ => coalesce(&values),
                };
                match kind {
                    ColumnType::Factor if values.len() > 1 => factor::factor_expr(filled),
                    _ => filled,
                }
            }
            (Function::Cast(target), [x]) => r_cast(self.expr(x)?, typer.expr(x)?, *target)?,
            (Function::Shift(rows), [x]) => self.expr(x)?.shift(lit(*rows)),
            (Function::CumSum, [x]) if kind == ColumnType::Integer => {
                // As in R's integer `cumsum`, every row from the first overflow on is `NA`.
                let sum = self.expr(x)?.cast(DataType::Int64).cum_sum(false);
                let limit = i64::from(i32::MAX);
                let overflowed = sum
                    .clone()
                    .gt(lit(limit))
                    .or(sum.clone().lt(lit(-limit)))
                    .cast(DataType::UInt8)
                    .fill_null(lit(0u8))
                    .cum_max(false);
                when(overflowed.eq(lit(0u8)))
                    .then(sum.cast(DataType::Int32))
                    .otherwise(lit(NULL).cast(DataType::Int32))
            }
            (Function::CumSum, [x]) => self.expr(x)?.cum_sum(false),
            (Function::RowIndex(offset), []) => checked_int32(
                int_range(lit(0i64), len().cast(DataType::Int64), 1, DataType::Int64)
                    + lit(*offset),
            ),
            (function, _) => {
                return Err(Error::Query(format!(
                    "`{}` cannot give {kind}",
                    function.name()
                )));
            }
        })
    }

    fn numeric(&self, expr: &Expr, kind: ColumnType) -> Result<PolarsExpr> {
        Ok(self.expr(expr)?.cast(dtype(kind)))
    }

    /// An operand of `!`, `&` or `|` as a logical: a number is `TRUE` unless it is zero, and
    /// `NaN` is `NA`, as R converts it.
    fn logical(&self, expr: &Expr) -> Result<PolarsExpr> {
        let value = self.expr(expr)?;
        Ok(match self.typer().expr(expr)? {
            ColumnType::Logical => value,
            ColumnType::Double => when(value.clone().is_nan())
                .then(lit(NULL).cast(DataType::Boolean))
                .otherwise(value.neq(lit(0.0))),
            _ => value.neq(lit(0)),
        })
    }

    /// An operand of a comparison converted to `kind`, formatting a logical as `"TRUE"` or
    /// `"FALSE"` when it meets a string, as R's `as.character` does.
    fn compared(&self, expr: &Expr, kind: ColumnType) -> Result<PolarsExpr> {
        let value = self.expr(expr)?;
        Ok(match (self.typer().expr(expr)?, kind) {
            (ColumnType::Logical, ColumnType::Character) => {
                when(value.clone()).then(lit("TRUE")).otherwise(
                    when(value.not())
                        .then(lit("FALSE"))
                        .otherwise(lit(NULL).cast(DataType::String)),
                )
            }
            (ColumnType::Factor, kind) => convert(value, ColumnType::Factor, kind),
            // Two date-times compare as instants, whatever time zones they print in.
            (_, ColumnType::Datetime) => value.cast(DataType::Int64),
            _ => value.cast(dtype(kind)),
        })
    }

    fn binary(
        &self,
        op: BinaryOp,
        left: &Expr,
        right: &Expr,
        kind: ColumnType,
    ) -> Result<PolarsExpr> {
        let typer = self.typer();
        let (left_kind, right_kind) = (typer.expr(left)?, typer.expr(right)?);
        Ok(match op {
            BinaryOp::Add | BinaryOp::Subtract if kind == ColumnType::Datetime => {
                // A number of seconds becomes a duration in whole microseconds, and Polars adds
                // it to the instant, keeping the date-time's time zone.
                let seconds = |expr: &Expr| -> Result<PolarsExpr> {
                    Ok((self.numeric(expr, ColumnType::Double)? * lit(1e6))
                        .round(0, RoundMode::HalfToEven)
                        .cast(DataType::Int64)
                        .cast(DataType::Duration(TimeUnit::Microseconds)))
                };
                match (left_kind, op) {
                    (ColumnType::Datetime, BinaryOp::Add) => self.expr(left)? + seconds(right)?,
                    (ColumnType::Datetime, _) => self.expr(left)? - seconds(right)?,
                    _ => self.expr(right)? + seconds(left)?,
                }
            }
            BinaryOp::Subtract if left_kind == ColumnType::Datetime => {
                let micros = |expr: &Expr| -> Result<PolarsExpr> {
                    Ok(self.expr(expr)?.cast(DataType::Int64))
                };
                (micros(left)? - micros(right)?).cast(DataType::Float64) / lit(1e6)
            }
            BinaryOp::Add | BinaryOp::Subtract if kind == ColumnType::Date => {
                // Days are whole in a Polars date, so a fractional number of days is floored, as
                // R's `format` of a fractional date shows the day it falls in.
                let days = |expr: &Expr, kind: ColumnType| -> Result<PolarsExpr> {
                    let value = self.expr(expr)?;
                    Ok(match kind {
                        ColumnType::Double => value.floor().cast(DataType::Int64),
                        _ => value.cast(DataType::Int32).cast(DataType::Int64),
                    })
                };
                let (l, r) = (days(left, left_kind)?, days(right, right_kind)?);
                let sum = if op == BinaryOp::Add { l + r } else { l - r };
                checked_int32(sum).cast(DataType::Date)
            }
            BinaryOp::Add | BinaryOp::Subtract | BinaryOp::Multiply
                if kind == ColumnType::Integer =>
            {
                // R's integer arithmetic gives `NA` on overflow where Polars would wrap, so it is
                // computed in 64 bits and checked.
                let (l, r) = (
                    self.numeric(left, ColumnType::Integer)?
                        .cast(DataType::Int64),
                    self.numeric(right, ColumnType::Integer)?
                        .cast(DataType::Int64),
                );
                checked_int32(match op {
                    BinaryOp::Add => l + r,
                    BinaryOp::Subtract => l - r,
                    _ => l * r,
                })
            }
            BinaryOp::Add => self.numeric(left, kind)? + self.numeric(right, kind)?,
            BinaryOp::Subtract => self.numeric(left, kind)? - self.numeric(right, kind)?,
            BinaryOp::Multiply => self.numeric(left, kind)? * self.numeric(right, kind)?,
            BinaryOp::Divide => {
                self.numeric(left, ColumnType::Double)? / self.numeric(right, ColumnType::Double)?
            }
            BinaryOp::Power => {
                let (l, r) = (
                    self.numeric(left, ColumnType::Double)?,
                    self.numeric(right, ColumnType::Double)?,
                );
                // `1^y` and `x^0` are 1 in R even when the other side is `NA`.
                when(l.clone().eq(lit(1.0)).or(r.clone().eq(lit(0.0))))
                    .then(lit(1.0))
                    .otherwise(l.pow(r))
            }
            BinaryOp::IntegerDivide if kind == ColumnType::Integer => {
                let (l, r) = (self.numeric(left, kind)?, self.numeric(right, kind)?);
                // R gives `NA` for an integer division by zero.
                when(r.clone().eq(lit(0)))
                    .then(lit(polars::prelude::Null {}).cast(DataType::Int32))
                    .otherwise(l.floor_div(r))
            }
            BinaryOp::IntegerDivide => rowwise_double(
                self.numeric(left, ColumnType::Double)?,
                self.numeric(right, ColumnType::Double)?,
                integer_divide,
            ),
            BinaryOp::Modulo => rowwise_double(
                self.numeric(left, ColumnType::Double)?,
                self.numeric(right, ColumnType::Double)?,
                modulo,
            )
            .cast(dtype(kind)),
            BinaryOp::Equal
            | BinaryOp::NotEqual
            | BinaryOp::Less
            | BinaryOp::LessEqual
            | BinaryOp::Greater
            | BinaryOp::GreaterEqual => {
                // A factor compares by its labels, as R compares it.
                let target = comparison(left_kind, right_kind)?;
                let (l, r) = (self.compared(left, target)?, self.compared(right, target)?);
                let compared = match op {
                    BinaryOp::Equal => l.clone().eq(r.clone()),
                    BinaryOp::NotEqual => l.clone().neq(r.clone()),
                    BinaryOp::Less => l.clone().lt(r.clone()),
                    BinaryOp::LessEqual => l.clone().lt_eq(r.clone()),
                    BinaryOp::Greater => l.clone().gt(r.clone()),
                    _ => l.clone().gt_eq(r.clone()),
                };
                // Polars orders `NaN` above every number and equal to itself, where any R
                // comparison with `NaN` is `NA`.
                if target == ColumnType::Double {
                    when(l.is_nan().or(r.is_nan()))
                        .then(lit(NULL).cast(DataType::Boolean))
                        .otherwise(compared)
                } else {
                    compared
                }
            }
            BinaryOp::And => self.logical(left)?.and(self.logical(right)?),
            BinaryOp::Or => self.logical(left)?.or(self.logical(right)?),
        })
    }
}

/// `apply` on each row of two double columns, either of which may be a single value. A missing
/// value enters `apply` as R's `NA_real_`, and the row is missing only when the result is that
/// `NA`, so `NA %% 0` is `NaN` and `NaN %/% NA` is `NaN`, as in R. The kernel's lowering of the same operators shares
/// `apply`, so the two never disagree on R's edge cases.
fn rowwise_double(x1: PolarsExpr, x2: PolarsExpr, apply: fn(f64, f64) -> f64) -> PolarsExpr {
    x1.map_many(
        move |columns: &mut [Column]| {
            let left = columns[0]
                .as_materialized_series()
                .f64()?
                .rechunk()
                .into_owned();
            let right = columns[1]
                .as_materialized_series()
                .f64()?
                .rechunk()
                .into_owned();
            // A single value broadcasts to the other side's length, zero included.
            let len = match (left.len(), right.len()) {
                (1, other) | (other, 1) => other,
                (left_len, right_len) => left_len.min(right_len),
            };
            let (left_values, left_validity) = contiguous(&left);
            let (right_values, right_validity) = contiguous(&right);
            let (left_step, right_step) =
                (usize::from(left.len() != 1), usize::from(right.len() != 1));
            let mut values = Vec::with_capacity(len);
            let validity = if left_validity.is_none() && right_validity.is_none() {
                if left_step == 1 && right_step == 1 {
                    values.extend(
                        left_values[..len]
                            .iter()
                            .zip(&right_values[..len])
                            .map(|(lhs, rhs)| apply(*lhs, *rhs)),
                    );
                } else {
                    values.extend((0..len).map(|row| {
                        apply(left_values[row * left_step], right_values[row * right_step])
                    }));
                }
                None
            } else {
                let mut validity = MutableBitmap::with_capacity(len);
                for row in 0..len {
                    let (left_row, right_row) = (row * left_step, row * right_step);
                    let lhs = if left_validity.is_none_or(|bits| bits.get_bit(left_row)) {
                        left_values[left_row]
                    } else {
                        NA_REAL
                    };
                    let rhs = if right_validity.is_none_or(|bits| bits.get_bit(right_row)) {
                        right_values[right_row]
                    } else {
                        NA_REAL
                    };
                    let value = apply(lhs, rhs);
                    values.push(value);
                    validity.push(!is_na_real(value));
                }
                Some(validity.into())
            };
            Ok(
                Float64Chunked::from_vec_validity(left.name().clone(), values, validity)
                    .into_column(),
            )
        },
        &[x2],
        |_, fields| Ok(Field::new(fields[0].name().clone(), DataType::Float64)),
    )
}

/// A single-chunk column's values and validity, read in place.
fn contiguous(values: &Float64Chunked) -> (&[f64], Option<&Bitmap>) {
    match values.downcast_iter().next() {
        Some(array) => (array.values().as_slice(), array.validity()),
        None => (&[], None),
    }
}

/// An `Int64` result narrowed to `Int32`, with `NA` where it does not fit, as R's integer
/// arithmetic overflows.
fn checked_int32(value: PolarsExpr) -> PolarsExpr {
    let fits = value
        .clone()
        .gt_eq(lit(-(i32::MAX as i64)))
        .and(value.clone().lt_eq(lit(i32::MAX as i64)));
    when(fits)
        .then(value.cast(DataType::Int32))
        .otherwise(lit(polars::prelude::Null {}).cast(DataType::Int32))
}

#[cfg(test)]
mod tests {
    use {
        super::parse_number,
        numeric::long_double::{Exactness, strtod},
    };

    #[test]
    fn numbers_read_as_r_reads_them() {
        // What GNU R 4.6.2's `as.numeric` gives, printed with `%.17g`.
        let cases = [
            (" 1 ", Some(1.0)),
            ("\u{b}-2.5e3\t", Some(-2500.0)),
            ("1.", Some(1.0)),
            (".5", Some(0.5)),
            ("1.e1", Some(10.0)),
            ("0.1", Some(0.1)),
            ("1e-400", Some(0.0)),
            ("1e400", Some(f64::INFINITY)),
            ("4.9e-324", Some(5e-324)),
            ("2.4703282292062328e-324", Some(5e-324)),
            ("inf", Some(f64::INFINITY)),
            ("-INFINITY", Some(f64::NEG_INFINITY)),
            ("NaN", Some(f64::NAN)),
            ("+0x1A", Some(26.0)),
            ("-0x1.8p3", Some(-12.0)),
            ("0x.1", Some(0.0625)),
            ("0X1P-2", Some(0.25)),
            ("0x1p-1023", Some(1.1125369292536007e-308)),
            // R divides by 2^1024, which overflows to infinity, so the number is zero.
            ("0x1p-1024", Some(0.0)),
            ("0x1p99999", Some(f64::INFINITY)),
            ("0x1.fffffffffffff8p1023", Some(f64::INFINITY)),
            ("0x1.00000000000008p0", Some(1.0)),
            ("0x1.000000000000081p0", Some(1.0000000000000002)),
            ("1e", None),
            ("1e+", None),
            (".", None),
            ("e5", None),
            ("+", None),
            ("--1", None),
            ("-+1", None),
            ("infin", None),
            ("NA", None),
            ("na", None),
            ("0x", None),
            ("0x1p", None),
            ("0x1p2.5", None),
            ("1d5", None),
            ("1 2", None),
            ("", None),
            ("  ", None),
        ];
        for (text, expected) in cases {
            let read = parse_number(text);
            let matches = match (read, expected) {
                (Some(read), Some(expected)) => {
                    read.to_bits() == expected.to_bits() || (read.is_nan() && expected.is_nan())
                }
                (read, expected) => read.is_none() && expected.is_none(),
            };
            assert!(matches, "{text:?}: {read:?}, R {expected:?}");
        }
    }

    /// The interpreter reads numbers as GNU R does, accumulating decimal digits in x87 extended
    /// precision, which lands one unit in the last place from the correctly rounded double for
    /// about one text in five thousand. The table rounds correctly, so decimals agree within one
    /// unit, and hexadecimal numbers of at most 16 digits, which extended precision holds
    /// exactly, agree to the bit.
    #[test]
    fn numbers_agree_with_the_interpreter() {
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _ in 0..20_000 {
            let (bits, digits) = (next(), next());
            let value = f64::from_bits(bits >> 1);
            let texts = [
                format!("{value:e}"),
                format!("{:.*e}", (digits % 20) as usize, value),
                format!(
                    "{}.{}e{}",
                    digits % 1000,
                    digits >> 40,
                    (bits % 600) as i64 - 300
                ),
                format!(
                    "0x{:x}p{}",
                    digits >> (bits % 64),
                    (bits % 2200) as i64 - 1100
                ),
                format!("0x{:x}.{:x}", digits >> 40, bits >> 20),
            ];
            for text in texts {
                let ours = parse_number(&text);
                let theirs = strtod(text.as_bytes(), b'.', false, Exactness::Allow);
                let Some(ours) = ours else {
                    panic!("{text:?}: NA, R {}", theirs.value);
                };
                assert_eq!(theirs.length, text.len(), "{text:?}");
                let distance = ours.to_bits().abs_diff(theirs.value.to_bits());
                let allowed = if text.starts_with("0x") { 0 } else { 1 };
                assert!(
                    distance <= allowed,
                    "{text:?}: {ours:e}, R {:e}",
                    theirs.value
                );
            }
        }
    }
}
