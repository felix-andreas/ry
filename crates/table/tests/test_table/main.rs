//! The table engine, driven directly from Rust. Every expected value that encodes data.table
//! semantics (join layout, rolling matches, group order, `NA` handling) was read from data.table
//! 1.17 under GNU R on the same inputs.

mod lazy;

use {
    syntax::testing::{SplitMix64, for_each_seed},
    table::{
        ColumnType, Schema, Table,
        convert::{NA_INTEGER, NA_REAL, RVector, is_na_real, to_r, to_series},
        factor, ffi, io, ops,
        polars::prelude::{IntoColumn, PlSmallStr},
        query::{
            Aggregate, BinaryOp, Comparison, Executed, Expr, Join, Mult, On, Output, Query,
            ResultType, Roll, Rows, Select, SortKey, UnaryOp,
            build::{aggregate, binary, column},
            execute, execute_with_plans_only, plan, result_type,
        },
    },
};

fn frame(columns: Vec<(&str, RVector)>) -> Table {
    Table::from_r(
        columns
            .into_iter()
            .map(|(name, vector)| (PlSmallStr::from(name), vector))
            .collect(),
    )
    .unwrap_or_else(|error| panic!("cannot build the frame: {error}"))
}

fn ints(values: &[i32]) -> RVector {
    RVector::Integer(values.to_vec())
}

fn doubles(values: &[f64]) -> RVector {
    RVector::Double(values.to_vec())
}

fn strings(values: &[&str]) -> RVector {
    RVector::Character(
        values
            .iter()
            .map(|value| (*value != "NA").then(|| value.to_string()))
            .collect(),
    )
}

fn get(table: &mut Table, name: &str) -> RVector {
    table
        .column_r(name)
        .unwrap_or_else(|error| panic!("no column {name}: {error}"))
}

/// A column read back from a table, compared bit for bit so that `NA_real_` equals itself and
/// differs from `NaN`, which `f64` equality cannot express.
#[derive(Debug)]
struct Read(RVector);

impl PartialEq<RVector> for Read {
    fn eq(&self, other: &RVector) -> bool {
        match (&self.0, other) {
            (RVector::Double(left), RVector::Double(right)) => {
                left.len() == right.len()
                    && left
                        .iter()
                        .zip(right)
                        .all(|(left, right)| left.to_bits() == right.to_bits())
            }
            (left, right) => left == right,
        }
    }
}

fn read(table: &mut Table, name: &str) -> Read {
    Read(get(table, name))
}

fn run(table: &mut Table, query: Query) -> Output {
    execute(table, query)
        .unwrap_or_else(|error| panic!("query failed: {error}"))
        .output
}

fn run_table(table: &mut Table, query: Query) -> Table {
    match run(table, query) {
        Output::Table(result) => result,
        other => panic!("expected a table, got {other:?}"),
    }
}

fn names(table: &Table) -> Vec<String> {
    table
        .schema()
        .columns
        .iter()
        .map(|(name, _)| name.to_string())
        .collect()
}

fn set(name: &str, expr: Expr) -> (PlSmallStr, Option<Expr>) {
    (PlSmallStr::from(name), Some(expr))
}

fn named(name: &str, expr: Expr) -> (PlSmallStr, Expr) {
    (PlSmallStr::from(name), expr)
}

#[test]
fn na_and_nan_stay_distinct_across_the_boundary() {
    let values = vec![1.5, NA_REAL, f64::NAN, -0.0];
    let series = to_series("x".into(), RVector::Double(values.clone()))
        .unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(series.null_count(), 1, "only NA_real_ becomes a null");
    let RVector::Double(back) = to_r(&series).unwrap_or_else(|error| panic!("{error}")) else {
        panic!("not double")
    };
    assert_eq!(back[0], 1.5);
    assert!(is_na_real(back[1]), "the null comes back as NA_real_");
    assert!(
        back[2].is_nan() && !is_na_real(back[2]),
        "NaN stays NaN, not NA"
    );
    assert_eq!(back[3].to_bits(), (-0.0f64).to_bits());

    let series =
        to_series("i".into(), ints(&[1, NA_INTEGER, 3])).unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(series.null_count(), 1);
    assert_eq!(
        to_r(&series).unwrap_or_else(|error| panic!("{error}")),
        ints(&[1, NA_INTEGER, 3])
    );

    let logical = RVector::Logical(vec![1, 0, NA_INTEGER]);
    let series = to_series("l".into(), logical.clone()).unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(
        to_r(&series).unwrap_or_else(|error| panic!("{error}")),
        logical
    );

    let factor = RVector::Factor {
        codes: vec![2, 1, NA_INTEGER, 2],
        levels: vec!["lo".into(), "hi".into()],
    };
    let series = to_series("f".into(), factor.clone()).unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(
        to_r(&series).unwrap_or_else(|error| panic!("{error}")),
        factor,
        "level order survives"
    );
}

#[test]
fn integer_and_double_data_move_into_arrow_without_a_copy() {
    let values: Vec<f64> = (0..1000).map(f64::from).collect();
    let address = values.as_ptr();
    let table = frame(vec![("x", RVector::Double(values))]);
    let slice = table
        .column_slice_f64("x")
        .unwrap_or_else(|| panic!("no zero-copy view"));
    assert_eq!(
        slice.as_ptr(),
        address,
        "the R buffer became the Arrow buffer"
    );

    // A column with nulls has no zero-copy view, because R needs NA_real_ written into the data.
    let mut with_na = frame(vec![("x", doubles(&[1.0, NA_REAL]))]);
    assert!(with_na.column_slice_f64("x").is_none());
    assert!(is_na_real(match get(&mut with_na, "x") {
        RVector::Double(values) => values[1],
        _ => panic!("not double"),
    }));
}

#[test]
fn copy_on_modify_forks_only_the_column_list() {
    let mut original = frame(vec![
        ("x", doubles(&[1.0, 2.0])),
        ("y", doubles(&[3.0, 4.0])),
    ]);
    let before = original.column_slice_f64("x").map(<[f64]>::as_ptr);
    let mut fork = original.fork();
    assert_eq!(
        fork.column_slice_f64("x").map(<[f64]>::as_ptr),
        before,
        "the fork shares the buffers"
    );

    let update = Query {
        select: Select::Assign(vec![set(
            "x",
            binary(BinaryOp::Multiply, column("x"), Expr::Double(2.0)),
        )]),
        ..Query::default()
    };
    run(&mut fork, update);
    assert_eq!(read(&mut fork, "x"), doubles(&[2.0, 4.0]));
    assert_eq!(
        read(&mut original, "x"),
        doubles(&[1.0, 2.0]),
        "the shared original is unchanged"
    );
    assert_eq!(
        original.column_slice_f64("y").map(<[f64]>::as_ptr),
        fork.column_slice_f64("y").map(<[f64]>::as_ptr),
        "the untouched column is still shared"
    );
}

#[test]
fn an_in_place_update_leaves_other_columns_alone() {
    let mut table = frame(vec![
        ("x", doubles(&[1.0, 2.0, 3.0])),
        ("y", doubles(&[3.0, 4.0, 5.0])),
    ]);
    let y = table.column_slice_f64("y").map(<[f64]>::as_ptr);
    run(
        &mut table,
        Query {
            select: Select::Assign(vec![set(
                "z",
                binary(BinaryOp::Add, column("x"), column("y")),
            )]),
            ..Query::default()
        },
    );
    assert_eq!(names(&table), ["x", "y", "z"]);
    assert_eq!(read(&mut table, "z"), doubles(&[4.0, 6.0, 8.0]));
    assert_eq!(table.column_slice_f64("y").map(<[f64]>::as_ptr), y);
}

#[test]
fn the_schema_prints_and_parses_in_the_checkers_notation() {
    let table = frame(vec![
        ("id", ints(&[1])),
        ("price", doubles(&[1.0])),
        ("ticker", strings(&["a"])),
    ]);
    let schema = table.schema();
    assert_eq!(
        schema.to_string(),
        "DataFrame{id: integer[], price: double[], ticker: character[]}"
    );
    assert_eq!(
        Schema::parse(&schema.to_string()).ok(),
        Some(schema.clone())
    );
    assert!(schema.check(&table).is_ok());
    let wrong = Schema::parse("DataFrame{id: integer[], price: integer[], ticker: character[]}")
        .unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(
        wrong.check(&table).map_err(|error| error.to_string()),
        Err("column `price` is double[], but the schema declares integer[]".to_string())
    );
}

#[test]
fn polars_dtypes_without_an_r_type_are_normalized() {
    use table::polars::prelude::{DataFrame, NamedFrom, Series};
    let input = DataFrame::new_infer_height(vec![
        Series::new("small".into(), &[1i16, 2]).into_column(),
        Series::new("wide".into(), &[1i64, 2]).into_column(),
        Series::new("single".into(), &[1.5f32, 2.5]).into_column(),
    ])
    .unwrap_or_else(|error| panic!("{error}"));
    let table = Table::new(input).unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(
        table.schema().to_string(),
        "DataFrame{small: integer[], wide: double[], single: double[]}"
    );
}

#[test]
fn the_arrow_c_interface_round_trips_without_copying() {
    let values: Vec<f64> = vec![1.0, 2.0, 3.0];
    let table = frame(vec![
        ("x", RVector::Double(values)),
        ("name", strings(&["a", "NA", "c"])),
    ]);
    let address = table.column_slice_f64("x").map(<[f64]>::as_ptr);

    let exported = ffi::export_column(&table, "x").unwrap_or_else(|error| panic!("{error}"));
    let series = unsafe { ffi::import_column(exported.array, &exported.schema) }
        .unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(
        series
            .f64()
            .ok()
            .and_then(|chunked| chunked.cont_slice().ok())
            .map(<[f64]>::as_ptr),
        address,
        "the imported column points at the same buffer"
    );

    let exported = ffi::export_table(&table).unwrap_or_else(|error| panic!("{error}"));
    let mut back = unsafe { ffi::import_table(exported.array, &exported.schema) }
        .unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(back.schema(), table.schema());
    assert_eq!(read(&mut back, "name"), strings(&["a", "NA", "c"]));
    assert_eq!(back.column_slice_f64("x").map(<[f64]>::as_ptr), address);
}

fn sales() -> Table {
    frame(vec![
        ("g", strings(&["b", "a", "b", "c", "a"])),
        ("v", ints(&[1, NA_INTEGER, 3, 4, 5])),
        ("w", doubles(&[1.0, 2.0, 3.0, 4.0, 5.0])),
    ])
}

#[test]
fn by_keeps_first_appearance_and_na_propagates_unless_removed() {
    let mut table = sales();
    let query = Query {
        select: Select::Columns(vec![
            named("s", aggregate(Aggregate::Sum, column("v"))),
            named("n", Expr::Count),
        ]),
        by: vec![named("g", column("g"))],
        ..Query::default()
    };
    let mut result = run_table(&mut table, query);
    assert_eq!(names(&result), ["g", "s", "n"]);
    assert_eq!(read(&mut result, "g"), strings(&["b", "a", "c"]));
    assert_eq!(read(&mut result, "s"), ints(&[4, NA_INTEGER, 4]));
    assert_eq!(read(&mut result, "n"), ints(&[2, 2, 1]));
    assert_eq!(
        result.schema().to_string(),
        "DataFrame{g: character[], s: integer[], n: integer[]}"
    );
}

#[test]
fn keyby_sorts_and_keys_the_result() {
    let mut table = sales();
    let query = Query {
        select: Select::Columns(vec![named(
            "s",
            Expr::Aggregate {
                function: Aggregate::Sum,
                arg: Box::new(column("v")),
                na_rm: true,
            },
        )]),
        by: vec![named("g", column("g"))],
        keyed: true,
        ..Query::default()
    };
    let mut result = run_table(&mut table, query);
    assert_eq!(read(&mut result, "g"), strings(&["a", "b", "c"]));
    assert_eq!(read(&mut result, "s"), ints(&[5, 4, 4]));
    assert_eq!(result.key(), [PlSmallStr::from("g")]);
}

#[test]
fn every_gforce_aggregate_lowers_to_one_grouped_plan() {
    let mut table = frame(vec![
        ("g", ints(&[1, 1, 1, 2, 2])),
        ("x", doubles(&[1.0, 2.0, 6.0, 3.0, 5.0])),
    ]);
    let functions = [
        ("sum", Aggregate::Sum),
        ("mean", Aggregate::Mean),
        ("min", Aggregate::Min),
        ("max", Aggregate::Max),
        ("first", Aggregate::First),
        ("last", Aggregate::Last),
        ("median", Aggregate::Median),
        ("sd", Aggregate::Sd),
        ("var", Aggregate::Var),
        ("length", Aggregate::Length),
    ];
    let mut columns: Vec<_> = functions
        .iter()
        .map(|(name, function)| named(name, aggregate(*function, column("x"))))
        .collect();
    columns.push(named("N", Expr::Count));
    let query = Query {
        select: Select::Columns(columns),
        by: vec![named("g", column("g"))],
        ..Query::default()
    };
    let explained = plan(&table, query.clone())
        .and_then(|plan| Ok(plan.explain(true)?))
        .unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(
        explained.matches("AGGREGATE").count(),
        1,
        "one grouped aggregation:\n{explained}"
    );
    let mut result = run_table(&mut table, query);
    let expect = |result: &mut Table, name: &str, values: &[f64]| match get(result, name) {
        RVector::Double(found) => {
            for (found, expected) in found.iter().zip(values) {
                assert!(
                    (found - expected).abs() < 1e-12,
                    "{name}: {found} != {expected}"
                );
            }
        }
        other => panic!("{name} is {other:?}"),
    };
    expect(&mut result, "sum", &[9.0, 8.0]);
    expect(&mut result, "mean", &[3.0, 4.0]);
    expect(&mut result, "min", &[1.0, 3.0]);
    expect(&mut result, "max", &[6.0, 5.0]);
    expect(&mut result, "first", &[1.0, 3.0]);
    expect(&mut result, "last", &[6.0, 5.0]);
    expect(&mut result, "median", &[2.0, 4.0]);
    expect(&mut result, "sd", &[(7.0f64).sqrt(), (2.0f64).sqrt()]);
    expect(&mut result, "var", &[7.0, 2.0]);
    assert_eq!(read(&mut result, "length"), ints(&[3, 2]));
    assert_eq!(read(&mut result, "N"), ints(&[3, 2]));
}

#[test]
fn head_recycles_into_rows_per_group() {
    let mut table = sales();
    let query = Query {
        select: Select::Columns(vec![named("top", Expr::Head(Box::new(column("v")), 2))]),
        by: vec![named("g", column("g"))],
        ..Query::default()
    };
    let mut result = run_table(&mut table, query);
    assert_eq!(read(&mut result, "g"), strings(&["b", "b", "a", "a", "c"]));
    assert_eq!(read(&mut result, "top"), ints(&[1, 3, NA_INTEGER, 5, 4]));
}

#[test]
fn filters_order_and_positions_select_rows() {
    let mut table = sales();
    let filter = binary(BinaryOp::Greater, column("v"), Expr::Integer(2));
    let mut result = run_table(
        &mut table,
        Query {
            rows: Rows::Filter(filter),
            ..Query::default()
        },
    );
    assert_eq!(
        read(&mut result, "v"),
        ints(&[3, 4, 5]),
        "an NA in the filter drops the row"
    );

    let order = Rows::Order(vec![
        SortKey {
            expr: column("g"),
            descending: false,
        },
        SortKey {
            expr: column("w"),
            descending: true,
        },
    ]);
    let mut result = run_table(
        &mut table,
        Query {
            rows: order,
            ..Query::default()
        },
    );
    assert_eq!(read(&mut result, "w"), doubles(&[5.0, 2.0, 3.0, 1.0, 4.0]));

    let order = Rows::Order(vec![SortKey {
        expr: column("v"),
        descending: false,
    }]);
    let mut result = run_table(
        &mut table,
        Query {
            rows: order,
            ..Query::default()
        },
    );
    assert_eq!(
        read(&mut result, "v"),
        ints(&[1, 3, 4, 5, NA_INTEGER]),
        "order puts NA last"
    );

    let mut result = run_table(
        &mut table,
        Query {
            rows: Rows::Positions(vec![4, 0]),
            ..Query::default()
        },
    );
    assert_eq!(read(&mut result, "g"), strings(&["a", "b"]));
}

/// Row-wise operators, each on its own small frame, evaluated as a bare `j`, which gives a vector.
#[test]
fn row_wise_operators_follow_r() {
    let integers = || vec![("x", ints(&[i32::MAX, 7, -7])), ("y", ints(&[1, 2, 2]))];
    let numbers_as_logicals = || vec![("a", ints(&[0, 2])), ("b", ints(&[2, 0]))];
    let cases = [
        (
            "overflow is NA",
            integers(),
            binary(BinaryOp::Add, column("x"), column("y")),
            ints(&[NA_INTEGER, 9, -5]),
        ),
        (
            "`/` is double",
            integers(),
            binary(BinaryOp::Divide, column("x"), column("y")),
            doubles(&[i32::MAX as f64, 3.5, -3.5]),
        ),
        (
            "`%/%` floors",
            integers(),
            binary(BinaryOp::IntegerDivide, column("x"), column("y")),
            ints(&[i32::MAX, 3, -4]),
        ),
        (
            "`%%` takes the divisor's sign",
            integers(),
            binary(BinaryOp::Modulo, column("x"), column("y")),
            ints(&[0, 1, 1]),
        ),
        (
            "negation",
            integers(),
            Expr::Unary(UnaryOp::Negate, Box::new(column("y"))),
            ints(&[-1, -2, -2]),
        ),
        (
            "`!` of a number",
            numbers_as_logicals(),
            Expr::Unary(UnaryOp::Not, Box::new(column("a"))),
            RVector::Logical(vec![1, 0]),
        ),
        (
            "`&` of numbers",
            numbers_as_logicals(),
            binary(BinaryOp::And, column("a"), column("b")),
            RVector::Logical(vec![0, 0]),
        ),
        (
            "`|` of numbers",
            numbers_as_logicals(),
            binary(BinaryOp::Or, column("a"), column("b")),
            RVector::Logical(vec![1, 1]),
        ),
        (
            "a logical against a string compares its R spelling",
            vec![
                ("l", RVector::Logical(vec![1, 0])),
                ("s", strings(&["TRUE", "TRUE"])),
            ],
            binary(BinaryOp::Equal, column("l"), column("s")),
            RVector::Logical(vec![1, 0]),
        ),
        (
            "an NA ifelse test gives NA",
            vec![("t", RVector::Logical(vec![1, NA_INTEGER]))],
            Expr::IfElse(
                Box::new(column("t")),
                Box::new(Expr::Double(1.0)),
                Box::new(Expr::Double(2.0)),
            ),
            doubles(&[1.0, NA_REAL]),
        ),
    ];
    for (what, columns, expr, expected) in cases {
        let mut table = frame(columns);
        let query = Query {
            select: Select::Value(expr),
            ..Query::default()
        };
        let Output::Vector(series) = run(&mut table, query) else {
            panic!("{what}: a bare j is not a vector")
        };
        let found = to_r(&series).unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(Read(found), expected, "{what}");
    }
}

#[test]
fn column_references_are_checked_before_the_query_runs() {
    let mut table = sales();
    let query = Query {
        select: Select::Value(aggregate(Aggregate::Sum, column("pric"))),
        ..Query::default()
    };
    assert_eq!(
        result_type(&table.schema(), table.key(), &query).map_err(|error| error.to_string()),
        Err("the frame has no column `pric`".to_string())
    );
    assert!(execute(&mut table, query).is_err());

    let query = Query {
        rows: Rows::Filter(column("w")),
        ..Query::default()
    };
    assert_eq!(
        result_type(&table.schema(), table.key(), &query).map_err(|error| error.to_string()),
        Err("invalid query: a row filter must be logical, not double[]".to_string())
    );

    let query = Query {
        select: Select::Columns(vec![named("m", aggregate(Aggregate::Mean, column("v")))]),
        by: vec![named("g", column("g"))],
        ..Query::default()
    };
    assert_eq!(
        result_type(&table.schema(), table.key(), &query).ok(),
        Some(ResultType::Table(Schema::new([
            ("g", ColumnType::Character),
            ("m", ColumnType::Double)
        ])))
    );
}

fn join_x() -> Table {
    frame(vec![
        ("id", ints(&[1, 2, 2, 3])),
        ("v", doubles(&[10.0, 20.0, 21.0, 30.0])),
        ("w", strings(&["a", "b", "c", "d"])),
    ])
}

fn join_i() -> Table {
    frame(vec![
        ("id", ints(&[2, 4, 1])),
        ("v", doubles(&[100.0, 400.0, 111.0])),
    ])
}

fn join(i: &mut Table, on: &[(&str, &str)], drop_unmatched: bool, roll: Roll) -> Rows {
    Rows::Join(Join {
        other: i.clone(),
        on: on.iter().map(|(x, i)| On::equal(*x, *i)).collect(),
        drop_unmatched,
        roll,
        mult: Mult::All,
        each_i: false,
    })
}

#[test]
fn a_join_follows_the_rows_of_i_with_data_tables_column_layout() {
    let (mut x, mut i) = (join_x(), join_i());
    let rows = join(&mut i, &[("id", "id")], false, Roll::None);
    let mut result = run_table(
        &mut x,
        Query {
            rows,
            ..Query::default()
        },
    );
    assert_eq!(names(&result), ["id", "v", "w", "i.v"]);
    assert_eq!(read(&mut result, "id"), ints(&[2, 2, 4, 1]));
    assert_eq!(
        read(&mut result, "v"),
        doubles(&[20.0, 21.0, NA_REAL, 10.0])
    );
    assert_eq!(read(&mut result, "w"), strings(&["b", "c", "NA", "a"]));
    assert_eq!(
        read(&mut result, "i.v"),
        doubles(&[100.0, 100.0, 400.0, 111.0])
    );

    let rows = join(&mut i, &[("id", "id")], true, Roll::None);
    let mut result = run_table(
        &mut x,
        Query {
            rows,
            ..Query::default()
        },
    );
    assert_eq!(
        read(&mut result, "id"),
        ints(&[2, 2, 1]),
        "nomatch = NULL drops unmatched rows of i"
    );
}

fn prices() -> Table {
    let mut table = frame(vec![
        ("g", ints(&[1, 1, 1, 2])),
        ("t", ints(&[1, 5, 9, 3])),
        ("price", doubles(&[1.0, 5.0, 9.0, 3.0])),
    ]);
    table
        .set_key(&["g", "t"])
        .unwrap_or_else(|error| panic!("{error}"));
    table
}

fn trades() -> Table {
    frame(vec![
        ("g", ints(&[1, 2, 1, 1])),
        ("t", ints(&[6, 2, 0, 9])),
        ("q", ints(&[1, 2, 3, 4])),
    ])
}

#[test]
fn rolling_joins_match_data_table() {
    let cases = [
        (Roll::Backward(None), [5.0, NA_REAL, NA_REAL, 9.0]),
        (Roll::Forward(None), [9.0, 3.0, 1.0, 9.0]),
        (Roll::Nearest, [5.0, 3.0, 1.0, 9.0]),
        (Roll::Backward(Some(2.0)), [5.0, NA_REAL, NA_REAL, 9.0]),
        // 6 is more than 0.5 after 5, and an exact match is within any window.
        (Roll::Backward(Some(0.5)), [NA_REAL, NA_REAL, NA_REAL, 9.0]),
    ];
    for (roll, expected) in cases {
        let (mut x, mut i) = (prices(), trades());
        let rows = join(&mut i, &[("g", "g"), ("t", "t")], false, roll);
        let mut result = run_table(
            &mut x,
            Query {
                rows,
                ..Query::default()
            },
        );
        assert_eq!(names(&result), ["g", "t", "price", "q"]);
        assert_eq!(
            read(&mut result, "t"),
            ints(&[6, 2, 0, 9]),
            "the rolled column carries i's values ({roll:?})"
        );
        assert_eq!(
            read(&mut result, "q"),
            ints(&[1, 2, 3, 4]),
            "rows follow i ({roll:?})"
        );
        let RVector::Double(found) = get(&mut result, "price") else {
            panic!("not double")
        };
        for (found, expected) in found.iter().zip(expected) {
            assert!(
                found.to_bits() == expected.to_bits() || found == &expected,
                "{roll:?}: {found:?} != {expected:?}"
            );
        }
    }
}

#[test]
fn assignment_by_subset_fills_na_and_by_group_uses_windows() {
    let mut table = sales();
    let filter = binary(BinaryOp::Greater, column("v"), Expr::Integer(2));
    let assign = vec![set(
        "z",
        binary(BinaryOp::Multiply, column("v"), Expr::Integer(2)),
    )];
    run(
        &mut table,
        Query {
            rows: Rows::Filter(filter),
            select: Select::Assign(assign),
            ..Query::default()
        },
    );
    assert_eq!(
        read(&mut table, "z"),
        ints(&[NA_INTEGER, NA_INTEGER, 6, 8, 10])
    );

    let total = vec![set("total", aggregate(Aggregate::Sum, column("w")))];
    run(
        &mut table,
        Query {
            select: Select::Assign(total),
            by: vec![named("g", column("g"))],
            ..Query::default()
        },
    );
    assert_eq!(
        read(&mut table, "total"),
        doubles(&[4.0, 7.0, 4.0, 4.0, 7.0])
    );

    run(
        &mut table,
        Query {
            select: Select::Assign(vec![(PlSmallStr::from("total"), None)]),
            ..Query::default()
        },
    );
    assert_eq!(names(&table), ["g", "v", "w", "z"], "`:= NULL` deletes");
}

#[test]
fn a_filtered_grouped_assignment_groups_only_the_selected_rows() {
    let mut table = sales();
    let filter = binary(BinaryOp::Greater, column("w"), Expr::Double(1.5));
    let assign = vec![set("n", Expr::Count)];
    run(
        &mut table,
        Query {
            rows: Rows::Filter(filter),
            select: Select::Assign(assign),
            by: vec![named("g", column("g"))],
            ..Query::default()
        },
    );
    // Rows 2 to 5 pass: groups a (rows 2, 5), b (row 3) and c (row 4); row 1 gets NA.
    assert_eq!(read(&mut table, "n"), ints(&[NA_INTEGER, 2, 1, 1, 2]));

    // Overwriting an existing column: a selected row whose group computes NA takes the NA, and the
    // unselected row 1 keeps its value.
    let mut table = sales();
    let filter = binary(BinaryOp::Greater, column("w"), Expr::Double(1.5));
    let assign = vec![set("v", aggregate(Aggregate::Sum, column("v")))];
    run(
        &mut table,
        Query {
            rows: Rows::Filter(filter),
            select: Select::Assign(assign),
            by: vec![named("g", column("g"))],
            ..Query::default()
        },
    );
    assert_eq!(
        read(&mut table, "v"),
        ints(&[1, NA_INTEGER, 3, 4, NA_INTEGER])
    );
}

/// Grouped sums and means over random data with NAs, checked against a direct computation.
#[test]
fn fuzz_grouped_aggregates_against_a_reference() {
    for_each_seed(40, |seed| {
        let mut rng = SplitMix64(seed);
        let rows = 1 + rng.below(300);
        let groups = 1 + rng.below(12);
        let keys: Vec<i32> = (0..rows).map(|_| rng.below(groups) as i32).collect();
        let values: Vec<f64> = (0..rows)
            .map(|_| {
                if rng.chance(1, 10) {
                    NA_REAL
                } else {
                    rng.below(1000) as f64 / 8.0
                }
            })
            .collect();
        let na_rm = rng.chance(1, 2);
        let mut table = frame(vec![
            ("k", ints(&keys)),
            ("x", RVector::Double(values.clone())),
        ]);
        let query = Query {
            select: Select::Columns(vec![
                named(
                    "s",
                    Expr::Aggregate {
                        function: Aggregate::Sum,
                        arg: Box::new(column("x")),
                        na_rm,
                    },
                ),
                named(
                    "m",
                    Expr::Aggregate {
                        function: Aggregate::Mean,
                        arg: Box::new(column("x")),
                        na_rm,
                    },
                ),
            ]),
            by: vec![named("k", column("k"))],
            ..Query::default()
        };
        let mut result = run_table(&mut table, query);
        let RVector::Integer(found_keys) = get(&mut result, "k") else {
            panic!("keys")
        };
        let RVector::Double(sums) = get(&mut result, "s") else {
            panic!("sums")
        };
        let RVector::Double(means) = get(&mut result, "m") else {
            panic!("means")
        };
        let mut order = Vec::new();
        for key in &keys {
            if !order.contains(key) {
                order.push(*key);
            }
        }
        assert_eq!(found_keys, order, "groups in order of first appearance");
        for (index, key) in order.iter().enumerate() {
            let members: Vec<f64> = keys
                .iter()
                .zip(&values)
                .filter(|(k, _)| *k == key)
                .map(|(_, v)| *v)
                .collect();
            let has_na = members.iter().any(|value| is_na_real(*value));
            let present: Vec<f64> = members
                .iter()
                .copied()
                .filter(|value| !is_na_real(*value))
                .collect();
            if has_na && !na_rm {
                assert!(
                    is_na_real(sums[index]) && is_na_real(means[index]),
                    "NA propagates"
                );
                continue;
            }
            let sum: f64 = present.iter().sum();
            assert!(
                (sums[index] - sum).abs() < 1e-9,
                "sum {} != {sum}",
                sums[index]
            );
            if present.is_empty() {
                assert!(means[index].is_nan(), "the mean of nothing is NaN, as in R");
            } else {
                assert!((means[index] - sum / present.len() as f64).abs() < 1e-9);
            }
        }
    });
}

/// Random R vectors survive the trip into Arrow and back unchanged, NA and NaN included.
#[test]
fn fuzz_boundary_round_trip() {
    for_each_seed(200, |seed| {
        let mut rng = SplitMix64(seed);
        let length = rng.below(64);
        let vector = match rng.below(5) {
            0 => RVector::Integer(
                (0..length)
                    .map(|_| {
                        if rng.chance(1, 6) {
                            NA_INTEGER
                        } else {
                            rng.next_u64() as i32 | 1
                        }
                    })
                    .collect(),
            ),
            1 => RVector::Double(
                (0..length)
                    .map(|_| match rng.below(8) {
                        0 => NA_REAL,
                        1 => f64::NAN,
                        2 => f64::INFINITY,
                        _ => f64::from_bits(rng.next_u64() & !(0x7FF << 52)),
                    })
                    .collect(),
            ),
            2 => RVector::Logical(
                (0..length)
                    .map(|_| [0, 1, NA_INTEGER][rng.below(3)])
                    .collect(),
            ),
            3 => RVector::Character(
                (0..length)
                    .map(|_| (!rng.chance(1, 5)).then(|| format!("s{}", rng.below(9))))
                    .collect(),
            ),
            _ => {
                let levels: Vec<String> = (0..1 + rng.below(5))
                    .map(|level| format!("l{level}"))
                    .collect();
                let codes = (0..length)
                    .map(|_| {
                        if rng.chance(1, 6) {
                            NA_INTEGER
                        } else {
                            1 + rng.below(levels.len()) as i32
                        }
                    })
                    .collect();
                RVector::Factor { codes, levels }
            }
        };
        let series =
            to_series("v".into(), vector.clone()).unwrap_or_else(|error| panic!("{error}"));
        let back = to_r(&series).unwrap_or_else(|error| panic!("{error}"));
        match (&vector, &back) {
            (RVector::Double(left), RVector::Double(right)) => {
                assert_eq!(left.len(), right.len());
                for (left, right) in left.iter().zip(right) {
                    assert!(
                        left.to_bits() == right.to_bits()
                            || (left.is_nan()
                                && right.is_nan()
                                && is_na_real(*left) == is_na_real(*right))
                    );
                }
            }
            _ => assert_eq!(vector, back),
        }
    });
}

#[test]
fn factors_with_different_levels_join_by_label() {
    let factor = |codes: &[i32], levels: &[&str]| RVector::Factor {
        codes: codes.to_vec(),
        levels: levels.iter().map(|level| level.to_string()).collect(),
    };
    let mut x = frame(vec![
        ("k", factor(&[1, 2, 3], &["a", "b", "c"])),
        ("v", ints(&[1, 2, 3])),
    ]);
    let mut i = frame(vec![
        ("k", factor(&[2, 1, 1], &["b", "d"])),
        ("w", doubles(&[1.0, 2.0, 3.0])),
    ]);
    let rows = join(&mut i, &[("k", "k")], false, Roll::None);
    let mut result = run_table(
        &mut x,
        Query {
            rows,
            ..Query::default()
        },
    );
    assert_eq!(
        read(&mut result, "k"),
        factor(&[2, 1, 1], &["b", "d"]),
        "the join column keeps i's levels"
    );
    assert_eq!(read(&mut result, "v"), ints(&[NA_INTEGER, 2, 2]));
}

fn query(rows: Rows, select: Select) -> Query {
    Query {
        rows,
        select,
        ..Query::default()
    }
}

#[test]
fn a_filtered_assignment_aggregates_over_the_selected_rows_only() {
    let mut x = frame(vec![
        ("g", strings(&["a", "b", "a"])),
        ("v", ints(&[1, 2, 3])),
    ]);
    let selected = Rows::Filter(binary(
        BinaryOp::Equal,
        column("g"),
        Expr::Character("a".to_string()),
    ));
    run(
        &mut x,
        query(
            selected.clone(),
            Select::Assign(vec![
                set("s", aggregate(Aggregate::Sum, column("v"))),
                set("n", Expr::Count),
            ]),
        ),
    );
    assert_eq!(read(&mut x, "s"), ints(&[4, NA_INTEGER, 4]));
    assert_eq!(read(&mut x, "n"), ints(&[2, NA_INTEGER, 2]));
}

#[test]
fn a_keyed_join_without_on_matches_the_leading_columns_of_i() {
    let mut x = frame(vec![
        ("id", ints(&[1, 2, 3])),
        ("v", doubles(&[10.0, 20.0, 30.0])),
    ]);
    x.set_key(&["id"]).unwrap_or_else(|error| panic!("{error}"));
    let mut i = frame(vec![("code", ints(&[3, 1])), ("id", ints(&[1, 2]))]);
    let rows = join(&mut i, &[], false, Roll::None);
    let mut result = run_table(&mut x, query(rows, Select::All));
    assert_eq!(names(&result), ["id", "v", "i.id"]);
    assert_eq!(read(&mut result, "id"), ints(&[3, 1]));
    assert_eq!(read(&mut result, "v"), doubles(&[30.0, 10.0]));
    assert_eq!(read(&mut result, "i.id"), ints(&[1, 2]));
}

#[test]
fn na_keys_join_each_other() {
    let mut x = frame(vec![
        ("k", ints(&[1, NA_INTEGER, 3])),
        ("v", doubles(&[1.0, 2.0, 3.0])),
    ]);
    let mut i = frame(vec![("k", ints(&[NA_INTEGER, 3]))]);
    let rows = join(&mut i, &[("k", "k")], false, Roll::None);
    let mut result = run_table(&mut x, query(rows, Select::All));
    assert_eq!(read(&mut result, "k"), ints(&[NA_INTEGER, 3]));
    assert_eq!(read(&mut result, "v"), doubles(&[2.0, 3.0]));
}

#[test]
fn a_rolling_inner_join_keeps_matches_whose_values_are_na() {
    let mut x = frame(vec![("t", ints(&[1, 5])), ("v", doubles(&[NA_REAL, 2.0]))]);
    let mut i = frame(vec![("t", ints(&[0, 2, 6]))]);
    let rows = join(&mut i, &[("t", "t")], true, Roll::Backward(None));
    let mut result = run_table(&mut x, query(rows, Select::All));
    assert_eq!(read(&mut result, "t"), ints(&[2, 6]));
    assert_eq!(read(&mut result, "v"), doubles(&[NA_REAL, 2.0]));
}

#[test]
fn a_join_column_takes_the_type_of_i() {
    let mut x = frame(vec![("id", ints(&[1, 2])), ("v", doubles(&[10.0, 20.0]))]);
    let mut i = frame(vec![
        ("id", doubles(&[1.5, 2.0])),
        ("v", doubles(&[1.0, 2.0])),
    ]);
    let rows = join(&mut i, &[("id", "id")], false, Roll::None);
    let select = Select::Columns(vec![named("id", column("id")), named("iv", column("i.v"))]);
    let joined = query(rows, select);
    assert_eq!(
        result_type(&x.schema(), x.key(), &joined).ok(),
        Some(ResultType::Table(Schema {
            columns: vec![
                ("id".into(), ColumnType::Double),
                ("iv".into(), ColumnType::Double),
            ]
        }))
    );
    let mut result = run_table(&mut x, joined);
    assert_eq!(read(&mut result, "id"), doubles(&[1.5, 2.0]));
    assert_eq!(read(&mut result, "iv"), doubles(&[1.0, 2.0]));
}

#[test]
fn reordering_positions_drop_the_key() {
    let mut x = frame(vec![("id", ints(&[1, 2, 3]))]);
    x.set_key(&["id"]).unwrap_or_else(|error| panic!("{error}"));
    let kept = run_table(&mut x, query(Rows::Positions(vec![0, 2]), Select::All));
    assert_eq!(kept.key(), ["id"]);
    let reordered = run_table(&mut x, query(Rows::Positions(vec![2, 0]), Select::All));
    assert!(reordered.key().is_empty());
}

#[test]
fn nan_compares_sorts_and_aggregates_as_in_r() {
    let mut x = frame(vec![("d", doubles(&[1.0, f64::NAN, -1.0, NA_REAL]))]);
    let positive = Rows::Filter(binary(BinaryOp::Greater, column("d"), Expr::Double(0.0)));
    let mut kept = run_table(&mut x, query(positive, Select::All));
    assert_eq!(read(&mut kept, "d"), doubles(&[1.0]));

    let descending = Rows::Order(vec![SortKey {
        expr: column("d"),
        descending: true,
    }]);
    let mut sorted = run_table(&mut x, query(descending, Select::All));
    assert_eq!(
        read(&mut sorted, "d"),
        doubles(&[1.0, -1.0, f64::NAN, NA_REAL])
    );

    // `order` keeps `NA` and `NaN` in their original order at the end, in either direction.
    let mut na_first = frame(vec![("d", doubles(&[NA_REAL, f64::NAN, 1.0, -1.0]))]);
    for descending in [false, true] {
        let order = Rows::Order(vec![SortKey {
            expr: column("d"),
            descending,
        }]);
        let mut sorted = run_table(&mut na_first, query(order, Select::All));
        let numbers = if descending { [1.0, -1.0] } else { [-1.0, 1.0] };
        assert_eq!(
            read(&mut sorted, "d"),
            doubles(&[numbers[0], numbers[1], NA_REAL, f64::NAN])
        );
    }

    let mut without_na = frame(vec![("d", doubles(&[1.0, f64::NAN, -1.0]))]);
    let select = Select::Columns(vec![
        named("mx", aggregate(Aggregate::Max, column("d"))),
        named("mn", aggregate(Aggregate::Min, column("d"))),
    ]);
    let mut extremes = run_table(&mut without_na, query(Rows::All, select));
    assert!(
        matches!(get(&mut extremes, "mx"), RVector::Double(values) if values[0].is_nan() && !is_na_real(values[0]))
    );
    assert!(
        matches!(get(&mut extremes, "mn"), RVector::Double(values) if values[0].is_nan() && !is_na_real(values[0]))
    );
}

#[test]
fn an_integer_sum_that_overflows_becomes_double() {
    let mut x = frame(vec![
        ("g", ints(&[1, 1, 2])),
        ("v", ints(&[2_000_000_000, 2_000_000_000, 1])),
    ]);
    let by_group = Query {
        select: Select::Columns(vec![named("s", aggregate(Aggregate::Sum, column("v")))]),
        by: vec![named("g", column("g"))],
        ..Query::default()
    };
    let mut result = run_table(&mut x, by_group);
    assert_eq!(read(&mut result, "s"), doubles(&[4e9, 1.0]));

    let small = Rows::Filter(binary(BinaryOp::Equal, column("g"), Expr::Integer(2)));
    let select = Select::Columns(vec![named("s", aggregate(Aggregate::Sum, column("v")))]);
    let mut result = run_table(&mut x, query(small, select));
    assert_eq!(
        read(&mut result, "s"),
        ints(&[1]),
        "a sum that fits stays integer"
    );

    let nested = Select::Columns(vec![named(
        "s",
        binary(
            BinaryOp::Subtract,
            aggregate(Aggregate::Sum, column("v")),
            Expr::Integer(1),
        ),
    )]);
    let mut result = run_table(&mut x, query(Rows::All, nested));
    assert_eq!(
        read(&mut result, "s"),
        doubles(&[4e9 + 1.0 - 1.0]),
        "a nested sum that overflows is a double too"
    );

    let mut updated = x.fork();
    run(
        &mut updated,
        Query {
            select: Select::Assign(vec![set("s", aggregate(Aggregate::Sum, column("v")))]),
            by: vec![named("g", column("g"))],
            ..Query::default()
        },
    );
    assert_eq!(
        read(&mut updated, "s"),
        doubles(&[4e9, 4e9, 1.0]),
        "a new column holding a grouped sum that overflows is a double"
    );
}

/// R's integer `sum` returns `NA` as soon as it meets one without `na.rm`, so a group holding an `NA`
/// never overflows, and only the groups that really overflow make the result a double.
#[test]
fn an_na_group_sum_neither_overflows_nor_loses_its_na() {
    let plus_one = || Query {
        select: Select::Columns(vec![named(
            "s",
            binary(
                BinaryOp::Add,
                aggregate(Aggregate::Sum, column("v")),
                Expr::Integer(1),
            ),
        )]),
        by: vec![named("g", column("g"))],
        ..Query::default()
    };
    let cases = [
        (
            vec![1, 1, 2, 3],
            vec![2_000_000_000, 2_000_000_000, 1, NA_INTEGER],
            doubles(&[4e9 + 1.0, 2.0, NA_REAL]),
        ),
        (
            vec![1, 1, 2],
            vec![2_000_000_000, NA_INTEGER, 1],
            ints(&[NA_INTEGER, 2]),
        ),
    ];
    for (g, v, expected) in cases {
        let x = frame(vec![("g", ints(&g)), ("v", ints(&v))]);
        let mut kernel = run_table(&mut x.fork(), plus_one());
        assert_eq!(read(&mut kernel, "s"), expected.clone(), "kernel");
        let mut planned = match execute_with_plans_only(&mut x.fork(), plus_one())
            .map(|executed| executed.output)
        {
            Ok(Output::Table(result)) => result,
            other => panic!("expected a table, got {other:?}"),
        };
        assert_eq!(read(&mut planned, "s"), expected, "plan");
    }
}

fn factor(codes: &[i32], levels: &[&str]) -> RVector {
    RVector::Factor {
        codes: codes.to_vec(),
        levels: levels.iter().map(|level| level.to_string()).collect(),
    }
}

#[test]
fn a_keyed_join_without_on_matches_the_key_of_a_keyed_i() {
    let mut x = frame(vec![
        ("a", ints(&[1, 2, 3])),
        ("v", doubles(&[10.0, 20.0, 30.0])),
    ]);
    x.set_key(&["a"]).unwrap_or_else(|error| panic!("{error}"));
    let mut i = frame(vec![("z", ints(&[3, 1])), ("a", ints(&[1, 2]))]);
    i.set_key(&["a"]).unwrap_or_else(|error| panic!("{error}"));
    let rows = join(&mut i, &[], false, Roll::None);
    let mut result = run_table(&mut x, query(rows, Select::All));
    assert_eq!(names(&result), ["a", "v", "z"]);
    assert_eq!(read(&mut result, "a"), ints(&[1, 2]));
    assert_eq!(read(&mut result, "v"), doubles(&[10.0, 20.0]));
    assert_eq!(read(&mut result, "z"), ints(&[3, 1]));
}

#[test]
fn na_rm_drops_nan_and_an_emptied_mean_is_nan() {
    let mut x = frame(vec![
        ("x", doubles(&[1.0, f64::NAN, 3.0, NA_REAL])),
        ("g", ints(&[1, 1, 2, 2])),
    ]);
    let removed = |function| Expr::Aggregate {
        function,
        arg: Box::new(column("x")),
        na_rm: true,
    };
    let grouped = Query {
        select: Select::Columns(vec![
            named("s", removed(Aggregate::Sum)),
            named("m", removed(Aggregate::Mean)),
            named("mx", removed(Aggregate::Max)),
            named("md", removed(Aggregate::Median)),
        ]),
        by: vec![named("g", column("g"))],
        ..Query::default()
    };
    let mut result = run_table(&mut x, grouped);
    for name in ["s", "m", "mx", "md"] {
        assert_eq!(read(&mut result, name), doubles(&[1.0, 3.0]), "{name}");
    }

    let mut empty = frame(vec![("x", doubles(&[NA_REAL, f64::NAN]))]);
    let select = Select::Columns(vec![named("m", removed(Aggregate::Mean))]);
    let mut result = run_table(&mut empty, query(Rows::All, select));
    assert!(
        matches!(get(&mut result, "m"), RVector::Double(values) if values[0].is_nan() && !is_na_real(values[0])),
        "data.table gives NaN, not NA"
    );
}

#[test]
fn max_and_min_of_logicals_are_integers() {
    let mut x = frame(vec![
        ("b", RVector::Logical(vec![1, 0, NA_INTEGER])),
        ("g", ints(&[1, 1, 2])),
    ]);
    let grouped = Query {
        select: Select::Columns(vec![
            named("mx", aggregate(Aggregate::Max, column("b"))),
            named("mn", aggregate(Aggregate::Min, column("b"))),
        ]),
        by: vec![named("g", column("g"))],
        ..Query::default()
    };
    assert_eq!(
        result_type(&x.schema(), x.key(), &grouped).ok(),
        Some(ResultType::Table(Schema::new([
            ("g", ColumnType::Integer),
            ("mx", ColumnType::Integer),
            ("mn", ColumnType::Integer),
        ])))
    );
    let mut result = run_table(&mut x, grouped);
    assert_eq!(read(&mut result, "mx"), ints(&[1, NA_INTEGER]));
    assert_eq!(read(&mut result, "mn"), ints(&[0, NA_INTEGER]));
}

#[test]
fn assigning_into_an_existing_column_keeps_its_type_unless_the_value_replaces_it() {
    let mut x = frame(vec![
        ("i", ints(&[1, 2])),
        ("d", doubles(&[1.5, 2.5])),
        ("f", factor(&[1, 2], &["a", "b"])),
        ("h", factor(&[2, 1], &["q", "r"])),
        ("g", ints(&[1, 2])),
    ]);
    let second = || Rows::Filter(binary(BinaryOp::Greater, column("g"), Expr::Integer(1)));
    run(
        &mut x,
        query(second(), Select::Assign(vec![set("i", Expr::Double(1.5))])),
    );
    assert_eq!(
        read(&mut x, "i"),
        ints(&[1, 1]),
        "a subset truncates into the integer column"
    );
    run(
        &mut x,
        query(
            second(),
            Select::Assign(vec![set("f", Expr::Character("z".into()))]),
        ),
    );
    assert_eq!(
        read(&mut x, "f"),
        factor(&[1, 3], &["a", "b", "z"]),
        "a new label adds a level"
    );
    run(
        &mut x,
        query(Rows::All, Select::Assign(vec![set("d", Expr::Integer(1))])),
    );
    assert_eq!(
        read(&mut x, "d"),
        doubles(&[1.0, 1.0]),
        "one value coerces to the column"
    );
    run(
        &mut x,
        query(Rows::All, Select::Assign(vec![set("g", column("d"))])),
    );
    assert_eq!(
        read(&mut x, "g"),
        doubles(&[1.0, 1.0]),
        "a whole column replaces the type"
    );
    run(
        &mut x,
        query(Rows::All, Select::Assign(vec![set("k", column("h"))])),
    );
    assert_eq!(
        read(&mut x, "k"),
        factor(&[2, 1], &["q", "r"]),
        "a factor stays a factor"
    );
}

#[test]
fn a_failing_update_leaves_the_table_unchanged() {
    let mut x = frame(vec![("a", ints(&[1, 2]))]);
    let update = Select::Assign(vec![
        set("a", Expr::Integer(9)),
        (PlSmallStr::from("missing"), None),
    ]);
    assert!(execute(&mut x, query(Rows::All, update)).is_err());
    assert_eq!(read(&mut x, "a"), ints(&[1, 2]));
}

/// A random table for the differential fuzz: grouping columns of every coded type (an integer
/// that is sometimes wide enough to force the hashed layout, a factor and a logical), and value
/// columns with `NA`, `NaN` and integers large enough to overflow a sum.
fn random_table(rng: &mut SplitMix64, rows: usize) -> Table {
    let key_range = if rng.chance(1, 3) {
        3_000_000
    } else {
        1 + rng.below(20)
    };
    let big = rng.chance(1, 5);
    let maybe_na =
        |rng: &mut SplitMix64, value: i32| if rng.chance(1, 12) { NA_INTEGER } else { value };
    let g1: Vec<i32> = (0..rows)
        .map(|_| {
            let value = rng.below(key_range) as i32 - 2;
            maybe_na(rng, value)
        })
        .collect();
    let g2: Vec<i32> = (0..rows)
        .map(|_| {
            let value = 1 + rng.below(4) as i32;
            maybe_na(rng, value)
        })
        .collect();
    let g3: Vec<i32> = (0..rows)
        .map(|_| {
            let value = rng.below(2) as i32;
            maybe_na(rng, value)
        })
        .collect();
    let v: Vec<i32> = (0..rows)
        .map(|_| {
            let value = if big {
                2_000_000_000 - rng.below(1000) as i32
            } else {
                rng.below(200) as i32 - 100
            };
            maybe_na(rng, value)
        })
        .collect();
    let w: Vec<f64> = (0..rows)
        .map(|_| match rng.below(14) {
            0 => NA_REAL,
            1 => f64::NAN,
            _ => rng.below(4000) as f64 / 16.0 - 50.0,
        })
        .collect();
    let z: Vec<i32> = (0..rows)
        .map(|_| {
            let value = rng.below(2) as i32;
            maybe_na(rng, value)
        })
        .collect();
    frame(vec![
        ("g1", ints(&g1)),
        ("g2", factor(&g2, &["d", "a", "c", "b"])),
        ("g3", RVector::Logical(g3)),
        ("v", ints(&v)),
        ("w", doubles(&w)),
        ("z", RVector::Logical(z)),
    ])
}

/// `table` with a character column `g4` that has few or many distinct strings, some of them too
/// long for a string view to hold inline.
fn with_string_key(rng: &mut SplitMix64, mut table: Table) -> Table {
    let rows = table.height();
    let distinct = if rng.chance(1, 4) {
        5_000
    } else {
        1 + rng.below(6)
    };
    let values: Vec<Option<String>> = (0..rows)
        .map(|_| {
            // Reversed digits make the strings' order differ from their order of appearance.
            (!rng.chance(1, 10)).then(|| {
                let number = rng.below(distinct);
                let digits: String = number.to_string().chars().rev().collect();
                match number % 3 {
                    0 => format!("a string of {digits}"),
                    _ => format!("k{digits}"),
                }
            })
        })
        .collect();
    let values = RVector::Character(values);
    table
        .set_column(
            to_series(PlSmallStr::from("g4"), values)
                .expect("strings convert")
                .into_column(),
        )
        .expect("the column has the table's height");
    table
}

/// A table to join [`random_table`] to: its keys overlap that table's, and its factor has the
/// levels in another order plus one that table lacks.
fn random_lookup(rng: &mut SplitMix64, rows: usize) -> Table {
    let maybe_na =
        |rng: &mut SplitMix64, value: i32| if rng.chance(1, 10) { NA_INTEGER } else { value };
    let g1: Vec<i32> = (0..rows)
        .map(|_| {
            let value = rng.below(30) as i32 - 4;
            maybe_na(rng, value)
        })
        .collect();
    let g2: Vec<i32> = (0..rows)
        .map(|_| {
            let value = 1 + rng.below(5) as i32;
            maybe_na(rng, value)
        })
        .collect();
    let g3: Vec<i32> = (0..rows)
        .map(|_| {
            let value = rng.below(2) as i32;
            maybe_na(rng, value)
        })
        .collect();
    let q: Vec<f64> = (0..rows).map(|_| rng.below(1000) as f64 / 8.0).collect();
    let v: Vec<i32> = (0..rows).map(|_| rng.below(100) as i32).collect();
    frame(vec![
        ("g1", ints(&g1)),
        ("g2", factor(&g2, &["b", "e", "a", "d", "c"])),
        ("g3", RVector::Logical(g3)),
        ("q", doubles(&q)),
        ("v", ints(&v)),
    ])
}

/// Prices keyed on `(g, t)`, with `t` strictly increasing within each `g`, and trades to roll
/// onto them.
/// Prices keyed on `(g, t)` and trades to roll onto them. The time is an integer or a double, and
/// sometimes repeats within a group, which the rolling kernel leaves to the plan.
fn random_series(rng: &mut SplitMix64, rows: usize) -> (Table, Table) {
    let groups = 1 + rng.below(6) as i32;
    let repeats = rng.chance(1, 4);
    let doubled = rng.chance(1, 3);
    let column_of = |values: Vec<i32>| {
        if doubled {
            doubles(
                &values
                    .iter()
                    .map(|value| f64::from(*value) / 2.0)
                    .collect::<Vec<_>>(),
            )
        } else {
            ints(&values)
        }
    };
    let mut g = Vec::with_capacity(rows);
    let mut t = Vec::with_capacity(rows);
    let mut price = Vec::with_capacity(rows);
    for row in 0..rows {
        g.push(1 + rng.below(groups as usize) as i32);
        let step = if repeats { row / 2 } else { row };
        t.push(step as i32 * 3 + rng.below(3) as i32);
        price.push(rng.below(500) as f64 / 4.0);
    }
    let mut prices = frame(vec![
        ("g", ints(&g)),
        ("t", column_of(t)),
        ("price", doubles(&price)),
    ]);
    prices
        .set_key(&["g", "t"])
        .unwrap_or_else(|error| panic!("cannot key the prices: {error}"));
    let trades_rows = 1 + rng.below(rows.min(5_000));
    let span = rows as u64 * 3 + 20;
    let trade_g: Vec<i32> = (0..trades_rows)
        .map(|_| rng.below(groups as usize + 1) as i32)
        .collect();
    let trade_t: Vec<i32> = (0..trades_rows)
        .map(|_| rng.below(span as usize) as i32 - 10)
        .collect();
    let qty: Vec<i32> = (0..trades_rows).map(|_| rng.below(100) as i32).collect();
    let trades = frame(vec![
        ("g", ints(&trade_g)),
        ("t", column_of(trade_t)),
        ("qty", ints(&qty)),
    ]);
    (prices, trades)
}

fn random_aggregate(rng: &mut SplitMix64) -> Expr {
    if rng.chance(1, 8) {
        return Expr::Count;
    }
    let functions = [
        Aggregate::Sum,
        Aggregate::Mean,
        Aggregate::Min,
        Aggregate::Max,
        Aggregate::First,
        Aggregate::Last,
        Aggregate::Length,
        Aggregate::Median,
        Aggregate::Sd,
        Aggregate::Var,
        Aggregate::Count,
        Aggregate::NUnique,
    ];
    let arg = |rng: &mut SplitMix64| match rng.below(5) {
        0 => column("v"),
        1 => column("w"),
        2 => column("z"),
        3 => Expr::Integer(rng.below(9) as i32 - 4),
        _ => binary(BinaryOp::Multiply, column("v"), Expr::Integer(2)),
    };
    if rng.chance(1, 10) {
        let x = arg(rng);
        return Expr::Correlation(Box::new(x), Box::new(arg(rng)));
    }
    Expr::Aggregate {
        function: functions[rng.below(functions.len())],
        arg: Box::new(arg(rng)),
        na_rm: rng.chance(1, 2),
    }
}

fn random_row_wise(rng: &mut SplitMix64, depth: usize) -> Expr {
    if depth == 0 || rng.chance(1, 3) {
        return match rng.below(7) {
            0 => column("v"),
            1 => column("w"),
            2 => column("z"),
            3 => column("g1"),
            4 => Expr::Integer(rng.below(7) as i32 - 3),
            5 => Expr::Double(rng.below(9) as f64 / 2.0 - 2.0),
            _ => Expr::Na(ColumnType::Integer),
        };
    }
    let ops = [
        BinaryOp::Add,
        BinaryOp::Subtract,
        BinaryOp::Multiply,
        BinaryOp::Divide,
        BinaryOp::Power,
        BinaryOp::IntegerDivide,
        BinaryOp::Modulo,
        BinaryOp::Less,
        BinaryOp::Equal,
        BinaryOp::GreaterEqual,
        BinaryOp::And,
        BinaryOp::Or,
    ];
    match rng.below(8) {
        0 => Expr::Unary(UnaryOp::Not, Box::new(random_row_wise(rng, depth - 1))),
        1 => Expr::Unary(UnaryOp::IsNa, Box::new(random_row_wise(rng, depth - 1))),
        2 => Expr::Unary(UnaryOp::Negate, Box::new(random_row_wise(rng, depth - 1))),
        3 => Expr::IfElse(
            Box::new(binary(
                BinaryOp::Greater,
                random_row_wise(rng, depth - 1),
                Expr::Integer(0),
            )),
            Box::new(random_row_wise(rng, depth - 1)),
            Box::new(random_row_wise(rng, depth - 1)),
        ),
        _ => binary(
            ops[rng.below(ops.len())],
            random_row_wise(rng, depth - 1),
            random_row_wise(rng, depth - 1),
        ),
    }
}

/// Two results agree when they have the same columns and values, doubles up to rounding, since
/// the kernels may add a group's values in a different order.
fn assert_same_output(
    kernel: Result<Executed, table::Error>,
    plan: Result<Executed, table::Error>,
    what: &str,
) {
    let (kernel, plan) = match (kernel, plan) {
        (Ok(kernel), Ok(plan)) => {
            assert_eq!(kernel.warnings, plan.warnings, "{what}: warnings");
            (kernel.output, plan.output)
        }
        (Err(_), Err(_)) => return,
        (kernel, plan) => panic!("{what}: one path failed: kernel {kernel:?}, plan {plan:?}"),
    };
    match (kernel, plan) {
        (Output::Table(mut kernel), Output::Table(mut plan)) => {
            assert_eq!(names(&kernel), names(&plan), "{what}: column names");
            assert_eq!(kernel.height(), plan.height(), "{what}: rows");
            for name in names(&plan) {
                assert_same_vector(
                    get(&mut kernel, &name),
                    get(&mut plan, &name),
                    &format!("{what}, column {name}"),
                );
            }
        }
        (Output::Updated, Output::Updated) => {}
        (kernel, plan) => panic!("{what}: different outputs: {kernel:?} and {plan:?}"),
    }
}

fn assert_same_vector(kernel: RVector, plan: RVector, what: &str) {
    match (&kernel, &plan) {
        (RVector::Double(left), RVector::Double(right))
        | (RVector::Date(left), RVector::Date(right)) => {
            assert_eq!(left.len(), right.len(), "{what}: length");
            for (row, (left, right)) in left.iter().zip(right).enumerate() {
                let same = if is_na_real(*left) || is_na_real(*right) {
                    is_na_real(*left) && is_na_real(*right)
                } else if left.is_nan() || right.is_nan() {
                    left.is_nan() && right.is_nan()
                } else {
                    // The two sides add in different orders, and `var`, `sd` and `cor` use
                    // different stable algorithms (Welford against two passes), which part ways
                    // in the last digits when the spread is small next to the mean.
                    left == right || (left - right).abs() <= 1e-6 * left.abs().max(right.abs())
                };
                assert!(same, "{what}, row {row}: kernel {left} and plan {right}");
            }
        }
        _ => assert_eq!(kernel, plan, "{what}"),
    }
}

/// The kernels and the Polars plans give the same answer on random grouped queries and
/// updates, at sizes that exercise the serial, parallel, dense and hashed paths.
#[test]
fn fuzz_kernels_agree_with_the_polars_plans() {
    for_each_seed(60, |seed| {
        let mut rng = SplitMix64(seed);
        let rows = if seed % 10 == 9 {
            70_000 + rng.below(70_000)
        } else {
            1 + rng.below(400)
        };
        let table = random_table(&mut rng, rows);
        let table = with_string_key(&mut rng, table);
        let keys = ["g1", "g2", "g3", "g4"];
        let mut by = Vec::new();
        for key in keys {
            if rng.chance(1, 2) {
                by.push(named(key, column(key)));
            }
        }
        // One query in four without `by`, which aggregates the whole table as one group.
        if by.is_empty() && rng.chance(3, 4) {
            by.push(named("g1", column("g1")));
        }
        if rng.chance(1, 2) {
            by.reverse();
        }
        let keyed = rng.chance(1, 3);
        let mut columns = Vec::new();
        for index in 0..1 + rng.below(3) {
            let first = random_aggregate(&mut rng);
            let expr = match rng.below(4) {
                0 => binary(BinaryOp::Subtract, first, random_aggregate(&mut rng)),
                1 => binary(BinaryOp::Add, first, Expr::Integer(1)),
                _ => first,
            };
            columns.push(named(&format!("a{index}"), expr));
        }
        let selected = match rng.below(4) {
            0 => Rows::Filter(binary(
                BinaryOp::Less,
                column("v"),
                Expr::Integer(rng.below(50) as i32),
            )),
            1 => Rows::Order(vec![SortKey {
                expr: column("g1"),
                descending: rng.chance(1, 2),
            }]),
            _ => Rows::All,
        };
        let grouped = Query {
            rows: selected,
            select: Select::Columns(columns),
            by: by.clone(),
            keyed,
        };
        let what = format!("seed {seed}: {grouped:?}");
        assert_same_output(
            execute(&mut table.fork(), grouped.clone()),
            execute_with_plans_only(&mut table.fork(), grouped),
            &what,
        );

        let top = Query {
            rows: Rows::Order(vec![SortKey {
                expr: column("v"),
                descending: rng.chance(1, 2),
            }]),
            select: Select::Columns(vec![named(
                "top",
                Expr::Head(Box::new(column("w")), 1 + rng.below(3)),
            )]),
            by,
            keyed,
        };
        let what = format!("seed {seed}: {top:?}");
        assert_same_output(
            execute(&mut table.fork(), top.clone()),
            execute_with_plans_only(&mut table.fork(), top),
            &what,
        );

        let target = ["v", "w", "z", "new"][rng.below(4)];
        let rows_selected = if rng.chance(1, 3) {
            Rows::All
        } else {
            Rows::Filter(match rng.below(3) {
                0 => binary(BinaryOp::Equal, column("g2"), Expr::Character("a".into())),
                1 => binary(
                    BinaryOp::Less,
                    column("v"),
                    Expr::Integer(rng.below(50) as i32),
                ),
                _ => random_row_wise(&mut rng, 2),
            })
        };
        let update = Query {
            rows: rows_selected,
            select: Select::Assign(vec![set(target, random_row_wise(&mut rng, 3))]),
            ..Query::default()
        };
        // A big table joined on a key with few values multiplies its rows, so the lookup stays
        // small when the table is big.
        let lookup_rows = if seed % 10 == 9 {
            1 + rng.below(8)
        } else {
            1 + rng.below(60)
        };
        let other = random_lookup(&mut rng, lookup_rows);
        let mut on = Vec::new();
        for key in ["g1", "g2", "g3"] {
            if rng.chance(1, 2) {
                on.push(On::equal(key, key));
            }
        }
        if on.is_empty() {
            on.push(On::equal("g2", "g2"));
        }
        let (subject, other) = if rng.chance(1, 4) {
            (other, table.fork())
        } else {
            (table.fork(), other)
        };
        let joined = Query {
            rows: Rows::Join(Join {
                other,
                on,
                drop_unmatched: rng.chance(1, 2),
                roll: Roll::None,
                mult: [Mult::All, Mult::First, Mult::Last][rng.below(3)],
                each_i: false,
            }),
            ..Query::default()
        };
        let what = format!("seed {seed}: {joined:?}");
        assert_same_output(
            execute(&mut subject.fork(), joined.clone()),
            execute_with_plans_only(&mut subject.fork(), joined),
            &what,
        );

        let (prices, trades) = random_series(&mut rng, rows);
        let rolled = Query {
            rows: Rows::Join(Join {
                other: trades,
                on: vec![On::equal("g", "g"), On::equal("t", "t")],
                drop_unmatched: rng.chance(1, 3),
                roll: match rng.below(4) {
                    0 => Roll::Forward(None),
                    1 => Roll::Backward(Some(rng.below(20) as f64)),
                    2 => Roll::Forward(Some(-(rng.below(20) as f64))),
                    _ => Roll::Backward(None),
                },
                mult: Mult::All,
                each_i: false,
            }),
            ..Query::default()
        };
        let what = format!("seed {seed}: {rolled:?}");
        assert_same_output(
            execute(&mut prices.fork(), rolled.clone()),
            execute_with_plans_only(&mut prices.fork(), rolled),
            &what,
        );

        let (mut kernel, mut plan) = (table.fork(), table.fork());
        let what = format!("seed {seed}: {update:?}");
        assert_same_output(
            execute(&mut kernel, update.clone()),
            execute_with_plans_only(&mut plan, update),
            &what,
        );
        assert_eq!(
            names(&kernel),
            names(&plan),
            "{what}: columns after the update"
        );
        for name in names(&plan) {
            assert_same_vector(
                get(&mut kernel, &name),
                get(&mut plan, &name),
                &format!("{what}, column {name}"),
            );
        }
    });
}

/// A constant is one value however many rows the query has: `sum(5)` is 5 and `var(5)` is `NA`.
#[test]
fn an_aggregate_of_a_constant_sees_one_value() {
    let five = || Box::new(Expr::Integer(5));
    let of_five = |function| aggregate(function, Expr::Integer(5));
    let less = binary(BinaryOp::Less, column("x"), Expr::Integer(3));
    let order = SortKey {
        expr: column("x"),
        descending: true,
    };
    for rows in [Rows::All, Rows::Filter(less), Rows::Order(vec![order])] {
        for by in [vec![], vec![named("x", column("x"))]] {
            for execute in [execute, execute_with_plans_only] {
                let query = Query {
                    rows: rows.clone(),
                    select: Select::Columns(vec![
                        named("sum", of_five(Aggregate::Sum)),
                        named("count", of_five(Aggregate::Count)),
                        named("length", of_five(Aggregate::Length)),
                        named("median", of_five(Aggregate::Median)),
                        named("var", of_five(Aggregate::Var)),
                        named("cor", Expr::Correlation(five(), five())),
                    ]),
                    by: by.clone(),
                    ..Query::default()
                };
                let what = format!("{query:?}");
                let mut table = frame(vec![("x", ints(&[1, 2, 3, 4, 5]))]);
                let Output::Table(mut result) =
                    execute(&mut table, query).expect("the query runs").output
                else {
                    panic!("the query gives a table");
                };
                for (name, value) in [("sum", 5), ("count", 1), ("length", 1)] {
                    let values = vec![value; result.height()];
                    assert_eq!(get(&mut result, name), ints(&values), "{name} in {what}");
                }
                let height = result.height();
                assert_same_vector(
                    get(&mut result, "median"),
                    doubles(&vec![5.0; height]),
                    &what,
                );
                for name in ["var", "cor"] {
                    assert_same_vector(
                        get(&mut result, name),
                        doubles(&vec![NA_REAL; height]),
                        &what,
                    );
                }
            }
        }
    }
}

/// Selecting nothing but a choice between two literals keeps the rows in the order the query
/// gives them.
#[test]
fn an_ordered_choice_between_literals_stays_ordered() {
    let choice = Expr::IfElse(
        Box::new(binary(BinaryOp::Greater, column("x"), Expr::Integer(3))),
        Box::new(Expr::Integer(1)),
        Box::new(Expr::Integer(0)),
    );
    let query = Query {
        rows: Rows::Order(vec![SortKey {
            expr: column("x"),
            descending: true,
        }]),
        select: Select::Columns(vec![named("large", choice)]),
        ..Query::default()
    };
    let mut table = frame(vec![("x", ints(&[1, 2, 3, 4, 5]))]);
    for execute in [execute, execute_with_plans_only] {
        let Output::Table(mut ordered) = execute(&mut table, query.clone())
            .expect("the query runs")
            .output
        else {
            panic!("the query gives a table");
        };
        assert_eq!(get(&mut ordered, "large"), ints(&[1, 1, 0, 0, 0]));
    }
}

/// A pivot of no rows is a table of no rows, whatever the type of its index.
#[test]
fn a_table_of_no_rows_pivots_to_no_rows() {
    let time = RVector::Datetime {
        seconds: vec![],
        zone: None,
    };
    for index in [time, ints(&[]), doubles(&[]), strings(&[])] {
        let empty = frame(vec![("t", index), ("k", strings(&[])), ("v", doubles(&[]))]);
        let cast = ops::dcast(&empty, &["t"], "k", "v", Some(Aggregate::Sum))
            .unwrap_or_else(|error| panic!("{error}"));
        let cast = output_table(cast);
        assert_eq!((cast.height(), names(&cast)), (0, vec!["t".to_owned()]));
    }
}

/// A sample of a large table that finds few distinct keys may miss a rare one.
#[test]
fn a_rare_key_among_few_is_a_group_of_its_own() {
    const RARE: usize = 123_456;
    let keys = (0..200_000).map(|row| {
        Some(if row == RARE {
            "rare"
        } else {
            ["a", "b"][row % 2]
        })
    });
    for rare in [true, false] {
        let keys = keys
            .clone()
            .map(|key| key.filter(|key| rare || *key != "rare"));
        let mut table = frame(vec![(
            "key",
            RVector::Character(keys.map(|key| key.map(str::to_owned)).collect()),
        )]);
        let query = Query {
            select: Select::Columns(vec![named("n", Expr::Count)]),
            by: vec![named("key", column("key"))],
            ..Query::default()
        };
        let mut grouped = run_table(&mut table, query);
        let last = if rare { "rare" } else { "NA" };
        assert_eq!(get(&mut grouped, "key"), strings(&["a", "b", last]));
        assert_eq!(get(&mut grouped, "n"), ints(&[99_999, 100_000, 1]));
    }
}

/// Joins on keys of every type give the rows a nested loop over both tables finds: each row of `i`
/// in turn, with its matches in `x`'s order. Keys match by value: a factor by its label, also
/// against a string, an integer against the double that equals it, and `NA` and `NaN` each only
/// themselves.
#[test]
fn fuzz_joins_against_a_reference() {
    const NAMES: [&str; 7] = [
        "integer", "double", "string", "factor", "date", "time", "logical",
    ];
    let random_side = |rng: &mut SplitMix64, rows: usize| {
        let labels = ["", "a", "b", "a label past twelve bytes", "\u{e9}"];
        let integers: Vec<i32> = (0..rows)
            .map(|_| match rng.below(8) {
                0 => NA_INTEGER,
                1 => 2_000_000_000,
                _ => rng.below(5) as i32 - 2,
            })
            .collect();
        let numbers: Vec<f64> = (0..rows)
            .map(|_| match rng.below(10) {
                0 => NA_REAL,
                1 => f64::NAN,
                2 => -0.0,
                3 => 1e300,
                _ => rng.below(8) as f64 / 2.0 - 2.0,
            })
            .collect();
        let strings = (0..rows)
            .map(|_| (!rng.chance(1, 8)).then(|| labels[rng.below(labels.len())].to_owned()))
            .collect();
        let codes: Vec<i32> = (0..rows)
            .map(|_| match rng.below(8) {
                0 => NA_INTEGER,
                _ => 1 + rng.below(3) as i32,
            })
            .collect();
        let shift = rng.below(3);
        let days = (0..rows)
            .map(|_| match rng.below(8) {
                0 => NA_REAL,
                _ => rng.below(5) as f64,
            })
            .collect();
        let times = (0..rows)
            .map(|_| match rng.below(8) {
                0 => NA_REAL,
                _ => rng.below(5) as f64 * 0.25 - 0.5,
            })
            .collect();
        let logicals = (0..rows)
            .map(|_| [0, 1, NA_INTEGER][rng.below(3)])
            .collect();
        let columns = [
            ints(&integers),
            doubles(&numbers),
            RVector::Character(strings),
            factor(&codes, &labels[shift..shift + 3]),
            RVector::Date(days),
            RVector::Datetime {
                seconds: times,
                zone: None,
            },
            RVector::Logical(logicals),
        ];
        let mut named: Vec<(&str, RVector)> = NAMES.into_iter().zip(columns).collect();
        let row_numbers: Vec<i32> = (0..rows as i32).collect();
        named.push(("row", ints(&row_numbers)));
        named
    };
    // A key value as text, so that values of two types compare.
    let texts = |vector: &RVector| -> Vec<String> {
        let number = |value: f64| match value {
            value if is_na_real(value) => "NA".to_owned(),
            value if value.is_nan() => "NaN".to_owned(),
            value => format!("{}", value + 0.0),
        };
        let label =
            |value: Option<&String>| value.map_or("NA".to_owned(), |text| format!("{text:?}"));
        match vector {
            RVector::Integer(values) | RVector::Logical(values) => values
                .iter()
                .map(|value| match *value {
                    NA_INTEGER => "NA".to_owned(),
                    value => number(f64::from(value)),
                })
                .collect(),
            RVector::Double(values)
            | RVector::Date(values)
            | RVector::Datetime {
                seconds: values, ..
            } => values.iter().map(|value| number(*value)).collect(),
            RVector::Character(values) => {
                values.iter().map(|value| label(value.as_ref())).collect()
            }
            RVector::Factor { codes, levels } => codes
                .iter()
                .map(|code| label(usize::try_from(*code).ok().map(|code| &levels[code - 1])))
                .collect(),
        }
    };
    for_each_seed(400, |seed| {
        let mut rng = SplitMix64(seed);
        let (x_rows, i_rows) = match seed % 100 {
            99 => (70_000, 1 + rng.below(20)),
            _ => (rng.below(40), rng.below(40)),
        };
        let x = random_side(&mut rng, x_rows);
        let i = random_side(&mut rng, i_rows);
        let pairs: Vec<(usize, usize)> = (0..1 + rng.below(3))
            .map(|_| match rng.below(11) {
                0 => (0, 1),
                1 => (1, 0),
                2 => (2, 3),
                3 => (3, 2),
                same => (same - 4, same - 4),
            })
            .collect();
        let x_texts: Vec<Vec<String>> = pairs.iter().map(|(key, _)| texts(&x[*key].1)).collect();
        let i_texts: Vec<Vec<String>> = pairs.iter().map(|(_, key)| texts(&i[*key].1)).collect();
        let drop_unmatched = rng.chance(1, 2);
        let mult = [Mult::All, Mult::First, Mult::Last][rng.below(3)];
        let mut expected: Vec<(i32, i32)> = Vec::new();
        for i_row in 0..i_rows {
            let matches: Vec<i32> = (0..x_rows)
                .filter(|x_row| {
                    let mut keys = x_texts.iter().zip(&i_texts);
                    keys.all(|(x, i)| x[*x_row] == i[i_row])
                })
                .map(|x_row| x_row as i32)
                .collect();
            let kept = match mult {
                Mult::All => &matches[..],
                Mult::First => &matches[..matches.len().min(1)],
                Mult::Last => &matches[matches.len().saturating_sub(1)..],
            };
            expected.extend(kept.iter().map(|x_row| (*x_row, i_row as i32)));
            if kept.is_empty() && !drop_unmatched {
                expected.push((NA_INTEGER, i_row as i32));
            }
        }
        let on: Vec<On> = pairs
            .iter()
            .map(|(x, i)| On::equal(NAMES[*x], NAMES[*i]))
            .collect();
        let what = format!("seed {seed}: {on:?}, {mult:?}, drop_unmatched {drop_unmatched}");
        let joined = Query {
            rows: Rows::Join(Join {
                other: frame(i),
                on,
                drop_unmatched,
                roll: Roll::None,
                mult,
                each_i: false,
            }),
            ..Query::default()
        };
        let output =
            execute(&mut frame(x), joined).unwrap_or_else(|error| panic!("{what}: {error}"));
        let Output::Table(mut joined) = output.output else {
            panic!("{what}: a join gives a table");
        };
        let (x_found, i_found): (Vec<i32>, Vec<i32>) = expected.into_iter().unzip();
        assert_eq!(get(&mut joined, "row"), ints(&x_found), "{what}: rows of x");
        assert_eq!(
            get(&mut joined, "i.row"),
            ints(&i_found),
            "{what}: rows of i"
        );
    });
}

#[test]
fn many_distinct_keys_join_and_group() {
    const KEYS: usize = 90_000;
    let rows = 200_000;
    let label = |key: usize| match key % 3 {
        0 => format!("k{key}"),
        _ => format!("a label past twelve bytes {key}"),
    };
    let strings = |keys: std::ops::Range<usize>| {
        RVector::Character(keys.map(|key| Some(label(key % KEYS))).collect())
    };
    let x = [
        ("key", strings(0..rows)),
        ("row", ints(&(0..rows as i32).collect::<Vec<i32>>())),
    ];
    let i = [
        ("key", strings(10..KEYS)),
        ("i_row", ints(&(10..KEYS as i32).collect::<Vec<i32>>())),
    ];
    let joined = Query {
        rows: Rows::Join(Join {
            other: frame(i.to_vec()),
            on: vec![On::equal("key", "key")],
            drop_unmatched: false,
            roll: Roll::None,
            mult: Mult::All,
            each_i: false,
        }),
        ..Query::default()
    };
    let mut joined = run_table(&mut frame(x.to_vec()), joined);
    let expected: Vec<i32> = (10..KEYS)
        .flat_map(|key| (key..rows).step_by(KEYS))
        .map(|row| row as i32)
        .collect();
    assert_eq!(get(&mut joined, "row"), ints(&expected));

    let grouped = Query {
        select: Select::Columns(vec![named(
            "first",
            aggregate(Aggregate::Min, column("row")),
        )]),
        by: vec![named("key", column("key"))],
        ..Query::default()
    };
    let mut grouped = run_table(&mut frame(x.to_vec()), grouped);
    assert_eq!(get(&mut grouped, "key"), strings(0..KEYS));
    assert_eq!(
        get(&mut grouped, "first"),
        ints(&(0..KEYS as i32).collect::<Vec<i32>>())
    );
}

/// A comparison of a character, date or factor column with a literal or another column.
fn random_comparison(rng: &mut SplitMix64) -> Expr {
    let ops = [
        BinaryOp::Equal,
        BinaryOp::NotEqual,
        BinaryOp::Less,
        BinaryOp::LessEqual,
        BinaryOp::Greater,
        BinaryOp::GreaterEqual,
    ];
    let labels = [
        "",
        "k1",
        "k3",
        "a string of 0",
        "a string of 00",
        "\u{e9}",
        "z",
    ];
    let label = Expr::Character(labels[rng.below(labels.len())].into());
    let (left, right) = match rng.below(6) {
        0 => (column("g4"), column("other")),
        1 => (column("day"), Expr::Date(rng.below(12) as i32 - 3)),
        2 => (column("day"), column("day")),
        3 => (column("g2"), Expr::Character("a".into())),
        _ => (column("g4"), label),
    };
    let op = ops[rng.below(ops.len())];
    if rng.chance(1, 3) {
        binary(op, right, left)
    } else {
        binary(op, left, right)
    }
}

/// Filters, orders and positions, alone and in front of selected columns and groups, give the
/// same table through the kernels as through the Polars plans.
#[test]
fn fuzz_row_selection_agrees_with_the_polars_plans() {
    for_each_seed(300, |seed| {
        let mut rng = SplitMix64(seed);
        let rows = if seed % 50 == 49 {
            70_000 + rng.below(70_000)
        } else {
            rng.below(200)
        };
        let table = random_table(&mut rng, rows);
        let mut table = with_string_key(&mut rng, table);
        let strings = ["", "k1", "a string of 0", "a string of 00", "\u{e9}", "z"];
        let other = (0..rows)
            .map(|_| (!rng.chance(1, 8)).then(|| strings[rng.below(strings.len())].to_owned()))
            .collect();
        let days = (0..rows)
            .map(|_| match rng.below(8) {
                0 => NA_REAL,
                _ => rng.below(12) as f64 - 3.0,
            })
            .collect();
        let zeros: Vec<f64> = (0..rows)
            .map(|_| [0.0, -0.0, -1.0, f64::NAN, NA_REAL][rng.below(5)])
            .collect();
        for (name, vector) in [
            ("other", RVector::Character(other)),
            ("day", RVector::Date(days)),
            ("s", RVector::Double(zeros)),
        ] {
            let series = to_series(name.into(), vector).expect("the vector converts");
            table
                .set_column(series.into_column())
                .expect("the column has the table's height");
        }

        let every = ["g1", "g2", "g3", "g4", "v", "w", "z", "other", "day", "s"];
        let condition = |rng: &mut SplitMix64| match rng.below(4) {
            0 => binary(BinaryOp::Less, column("v"), Expr::Integer(20)),
            1 => Expr::Unary(
                UnaryOp::IsNa,
                Box::new(column(every[rng.below(every.len())])),
            ),
            _ => random_comparison(rng),
        };
        let selection = match rng.below(8) {
            0..3 => {
                let left = condition(&mut rng);
                Rows::Filter(match rng.below(4) {
                    0 => binary(BinaryOp::And, left, condition(&mut rng)),
                    1 => binary(BinaryOp::Or, left, condition(&mut rng)),
                    2 => Expr::Unary(UnaryOp::Not, Box::new(left)),
                    _ => left,
                })
            }
            3..6 => Rows::Order(
                (0..1 + rng.below(4))
                    .map(|_| SortKey {
                        expr: if rng.chance(1, 6) {
                            random_row_wise(&mut rng, 1)
                        } else {
                            column(every[rng.below(every.len())])
                        },
                        descending: rng.chance(1, 2),
                    })
                    .collect(),
            ),
            6 => {
                let past_the_end = usize::from(rng.chance(1, 8));
                let length = if rows == 0 { 0 } else { rng.below(2 * rows) };
                Rows::Positions(
                    (0..length)
                        .map(|_| rng.below(rows + past_the_end) as u32)
                        .collect(),
                )
            }
            _ => Rows::All,
        };
        let (select, by) = match rng.below(3) {
            0 => (Select::All, Vec::new()),
            1 => {
                let columns = (0..1 + rng.below(3)).map(|index| {
                    let expr = match rng.below(5) {
                        0 => random_comparison(&mut rng),
                        1 => Expr::Character("constant".into()),
                        // Not a whole random expression: a constant part that occurs twice fails
                        // a debug assertion of the planner.
                        2 => binary(BinaryOp::Divide, column("w"), random_row_wise(&mut rng, 0)),
                        _ => column(every[rng.below(every.len())]),
                    };
                    named(&format!("c{index}"), expr)
                });
                (Select::Columns(columns.collect()), Vec::new())
            }
            _ => {
                let mut keys: Vec<&str> = every.to_vec();
                let by = (0..1 + rng.below(2)).map(|_| {
                    let key = keys.swap_remove(rng.below(keys.len()));
                    named(key, column(key))
                });
                let by = by.collect();
                let columns = vec![named("a", random_aggregate(&mut rng))];
                (Select::Columns(columns), by)
            }
        };
        let query = Query {
            rows: selection,
            select,
            by,
            keyed: rng.chance(1, 2),
        };
        let what = match rows {
            0..=200 => format!("seed {seed}: {query:?}"),
            _ => format!("seed {seed}"),
        };
        let (mut kernel, mut plan) = (table.fork(), table.fork());
        assert_same_output(
            execute(&mut kernel, query.clone()),
            execute_with_plans_only(&mut plan, query),
            &what,
        );
    });
}

/// A loop of filtered updates, each selecting the rows where one column equals a literal, gives
/// the same table through the kernels as through the Polars plans. The first such filter on a
/// column scans it and later ones read the column's row index, so the steps repeat filters on
/// one column, and between them they change that column, sort the table and fork it, each of
/// which must keep a stale index from selecting rows. The large tables select enough rows to
/// write them in parallel.
#[test]
fn fuzz_repeated_equality_updates_agree_with_the_polars_plans() {
    for_each_seed(40, |seed| {
        let mut rng = SplitMix64(seed);
        let large = seed % 8 == 7;
        let rows = if large {
            140_000 + rng.below(70_000)
        } else {
            1 + rng.below(400)
        };
        // A wide range leaves the column without an index, so its filters keep scanning.
        let range = match rng.below(4) {
            0 => 3_000_000,
            1 if !large => 1 + rng.below(40),
            _ => 2,
        };
        let offset = rng.below(9) as i32 - 4;
        let labels = ["d", "a", "c", "b"];
        let maybe_na =
            |rng: &mut SplitMix64, value: i32| if rng.chance(1, 12) { NA_INTEGER } else { value };
        let k: Vec<i32> = (0..rows)
            .map(|_| {
                let value = rng.below(range) as i32 + offset;
                maybe_na(&mut rng, value)
            })
            .collect();
        let f: Vec<i32> = (0..rows)
            .map(|_| {
                let value = 1 + rng.below(if large { 2 } else { labels.len() }) as i32;
                maybe_na(&mut rng, value)
            })
            .collect();
        let v: Vec<i32> = (0..rows)
            .map(|_| {
                let value = rng.below(200) as i32 - 100;
                maybe_na(&mut rng, value)
            })
            .collect();
        let w: Vec<f64> = (0..rows)
            .map(|_| match rng.below(14) {
                0 => NA_REAL,
                1 => f64::NAN,
                _ => rng.below(4000) as f64 / 16.0 - 50.0,
            })
            .collect();
        let z: Vec<i32> = (0..rows)
            .map(|_| {
                let value = rng.below(2) as i32;
                maybe_na(&mut rng, value)
            })
            .collect();
        let table = frame(vec![
            ("k", ints(&k)),
            ("f", factor(&f, &labels)),
            ("v", ints(&v)),
            ("w", doubles(&w)),
            ("z", RVector::Logical(z)),
        ]);
        let (mut kernel, mut plan) = (table.fork(), table.fork());
        let mut forks = Vec::new();
        let assert_same_tables = |kernel: &mut Table, plan: &mut Table, what: &str| {
            assert_eq!(names(kernel), names(plan), "{what}: columns");
            for name in names(plan) {
                assert_same_vector(
                    get(kernel, &name),
                    get(plan, &name),
                    &format!("{what}, column {name}"),
                );
            }
        };
        for step in 0..14 {
            match rng.below(12) {
                0 => {
                    let key = [vec!["k"], vec!["f"], vec!["f", "k"]][rng.below(3)].clone();
                    for table in [&mut kernel, &mut plan] {
                        table
                            .set_key(&key)
                            .unwrap_or_else(|error| panic!("cannot set the key: {error}"));
                    }
                    continue;
                }
                1 => {
                    forks.push((kernel.fork(), plan.fork()));
                    continue;
                }
                _ => {}
            }
            let key_value = rng.below(range.min(6)) as i32 + offset;
            let filter = match rng.below(8) {
                0 => binary(BinaryOp::Equal, Expr::Integer(key_value), column("k")),
                1 => binary(
                    BinaryOp::Equal,
                    column("k"),
                    Expr::Double(f64::from(key_value)),
                ),
                2 => binary(
                    BinaryOp::Equal,
                    column("k"),
                    [
                        Expr::Double(f64::from(key_value) + 0.5),
                        Expr::Double(1e12),
                        Expr::Double(f64::NAN),
                        Expr::Na(ColumnType::Integer),
                        Expr::Integer(i32::MAX),
                        Expr::Integer(offset - 1),
                    ][rng.below(6)]
                    .clone(),
                ),
                3 | 4 => binary(
                    BinaryOp::Equal,
                    column("f"),
                    Expr::Character(["d", "a", "c", "b", "missing"][rng.below(5)].into()),
                ),
                _ => binary(BinaryOp::Equal, column("k"), Expr::Integer(key_value)),
            };
            let assignment = match rng.below(9) {
                // Writing the filtered column itself changes which rows the next filter selects.
                0 => set("k", binary(BinaryOp::Add, column("k"), Expr::Integer(1))),
                1 => set("k", Expr::Na(ColumnType::Integer)),
                2 => set(
                    "w",
                    binary(BinaryOp::Multiply, column("w"), Expr::Double(2.0)),
                ),
                3 => set("z", Expr::Unary(UnaryOp::Not, Box::new(column("z")))),
                4 => set("new", column("v")),
                5 => set("v", Expr::Na(ColumnType::Integer)),
                _ => set("v", binary(BinaryOp::Add, column("v"), Expr::Integer(1))),
            };
            let update = Query {
                rows: Rows::Filter(filter),
                select: Select::Assign(vec![assignment]),
                ..Query::default()
            };
            let what = format!("seed {seed}, step {step}: {update:?}");
            assert_same_output(
                execute(&mut kernel, update.clone()),
                execute_with_plans_only(&mut plan, update),
                &what,
            );
            assert_same_tables(&mut kernel, &mut plan, &what);
        }
        for (index, (mut kernel, mut plan)) in forks.into_iter().enumerate() {
            assert_same_tables(
                &mut kernel,
                &mut plan,
                &format!("seed {seed}: fork {index} after later updates"),
            );
        }
    });
}

/// Joins of two tables with about 65,536 rows each. Up to that many rows of `i`, and when `i` is
/// no longer than `x`, the kernel indexes `i` and scans `x`. Past either bound it buckets `x`,
/// and several tasks build that index, so the sizes sit on both sides of the bound. The keys are
/// an integer over a narrow or a wide range and a factor whose level tables differ between the
/// tables, with enough distinct values that a join does not multiply its rows.
#[test]
fn fuzz_large_joins_agree_with_the_polars_plans() {
    for_each_seed(6, |seed| {
        let mut rng = SplitMix64(seed);
        let size = |rng: &mut SplitMix64| match rng.below(4) {
            0 => 65_535,
            1 => 65_536,
            2 => 65_537,
            _ => 66_000 + rng.below(70_000),
        };
        let (x_rows, i_rows) = (size(&mut rng), size(&mut rng));
        let range = match rng.below(3) {
            0 => x_rows / 2,
            1 => x_rows * 6,
            _ => 1_500_000_000,
        };
        let offset = rng.below(1000) as i32 - 500;
        let level_count = [40_000, 70_000][rng.below(2)];
        let side = |rng: &mut SplitMix64, rows: usize, levels: Vec<String>, value: &str| {
            let k: Vec<i32> = (0..rows)
                .map(|_| match rng.chance(1, 20) {
                    true => NA_INTEGER,
                    false => rng.below(range) as i32 + offset,
                })
                .collect();
            let f: Vec<i32> = (0..rows)
                .map(|_| match rng.chance(1, 20) {
                    true => NA_INTEGER,
                    false => 1 + rng.below(levels.len()) as i32,
                })
                .collect();
            let values: Vec<i32> = (0..rows).map(|row| row as i32).collect();
            frame(vec![
                ("k", ints(&k)),
                ("f", RVector::Factor { codes: f, levels }),
                (value, ints(&values)),
            ])
        };
        let x_levels: Vec<String> = (0..level_count).map(|level| format!("l{level}")).collect();
        // The other table lists the labels in another order, lacks some and adds some.
        let i_levels: Vec<String> = (level_count / 8..level_count + level_count / 8)
            .rev()
            .map(|level| format!("l{level}"))
            .collect();
        let x = side(&mut rng, x_rows, x_levels, "v");
        let i = side(&mut rng, i_rows, i_levels, "w");
        let on = match rng.below(3) {
            0 => vec![On::equal("k", "k")],
            1 => vec![On::equal("f", "f")],
            _ => vec![On::equal("f", "f"), On::equal("k", "k")],
        };
        let joined = Query {
            rows: Rows::Join(Join {
                other: i,
                on,
                drop_unmatched: rng.chance(1, 2),
                roll: Roll::None,
                mult: [Mult::All, Mult::First, Mult::Last][rng.below(3)],
                each_i: false,
            }),
            ..Query::default()
        };
        let what = format!("seed {seed}: {x_rows} rows of x, {i_rows} rows of i");
        assert_same_output(
            execute(&mut x.fork(), joined.clone()),
            execute_with_plans_only(&mut x.fork(), joined),
            &what,
        );
    });
}

#[test]
fn mult_keeps_the_first_or_last_match_as_data_table_does() {
    let x = frame(vec![
        ("k", ints(&[1, 1, 2, 1])),
        ("v", ints(&[10, 20, 30, 40])),
    ]);
    let i = frame(vec![
        ("k", ints(&[2, 1, 3])),
        ("w", doubles(&[5.0, 6.0, 7.0])),
    ]);
    let cases = [
        (Mult::First, false, vec![2, 1, 3], vec![30, 10, NA_INTEGER]),
        (Mult::Last, false, vec![2, 1, 3], vec![30, 40, NA_INTEGER]),
        (Mult::Last, true, vec![2, 1], vec![30, 40]),
    ];
    for (mult, drop_unmatched, keys, values) in cases {
        let query = || Query {
            rows: Rows::Join(Join {
                other: i.clone(),
                on: vec![On::equal("k", "k")],
                drop_unmatched,
                roll: Roll::None,
                mult,
                each_i: false,
            }),
            ..Query::default()
        };
        let kernel = run_table(&mut x.fork(), query());
        let planned =
            match execute_with_plans_only(&mut x.fork(), query()).map(|executed| executed.output) {
                Ok(Output::Table(result)) => result,
                other => panic!("expected a table, got {other:?}"),
            };
        for mut result in [kernel, planned] {
            assert_eq!(names(&result), ["k", "v", "w"]);
            assert_eq!(read(&mut result, "k"), ints(&keys), "{mult:?}");
            assert_eq!(read(&mut result, "v"), ints(&values), "{mult:?}");
        }
    }
}

/// The fuzz builds small tables, so this one is large enough for the grouped median, sd and `cor`
/// kernels to split their rows across threads; the Polars plan is the reference. `g` groups
/// through dense states and `sparse`, the same groups spread over a wide code range, through
/// hashed partitions.
#[test]
fn large_grouped_medians_and_moments_match_the_plan() {
    for_each_seed(1, |seed| {
        let mut rng = SplitMix64(seed);
        let rows = 300_000;
        let groups: Vec<i32> = (0..rows).map(|_| rng.below(500) as i32).collect();
        let x: Vec<f64> = (0..rows)
            .map(|_| {
                if rng.chance(1, 1000) {
                    NA_REAL
                } else {
                    rng.below(10_000) as f64 / 7.0
                }
            })
            .collect();
        let y: Vec<f64> = (0..rows).map(|_| rng.below(1_000) as f64).collect();
        let z: Vec<i32> = y
            .iter()
            .map(|y| *y as i32 / 3 + rng.below(100) as i32)
            .collect();
        let sparse: Vec<i32> = groups.iter().map(|group| group * 4_000_000).collect();
        let table = frame(vec![
            ("g", ints(&groups)),
            ("sparse", ints(&sparse)),
            ("x", doubles(&x)),
            ("y", doubles(&y)),
            ("z", ints(&z)),
        ]);
        let removed = |function| Expr::Aggregate {
            function,
            arg: Box::new(column("x")),
            na_rm: true,
        };
        for key in ["g", "sparse"] {
            let query = || Query {
                select: Select::Columns(vec![
                    named("md", removed(Aggregate::Median)),
                    named("md_na", aggregate(Aggregate::Median, column("x"))),
                    named("sd", removed(Aggregate::Sd)),
                    named("var", aggregate(Aggregate::Var, column("y"))),
                    named(
                        "cor",
                        Expr::Correlation(Box::new(column("y")), Box::new(column("z"))),
                    ),
                ]),
                by: vec![named(key, column(key))],
                ..Query::default()
            };
            let mut kernel = run_table(&mut table.fork(), query());
            let mut planned = match execute_with_plans_only(&mut table.fork(), query())
                .map(|executed| executed.output)
            {
                Ok(Output::Table(result)) => result,
                other => panic!("expected a table, got {other:?}"),
            };
            assert_eq!(read(&mut kernel, key), get(&mut planned, key));
            for name in ["md", "md_na"] {
                assert_eq!(
                    read(&mut kernel, name),
                    get(&mut planned, name),
                    "{key} {name}"
                );
            }
            for name in ["sd", "var", "cor"] {
                let (RVector::Double(left), RVector::Double(right)) =
                    (get(&mut kernel, name), get(&mut planned, name))
                else {
                    panic!("{key} {name} is not a double column");
                };
                assert_eq!(left.len(), right.len(), "{key} {name}");
                for (left, right) in left.iter().zip(&right) {
                    assert_eq!(
                        is_na_real(*left),
                        is_na_real(*right),
                        "{key} {name}: {left} against {right}"
                    );
                    assert!(
                        is_na_real(*left) || (left - right).abs() <= 1e-6 * right.abs().max(1.0),
                        "{key} {name}: {left} against {right}"
                    );
                }
            }
        }
    });
}

/// Four integer keys whose ranges multiply past 64 bits, as db-benchmark's six-key question does
/// at 5e7 rows: the kernel ranks the leading keys' codes before the next one would overflow, and
/// must still give the plan's groups in both `by` and `keyby` order, `NA` keys included.
#[test]
fn keys_too_wide_for_one_64_bit_code_group_like_the_plan() {
    for_each_seed(1, |seed| {
        let mut rng = SplitMix64(seed);
        let rows = 200_000;
        let key = |rng: &mut SplitMix64| -> Vec<i32> {
            (0..rows)
                .map(|_| {
                    if rng.chance(1, 500) {
                        NA_INTEGER
                    } else {
                        (rng.below(6) as i32 - 3) * 300_000_000 + rng.below(3) as i32
                    }
                })
                .collect()
        };
        let keys: Vec<Vec<i32>> = (0..4).map(|_| key(&mut rng)).collect();
        let values: Vec<f64> = (0..rows).map(|_| rng.below(1_000) as f64).collect();
        let table = frame(vec![
            ("k1", ints(&keys[0])),
            ("k2", ints(&keys[1])),
            ("k3", ints(&keys[2])),
            ("k4", ints(&keys[3])),
            ("v", doubles(&values)),
        ]);
        for keyed in [false, true] {
            let query = Query {
                select: Select::Columns(vec![
                    named("v", aggregate(Aggregate::Sum, column("v"))),
                    named("n", Expr::Count),
                ]),
                by: ["k1", "k2", "k3", "k4"]
                    .iter()
                    .map(|name| named(name, column(name)))
                    .collect(),
                keyed,
                ..Query::default()
            };
            assert_same_output(
                execute(&mut table.fork(), query.clone()),
                execute_with_plans_only(&mut table.fork(), query),
                &format!("keyed {keyed}"),
            );
        }
    });
}

/// A double `sum` adds each group's values in row order, as data.table does, however many threads
/// split the groups. The values mix magnitudes so that any other order rounds differently.
#[test]
fn a_double_sum_over_many_groups_adds_in_row_order() {
    let mut rng = SplitMix64(23);
    let rows = 300_000;
    let groups = 40_000;
    let keys: Vec<i32> = (0..rows).map(|_| rng.below(groups) as i32).collect();
    let values: Vec<f64> = (0..rows)
        .map(|_| {
            if rng.chance(1, 50) {
                1e15
            } else {
                rng.below(1_000_000) as f64 / 7.0
            }
        })
        .collect();
    let mut expected = vec![0.0; groups];
    let mut seen = vec![false; groups];
    for (key, value) in keys.iter().zip(&values) {
        expected[*key as usize] += value;
        seen[*key as usize] = true;
    }
    let table = frame(vec![("k", ints(&keys)), ("v", doubles(&values))]);
    let query = Query {
        select: Select::Columns(vec![named("s", aggregate(Aggregate::Sum, column("v")))]),
        by: vec![named("k", column("k"))],
        keyed: true,
        ..Query::default()
    };
    let Ok(Executed {
        output: Output::Table(mut output),
        ..
    }) = execute(&mut table.fork(), query)
    else {
        panic!("the grouped sum failed");
    };
    let RVector::Double(sums) = get(&mut output, "s") else {
        panic!("the sum is not a double column");
    };
    let present: Vec<f64> = expected
        .iter()
        .zip(&seen)
        .filter(|(_, seen)| **seen)
        .map(|(sum, _)| *sum)
        .collect();
    assert_eq!(sums.len(), present.len());
    for (group, (sum, want)) in sums.iter().zip(&present).enumerate() {
        assert_eq!(sum.to_bits(), want.to_bits(), "group {group}");
    }
}

/// data.table 1.18 under R 4.3 gives a double column for `s := sum(v) - 1L` when a total
/// overflows, with or without `by`, because R's `sum` then returns a double.
#[test]
fn a_new_column_nesting_an_overflowing_sum_is_a_double() {
    let x = frame(vec![
        ("g", ints(&[1, 1, 2])),
        ("v", ints(&[2_000_000_000, 2_000_000_000, 1])),
    ]);
    let nested = || {
        binary(
            BinaryOp::Subtract,
            aggregate(Aggregate::Sum, column("v")),
            Expr::Integer(1),
        )
    };
    let update = |rows: Rows, by: &[&str]| {
        let mut updated = x.fork();
        run(
            &mut updated,
            Query {
                rows,
                select: Select::Assign(vec![set("s", nested())]),
                by: by.iter().map(|name| named(name, column(name))).collect(),
                ..Query::default()
            },
        );
        get(&mut updated, "s")
    };
    assert_eq!(
        Read(update(Rows::All, &["g"])),
        doubles(&[3_999_999_999.0, 3_999_999_999.0, 0.0])
    );
    assert_eq!(Read(update(Rows::All, &[])), doubles(&[4e9, 4e9, 4e9]));
    let small = || Rows::Filter(binary(BinaryOp::Equal, column("g"), Expr::Integer(2)));
    assert_eq!(
        Read(update(small(), &[])),
        ints(&[NA_INTEGER, NA_INTEGER, 0]),
        "a sum that fits stays integer"
    );
    let large = Rows::Filter(binary(BinaryOp::Equal, column("g"), Expr::Integer(1)));
    assert_eq!(
        Read(update(large, &["g"])),
        doubles(&[3_999_999_999.0, 3_999_999_999.0, NA_REAL])
    );
}

/// A comparison over an overflowing sum keeps its own type: R's `sum(v) > 0L` is a logical `TRUE`
/// when the sum is a double, and the column must not become a double.
#[test]
fn a_new_column_comparing_an_overflowing_sum_stays_logical() {
    let x = frame(vec![
        ("g", ints(&[1, 1, 2])),
        ("v", ints(&[2_000_000_000, 2_000_000_000, 1])),
    ]);
    for by in [vec![], vec![named("g", column("g"))]] {
        let mut updated = x.fork();
        run(
            &mut updated,
            Query {
                select: Select::Assign(vec![set(
                    "big",
                    binary(
                        BinaryOp::Greater,
                        aggregate(Aggregate::Sum, column("v")),
                        Expr::Integer(0),
                    ),
                )]),
                by,
                ..Query::default()
            },
        );
        assert_eq!(read(&mut updated, "big"), RVector::Logical(vec![1, 1, 1]));
    }
}

/// A join the kernels decline, here on a double key, still stages a nested sum over the joined
/// rows, so `sum(v) + 1L` is a double when a total overflows, as after the join kernel.
#[test]
fn a_nested_sum_after_a_planned_join_widens_on_overflow() {
    let x = frame(vec![
        ("k", doubles(&[1.0, 1.0, 2.0])),
        ("v", ints(&[2_000_000_000, 2_000_000_000, 1])),
    ]);
    let i = frame(vec![("k", doubles(&[1.0, 2.0]))]);
    let query = || Query {
        rows: Rows::Join(Join {
            other: i.clone(),
            on: vec![On::equal("k", "k")],
            drop_unmatched: false,
            roll: Roll::None,
            mult: Mult::All,
            each_i: false,
        }),
        select: Select::Columns(vec![named(
            "s",
            binary(
                BinaryOp::Add,
                aggregate(Aggregate::Sum, column("v")),
                Expr::Integer(1),
            ),
        )]),
        by: vec![named("k", column("k"))],
        ..Query::default()
    };
    let kernel = run_table(&mut x.fork(), query());
    let planned =
        match execute_with_plans_only(&mut x.fork(), query()).map(|executed| executed.output) {
            Ok(Output::Table(result)) => result,
            other => panic!("expected a table, got {other:?}"),
        };
    for mut result in [kernel, planned] {
        assert_eq!(read(&mut result, "s"), doubles(&[4_000_000_001.0, 2.0]));
    }
}

fn non_equi_x() -> Table {
    frame(vec![
        ("id", ints(&[1, 1, 2, NA_INTEGER, 1])),
        ("t", doubles(&[5.0, NA_REAL, 3.0, 4.0, f64::NAN])),
        ("v", ints(&[1, 2, 3, 4, 5])),
    ])
}

fn non_equi_i() -> Table {
    frame(vec![
        ("id", ints(&[1, NA_INTEGER, 2, 1])),
        ("lo", doubles(&[1.0, 1.0, NA_REAL, f64::NAN])),
        ("hi", doubles(&[10.0, 10.0, 10.0, 10.0])),
    ])
}

fn on(conditions: &[(&str, Comparison, &str)]) -> Vec<On> {
    conditions
        .iter()
        .map(|(x, op, i)| On::new(*x, *op, *i))
        .collect()
}

fn non_equi(i: &Table, conditions: &[(&str, Comparison, &str)], mult: Mult) -> Join {
    Join {
        mult,
        ..Join::new(i.clone(), on(conditions))
    }
}

/// Runs a query through the kernels and through the plans, checks that both agree, and gives the
/// kernels' table.
fn run_both(table: &mut Table, query: Query) -> Table {
    let what = format!("{query:?}");
    assert_same_output(
        execute(&mut table.fork(), query.clone()),
        execute_with_plans_only(&mut table.fork(), query.clone()),
        &what,
    );
    run_table(table, query)
}

#[test]
fn a_non_equi_join_follows_data_tables_layout_and_missing_values() {
    use Comparison::{GreaterEqual, Less};
    let (mut x, i) = (non_equi_x(), non_equi_i());
    let join = non_equi(
        &i,
        &[
            ("id", Comparison::Equal, "id"),
            ("t", GreaterEqual, "lo"),
            ("t", Less, "hi"),
        ],
        Mult::All,
    );
    let mut result = run_both(
        &mut x,
        Query {
            rows: Rows::Join(join),
            ..Query::default()
        },
    );
    assert_eq!(names(&result), ["id", "t", "v", "t.1"]);
    assert_eq!(read(&mut result, "id"), ints(&[1, NA_INTEGER, 2, 1]));
    assert_eq!(
        read(&mut result, "t"),
        doubles(&[1.0, 1.0, NA_REAL, f64::NAN])
    );
    assert_eq!(
        read(&mut result, "v"),
        ints(&[1, 4, NA_INTEGER, NA_INTEGER])
    );
    assert_eq!(read(&mut result, "t.1"), doubles(&[10.0; 4]));

    let mut result = run_both(
        &mut x,
        Query {
            rows: Rows::Join(non_equi(&i, &[("t", Comparison::Greater, "lo")], Mult::All)),
            ..Query::default()
        },
    );
    assert_eq!(names(&result), ["id", "t", "v", "i.id", "hi"]);
    assert_eq!(
        read(&mut result, "v"),
        ints(&[1, 3, 4, 1, 3, 4, NA_INTEGER, NA_INTEGER])
    );
    assert_eq!(
        read(&mut result, "i.id"),
        ints(&[1, 1, 1, NA_INTEGER, NA_INTEGER, NA_INTEGER, 2, 1])
    );
    assert_eq!(
        read(&mut result, "id"),
        ints(&[1, 2, NA_INTEGER, 1, 2, NA_INTEGER, NA_INTEGER, NA_INTEGER])
    );

    let mut result = run_both(
        &mut x,
        Query {
            rows: Rows::Join(non_equi(
                &i,
                &[("id", Comparison::Equal, "id"), ("t", GreaterEqual, "lo")],
                Mult::Last,
            )),
            ..Query::default()
        },
    );
    assert_eq!(read(&mut result, "v"), ints(&[1, 4, NA_INTEGER, 5]));
}

#[test]
fn an_ordering_condition_matches_a_missing_value_only_inclusively() {
    let mut x = frame(vec![
        (
            "t",
            doubles(&[NA_REAL, f64::NAN, 1.0, f64::NEG_INFINITY, f64::INFINITY]),
        ),
        ("v", ints(&[1, 2, 3, 4, 5])),
    ]);
    let i = frame(vec![
        (
            "lo",
            doubles(&[NA_REAL, f64::NAN, 1.0, f64::NEG_INFINITY, f64::INFINITY]),
        ),
        ("k", ints(&[1, 2, 3, 4, 5])),
    ]);
    let n = NA_INTEGER;
    let cases = [
        (
            Comparison::GreaterEqual,
            vec![1, 2, 3, 3, 4, 4, 4, 5],
            vec![1, 2, 3, 5, 3, 4, 5, 5],
        ),
        (
            Comparison::Greater,
            vec![1, 2, 3, 4, 4, 5],
            vec![n, n, 5, 3, 5, n],
        ),
        (
            Comparison::LessEqual,
            vec![1, 2, 3, 3, 4, 5, 5, 5],
            vec![1, 2, 3, 4, 4, 3, 4, 5],
        ),
        (
            Comparison::Less,
            vec![1, 2, 3, 4, 5, 5],
            vec![n, n, 4, n, 3, 4],
        ),
    ];
    for (op, keys, values) in cases {
        let mut result = run_both(
            &mut x,
            Query {
                rows: Rows::Join(non_equi(&i, &[("t", op, "lo")], Mult::All)),
                ..Query::default()
            },
        );
        assert_eq!(read(&mut result, "k"), ints(&keys), "{op:?}");
        assert_eq!(read(&mut result, "v"), ints(&values), "{op:?}");
    }
}

#[test]
fn a_non_equi_join_compares_numbers_only() {
    let mut x = frame(vec![("s", strings(&["b", "a"])), ("t", ints(&[1, 2]))]);
    let i = frame(vec![("lo", strings(&["a"])), ("n", ints(&[0]))]);
    let error = execute(
        &mut x,
        Query {
            rows: Rows::Join(non_equi(&i, &[("s", Comparison::Greater, "lo")], Mult::All)),
            ..Query::default()
        },
    )
    .err()
    .map(|error| error.to_string());
    assert_eq!(
        error.as_deref(),
        Some("invalid query: the join condition `s > lo` compares numbers, but `s` is character[]")
    );
    let rolled = Join {
        roll: Roll::Backward(None),
        ..non_equi(&i, &[("t", Comparison::Greater, "n")], Mult::All)
    };
    let error = execute(
        &mut x,
        Query {
            rows: Rows::Join(rolled),
            ..Query::default()
        },
    )
    .err()
    .map(|error| error.to_string());
    assert_eq!(
        error.as_deref(),
        Some("invalid query: a rolling join needs every join condition to be `==`")
    );
}

fn each_i(join: Join) -> Rows {
    Rows::Join(Join {
        each_i: true,
        ..join
    })
}

#[test]
fn each_i_runs_j_once_per_row_of_i() {
    use Comparison::{Equal, GreaterEqual, LessEqual};
    let (mut x, i) = (non_equi_x(), non_equi_i());
    let count_and_sum = || {
        Select::Columns(vec![
            named("n", Expr::Count),
            named("s", aggregate(Aggregate::Sum, column("v"))),
        ])
    };
    let mut result = run_both(
        &mut x,
        Query {
            rows: each_i(non_equi(
                &i,
                &[("id", Equal, "id"), ("t", GreaterEqual, "lo")],
                Mult::All,
            )),
            select: count_and_sum(),
            ..Query::default()
        },
    );
    assert_eq!(names(&result), ["id", "t", "n", "s"]);
    assert_eq!(read(&mut result, "id"), ints(&[1, NA_INTEGER, 2, 1]));
    assert_eq!(
        read(&mut result, "t"),
        doubles(&[1.0, 1.0, NA_REAL, f64::NAN])
    );
    assert_eq!(read(&mut result, "n"), ints(&[1, 1, 0, 1]));
    assert_eq!(read(&mut result, "s"), ints(&[1, 4, NA_INTEGER, 5]));

    let mut select = match count_and_sum() {
        Select::Columns(columns) => columns,
        _ => Vec::new(),
    };
    select.push(named("i.id", column("i.id")));
    let mut result = run_both(
        &mut x,
        Query {
            rows: each_i(non_equi(&i, &[("t", GreaterEqual, "lo")], Mult::All)),
            select: Select::Columns(select),
            ..Query::default()
        },
    );
    assert_eq!(names(&result), ["t", "n", "s", "i.id"]);
    assert_eq!(read(&mut result, "n"), ints(&[3, 3, 1, 1]));
    assert_eq!(read(&mut result, "s"), ints(&[8, 8, 2, 5]));
    assert_eq!(read(&mut result, "i.id"), ints(&[1, NA_INTEGER, 2, 1]));

    let mut result = run_both(
        &mut x,
        Query {
            rows: each_i(non_equi(
                &i,
                &[("t", LessEqual, "hi"), ("t", GreaterEqual, "lo")],
                Mult::All,
            )),
            select: Select::Columns(vec![named("n", Expr::Count)]),
            ..Query::default()
        },
    );
    // data.table names both join columns `t`; a frame's names are unique, so the second is `t.1`,
    // as in the join's own layout.
    assert_eq!(names(&result), ["t", "t.1", "n"]);
    assert_eq!(read(&mut result, "t"), doubles(&[10.0; 4]));
    assert_eq!(
        read(&mut result, "t.1"),
        doubles(&[1.0, 1.0, NA_REAL, f64::NAN])
    );
    assert_eq!(read(&mut result, "n"), ints(&[3, 3, 0, 0]));

    // `.N` is one value per row of `i`, so an aggregate over it is that count, not the group's
    // raw row count, which is 1 for a row of `i` that matched nothing.
    let mut result = run_both(
        &mut x,
        Query {
            rows: each_i(non_equi(
                &i,
                &[("t", LessEqual, "hi"), ("t", GreaterEqual, "lo")],
                Mult::All,
            )),
            select: Select::Columns(vec![
                named("total", aggregate(Aggregate::Sum, Expr::Count)),
                named("average", aggregate(Aggregate::Mean, Expr::Count)),
            ]),
            ..Query::default()
        },
    );
    assert_eq!(read(&mut result, "total"), ints(&[3, 3, 0, 0]));
    assert_eq!(read(&mut result, "average"), doubles(&[3.0, 3.0, 0.0, 0.0]));
}

#[test]
fn each_i_on_an_equi_join_keeps_duplicate_rows_of_i_apart() {
    let (mut x, i) = (non_equi_x(), non_equi_i());
    let equal = || non_equi(&i, &[("id", Comparison::Equal, "id")], Mult::All);
    let mut result = run_both(
        &mut x,
        Query {
            rows: each_i(equal()),
            select: Select::Value(aggregate(Aggregate::Sum, column("v"))),
            ..Query::default()
        },
    );
    assert_eq!(names(&result), ["id", "V1"]);
    assert_eq!(read(&mut result, "id"), ints(&[1, NA_INTEGER, 2, 1]));
    assert_eq!(read(&mut result, "V1"), ints(&[8, 4, 3, 8]));

    let mut result = run_both(
        &mut x,
        Query {
            rows: each_i(equal()),
            select: Select::Columns(vec![named("v", column("v"))]),
            ..Query::default()
        },
    );
    assert_eq!(
        read(&mut result, "id"),
        ints(&[1, 1, 1, NA_INTEGER, 2, 1, 1, 1])
    );
    assert_eq!(read(&mut result, "v"), ints(&[1, 2, 5, 4, 3, 1, 2, 5]));

    let dropped = Join {
        drop_unmatched: true,
        ..non_equi(&i, &[("t", Comparison::Greater, "lo")], Mult::All)
    };
    let mut result = run_both(
        &mut x,
        Query {
            rows: each_i(dropped),
            select: Select::Columns(vec![named("n", Expr::Count)]),
            ..Query::default()
        },
    );
    assert_eq!(read(&mut result, "n"), ints(&[3, 3]));
}

#[test]
fn each_i_widens_an_overflowing_sum() {
    let mut x = frame(vec![
        ("t", ints(&[1, 5, 3])),
        ("v", ints(&[i32::MAX, 1, 5])),
    ]);
    let i = frame(vec![("lo", ints(&[0]))]);
    let query = Query {
        rows: each_i(non_equi(
            &i,
            &[("t", Comparison::GreaterEqual, "lo")],
            Mult::All,
        )),
        select: Select::Columns(vec![named("s", aggregate(Aggregate::Sum, column("v")))]),
        ..Query::default()
    };
    assert_eq!(
        result_type(&x.schema(), &[], &query).ok(),
        Some(ResultType::Table(Schema::new([
            ("t", ColumnType::Integer),
            ("s", ColumnType::Integer),
        ])))
    );
    let mut result = run_both(&mut x, query);
    assert_eq!(read(&mut result, "t"), ints(&[0]));
    assert_eq!(read(&mut result, "s"), doubles(&[2_147_483_653.0]));
}

#[test]
fn non_equi_joins_match_the_plan_on_random_tables() {
    let value = |rng: &mut SplitMix64| match rng.below(12) {
        0 => NA_REAL,
        1 => f64::NAN,
        _ => rng.below(9) as f64 - 2.0,
    };
    let int_value = |rng: &mut SplitMix64| {
        if rng.chance(1, 10) {
            NA_INTEGER
        } else {
            rng.below(5) as i32
        }
    };
    let key_value = |rng: &mut SplitMix64| match rng.below(10) {
        0 => NA_REAL,
        1 => f64::NAN,
        2 => -0.0,
        _ => rng.below(4) as f64,
    };
    for_each_seed(200, |seed| {
        let mut rng = SplitMix64(seed);
        let (x_rows, i_rows) = (rng.below(40), 1 + rng.below(12));
        let x = frame(vec![
            (
                "g",
                ints(&(0..x_rows).map(|_| int_value(&mut rng)).collect::<Vec<_>>()),
            ),
            (
                "a",
                doubles(&(0..x_rows).map(|_| value(&mut rng)).collect::<Vec<_>>()),
            ),
            (
                "b",
                ints(&(0..x_rows).map(|_| int_value(&mut rng)).collect::<Vec<_>>()),
            ),
            (
                "d",
                doubles(&(0..x_rows).map(|_| key_value(&mut rng)).collect::<Vec<_>>()),
            ),
            ("v", ints(&(0..x_rows as i32).collect::<Vec<_>>())),
        ]);
        // An integer key against a double one, or a double key with NaN and -0.0, takes the
        // kernel's general grouping path rather than its dense integer codes.
        let e = if rng.chance(1, 2) {
            doubles(&(0..i_rows).map(|_| key_value(&mut rng)).collect::<Vec<_>>())
        } else {
            ints(&(0..i_rows).map(|_| int_value(&mut rng)).collect::<Vec<_>>())
        };
        let i = frame(vec![
            ("e", e),
            (
                "g",
                ints(&(0..i_rows).map(|_| int_value(&mut rng)).collect::<Vec<_>>()),
            ),
            (
                "lo",
                doubles(&(0..i_rows).map(|_| value(&mut rng)).collect::<Vec<_>>()),
            ),
            (
                "hi",
                ints(&(0..i_rows).map(|_| int_value(&mut rng)).collect::<Vec<_>>()),
            ),
            ("k", ints(&(0..i_rows as i32).collect::<Vec<_>>())),
        ]);
        let ops = [
            Comparison::Less,
            Comparison::LessEqual,
            Comparison::Greater,
            Comparison::GreaterEqual,
        ];
        let mut conditions = Vec::new();
        if rng.chance(1, 2) {
            conditions.push(On::equal("g", "g"));
        }
        if rng.chance(1, 3) {
            conditions.push(On::equal("d", "e"));
        }
        let x_columns = ["a", "b"];
        let i_columns = ["lo", "hi"];
        for _ in 0..1 + rng.below(3) {
            conditions.push(On::new(
                x_columns[rng.below(2)],
                ops[rng.below(4)],
                i_columns[rng.below(2)],
            ));
        }
        let join = Join {
            drop_unmatched: rng.chance(1, 3),
            mult: [Mult::All, Mult::First, Mult::Last][rng.below(3)],
            ..Join::new(i, conditions)
        };
        let joined = Query {
            rows: Rows::Join(join.clone()),
            ..Query::default()
        };
        let what = format!("seed {seed}: {joined:?}");
        assert_same_output(
            execute(&mut x.fork(), joined.clone()),
            execute_with_plans_only(&mut x.fork(), joined),
            &what,
        );
        let grouped = Query {
            rows: each_i(join),
            select: Select::Columns(vec![
                named("n", Expr::Count),
                named("s", aggregate(Aggregate::Sum, column("v"))),
                named("k", column("k")),
            ]),
            ..Query::default()
        };
        let what = format!("seed {seed}: {grouped:?}");
        assert_same_output(
            execute(&mut x.fork(), grouped.clone()),
            execute_with_plans_only(&mut x.fork(), grouped),
            &what,
        );
    });
}

/// The warnings `query` raises, after checking that the kernels and the plans raise the same ones.
fn warnings(table: &Table, query: Query) -> Vec<String> {
    let what = format!("{query:?}");
    assert_same_output(
        execute(&mut table.fork(), query.clone()),
        execute_with_plans_only(&mut table.fork(), query.clone()),
        &what,
    );
    execute(&mut table.fork(), query)
        .unwrap_or_else(|error| panic!("query failed: {error}"))
        .warnings
        .iter()
        .map(ToString::to_string)
        .collect()
}

#[test]
fn a_grouped_sum_that_overflows_warns_once_per_column() {
    let x = frame(vec![
        ("g", ints(&[1, 1, 2])),
        ("v", ints(&[i32::MAX, 1, 5])),
        ("w", ints(&[i32::MAX, 2, 1])),
    ]);
    let sums = || {
        vec![
            named("v", aggregate(Aggregate::Sum, column("v"))),
            named("w", aggregate(Aggregate::Sum, column("w"))),
        ]
    };
    let expected = [
        "a group's sum in `v` is too large for an integer, so `v` holds doubles",
        "a group's sum in `w` is too large for an integer, so `w` holds doubles",
    ];
    for keyby in [false, true] {
        let query = Query {
            select: Select::Columns(sums()),
            by: vec![named("g", column("g"))],
            keyed: keyby,
            ..Query::default()
        };
        assert_eq!(warnings(&x, query), expected, "keyby {keyby}");
    }
    let assigned = Query {
        select: Select::Assign(vec![set("s", aggregate(Aggregate::Sum, column("v")))]),
        by: vec![named("g", column("g"))],
        ..Query::default()
    };
    assert_eq!(
        warnings(&x, assigned),
        ["a group's sum in `s` is too large for an integer, so `s` holds doubles"]
    );
}

#[test]
fn a_sum_warns_only_as_a_plain_grouped_column() {
    let x = frame(vec![
        ("g", ints(&[1, 1, 2])),
        ("v", ints(&[i32::MAX, 1, 5])),
    ]);
    let ungrouped = Query {
        select: Select::Columns(vec![named("s", aggregate(Aggregate::Sum, column("v")))]),
        ..Query::default()
    };
    assert_eq!(warnings(&x, ungrouped), Vec::<String>::new());
    let nested = Query {
        select: Select::Columns(vec![named(
            "s",
            binary(
                BinaryOp::Subtract,
                aggregate(Aggregate::Sum, column("v")),
                Expr::Integer(1),
            ),
        )]),
        by: vec![named("g", column("g"))],
        ..Query::default()
    };
    assert_eq!(warnings(&x, nested), Vec::<String>::new());
    let fits = Query {
        select: Select::Columns(vec![named("s", aggregate(Aggregate::Sum, column("g")))]),
        by: vec![named("g", column("g"))],
        ..Query::default()
    };
    assert_eq!(warnings(&x, fits), Vec::<String>::new());
    let i = frame(vec![("lo", ints(&[0]))]);
    let each = Query {
        rows: each_i(non_equi(
            &i,
            &[("g", Comparison::GreaterEqual, "lo")],
            Mult::All,
        )),
        select: Select::Columns(vec![named("s", aggregate(Aggregate::Sum, column("v")))]),
        ..Query::default()
    };
    assert_eq!(warnings(&x, each), Vec::<String>::new());
}

#[test]
fn assigning_a_narrower_value_warns_about_the_conversion() {
    let x = frame(vec![
        ("w", ints(&[1, 2, 3])),
        ("b", RVector::Logical(vec![1, 0, 1])),
    ]);
    let assign = |name: &str, value: Expr| Query {
        rows: Rows::Filter(binary(BinaryOp::Greater, column("w"), Expr::Integer(1))),
        select: Select::Assign(vec![set(name, value)]),
        ..Query::default()
    };
    assert_eq!(
        warnings(&x, assign("w", Expr::Double(3.5))),
        ["column `w` holds integers, so the assigned value 3.5 became 3"]
    );
    let mut updated = x.fork();
    run(&mut updated, assign("w", Expr::Double(1e10)));
    assert_eq!(read(&mut updated, "w"), ints(&[1, NA_INTEGER, NA_INTEGER]));
    assert_eq!(
        warnings(&x, assign("w", Expr::Double(1e10))),
        ["column `w` holds integers, so the assigned value 1e+10 became NA"]
    );
    assert_eq!(
        warnings(&x, assign("w", Expr::Double(4.0))),
        Vec::<String>::new()
    );
    assert_eq!(
        warnings(&x, assign("b", Expr::Integer(5))),
        ["column `b` holds logicals, so the assigned value 5 became TRUE"]
    );
}

#[test]
fn a_grouped_join_reads_the_columns_of_i() {
    let x = frame(vec![
        ("id", ints(&[1, 2, 1])),
        ("g", ints(&[1, 1, 2])),
        ("v", ints(&[1, 2, 3])),
    ]);
    let i = frame(vec![
        ("id", doubles(&[1.0, 2.0])),
        ("w", ints(&[10, 20])),
        ("v", ints(&[100, 200])),
    ]);
    let query = |sum_of: &str| Query {
        rows: Rows::Join(Join::new(i.clone(), vec![On::equal("id", "id")])),
        select: Select::Columns(vec![named("s", aggregate(Aggregate::Sum, column(sum_of)))]),
        by: vec![named("g", column("g"))],
        ..Query::default()
    };
    assert_eq!(warnings(&x, query("w")), Vec::<String>::new());
    assert_eq!(
        read(&mut run_table(&mut x.fork(), query("w")), "s"),
        ints(&[30, 10])
    );
    assert_eq!(
        read(&mut run_table(&mut x.fork(), query("i.v")), "s"),
        ints(&[300, 100])
    );
    // The join column carries i's doubles, so the sum is a double without overflowing.
    assert_eq!(warnings(&x, query("id")), Vec::<String>::new());
    assert_eq!(
        read(&mut run_table(&mut x.fork(), query("id")), "s"),
        doubles(&[3.0, 1.0])
    );
}

#[test]
fn assigning_nan_stores_na_without_a_warning() {
    let x = frame(vec![
        ("a", ints(&[1, 2])),
        ("f", RVector::Logical(vec![0, 0])),
    ]);
    let assign = |name: &str| Query {
        rows: Rows::Filter(binary(BinaryOp::Equal, column("a"), Expr::Integer(1))),
        select: Select::Assign(vec![set(name, Expr::Double(f64::NAN))]),
        ..Query::default()
    };
    for name in ["a", "f"] {
        assert_eq!(warnings(&x, assign(name)), Vec::<String>::new(), "{name}");
    }
    let mut updated = x.fork();
    run(&mut updated, assign("f"));
    assert_eq!(
        read(&mut updated, "f"),
        RVector::Logical(vec![NA_INTEGER, 0])
    );
    let mut updated = x.fork();
    run(&mut updated, assign("a"));
    assert_eq!(read(&mut updated, "a"), ints(&[NA_INTEGER, 2]));
}

#[test]
fn a_join_keeps_its_output_names_unique() {
    let mut x = frame(vec![("t", ints(&[1, 5])), ("t.1", ints(&[7, 8]))]);
    let i = frame(vec![("lo", ints(&[0])), ("hi", ints(&[3]))]);
    let join = non_equi(
        &i,
        &[
            ("t", Comparison::GreaterEqual, "lo"),
            ("t", Comparison::LessEqual, "hi"),
        ],
        Mult::All,
    );
    let query = Query {
        rows: Rows::Join(join),
        ..Query::default()
    };
    let mut result = run_both(&mut x, query);
    assert_eq!(names(&result), ["t", "t.1", "t.1.1"]);
    assert_eq!(read(&mut result, "t.1"), ints(&[7]));
    assert_eq!(read(&mut result, "t.1.1"), ints(&[3]));

    let mut x = frame(vec![("k", ints(&[1])), ("v", ints(&[1]))]);
    let i = frame(vec![
        ("k", ints(&[1])),
        ("v", ints(&[2])),
        ("i.v", ints(&[3])),
    ]);
    let query = Query {
        rows: Rows::Join(Join::new(i, vec![On::equal("k", "k")])),
        ..Query::default()
    };
    let result = run_both(&mut x, query);
    assert_eq!(names(&result), ["k", "v", "i.v", "i.v.1"]);
}

#[test]
fn prefixed_columns_read_either_side_of_a_join() {
    use Comparison::{Equal, GreaterEqual};
    let (mut x, i) = (non_equi_x(), non_equi_i());
    let mut result = run_both(
        &mut x,
        Query {
            rows: Rows::Join(non_equi(
                &i,
                &[("id", Equal, "id"), ("t", GreaterEqual, "lo")],
                Mult::All,
            )),
            select: Select::Columns(vec![
                named("xt", column("x.t")),
                named("ilo", column("i.lo")),
                named("hi", column("hi")),
                named("iid", column("i.id")),
                named("xid", column("x.id")),
            ]),
            ..Query::default()
        },
    );
    assert_eq!(names(&result), ["xt", "ilo", "hi", "iid", "xid"]);
    assert_eq!(
        read(&mut result, "xt"),
        doubles(&[5.0, 4.0, NA_REAL, f64::NAN])
    );
    assert_eq!(
        read(&mut result, "ilo"),
        doubles(&[1.0, 1.0, NA_REAL, f64::NAN])
    );
    assert_eq!(read(&mut result, "hi"), doubles(&[10.0; 4]));
    assert_eq!(read(&mut result, "iid"), ints(&[1, NA_INTEGER, 2, 1]));
    assert_eq!(
        read(&mut result, "xid"),
        ints(&[1, NA_INTEGER, NA_INTEGER, 1])
    );

    let mut result = run_both(
        &mut x,
        Query {
            rows: each_i(non_equi(&i, &[("t", GreaterEqual, "lo")], Mult::All)),
            select: Select::Columns(vec![
                named("s", aggregate(Aggregate::Sum, column("x.t"))),
                named("n", Expr::Count),
            ]),
            ..Query::default()
        },
    );
    assert_eq!(names(&result), ["t", "s", "n"]);
    assert_eq!(
        read(&mut result, "s"),
        doubles(&[12.0, 12.0, NA_REAL, f64::NAN])
    );
    assert_eq!(read(&mut result, "n"), ints(&[3, 3, 1, 1]));
}

#[test]
fn each_i_aggregates_a_column_of_i_as_its_single_value() {
    let mut x = non_equi_x();
    let i = frame(vec![
        ("lo", doubles(&[1.0, 100.0, 2.0])),
        ("k", ints(&[3, 5, NA_INTEGER])),
    ]);
    let na_rm = |function: Aggregate| Expr::Aggregate {
        function,
        arg: Box::new(column("k")),
        na_rm: true,
    };
    let mut result = run_both(
        &mut x,
        Query {
            rows: each_i(non_equi(
                &i,
                &[("t", Comparison::GreaterEqual, "lo")],
                Mult::All,
            )),
            select: Select::Columns(vec![
                named("s", aggregate(Aggregate::Sum, column("k"))),
                named("sn", na_rm(Aggregate::Sum)),
                named("m", aggregate(Aggregate::Mean, column("k"))),
                named("n", Expr::Count),
                named("md", aggregate(Aggregate::Median, column("k"))),
                named("l", aggregate(Aggregate::Length, column("k"))),
                named(
                    "sv",
                    aggregate(
                        Aggregate::Sum,
                        binary(BinaryOp::Multiply, column("v"), column("k")),
                    ),
                ),
            ]),
            ..Query::default()
        },
    );
    assert_eq!(names(&result), ["t", "s", "sn", "m", "n", "md", "l", "sv"]);
    assert_eq!(read(&mut result, "s"), ints(&[3, 5, NA_INTEGER]));
    assert_eq!(read(&mut result, "sn"), ints(&[3, 5, 0]));
    assert_eq!(read(&mut result, "m"), doubles(&[3.0, 5.0, NA_REAL]));
    assert_eq!(read(&mut result, "n"), ints(&[3, 0, 3]));
    assert_eq!(read(&mut result, "md"), ints(&[3, 5, NA_INTEGER]));
    assert_eq!(read(&mut result, "l"), ints(&[1, 1, 1]));
    assert_eq!(read(&mut result, "sv"), ints(&[24, NA_INTEGER, NA_INTEGER]));
}

#[test]
fn assigning_strings_into_a_number_column_parses_them_with_a_warning() {
    let x = frame(vec![
        ("a", ints(&[1, 2, 3])),
        ("d", doubles(&[1.0, 2.0, 3.0])),
        ("b", RVector::Logical(vec![1, 0, 1])),
    ]);
    let assign = |name: &str, value: &str| Query {
        rows: Rows::Filter(binary(BinaryOp::Greater, column("a"), Expr::Integer(1))),
        select: Select::Assign(vec![set(name, Expr::Character(value.into()))]),
        ..Query::default()
    };
    let cases = [
        ("d", "3.5", doubles(&[1.0, 3.5, 3.5])),
        ("d", "x", doubles(&[1.0, NA_REAL, NA_REAL])),
        ("a", "7.9", ints(&[1, 7, 7])),
        ("b", "T", RVector::Logical(vec![1, 1, 1])),
        ("b", "false", RVector::Logical(vec![1, 0, 0])),
        (
            "b",
            "yes",
            RVector::Logical(vec![1, NA_INTEGER, NA_INTEGER]),
        ),
        // R trims the spaces around a number, reads hexadecimal and exponents, and truncates
        // toward zero for an integer; it does not trim a logical's spelling.
        ("d", " 3 ", doubles(&[1.0, 3.0, 3.0])),
        ("d", "0x1A", doubles(&[1.0, 26.0, 26.0])),
        ("d", "Inf", doubles(&[1.0, f64::INFINITY, f64::INFINITY])),
        ("d", "+4", doubles(&[1.0, 4.0, 4.0])),
        ("d", "1,5", doubles(&[1.0, NA_REAL, NA_REAL])),
        ("a", " 3", ints(&[1, 3, 3])),
        ("a", "0X1a", ints(&[1, 26, 26])),
        ("a", "1e2", ints(&[1, 100, 100])),
        ("a", "-3.7", ints(&[1, -3, -3])),
        ("a", ".5", ints(&[1, 0, 0])),
        ("a", "Inf", ints(&[1, NA_INTEGER, NA_INTEGER])),
        (
            "b",
            " TRUE",
            RVector::Logical(vec![1, NA_INTEGER, NA_INTEGER]),
        ),
    ];
    for (name, value, expected) in cases {
        let holds = match name {
            "d" => "doubles",
            "a" => "integers",
            _ => "logicals",
        };
        assert_eq!(
            warnings(&x, assign(name, value)),
            [format!(
                "column `{name}` holds {holds}, so the assigned strings were converted to {holds}"
            )],
            "{name} := {value:?}"
        );
        let mut updated = x.fork();
        run(&mut updated, assign(name, value));
        assert_eq!(read(&mut updated, name), expected, "{name} := {value:?}");
    }
    // A single string is recycled into the column rather than replacing it, so even without `i`
    // it is parsed into the column's type, as data.table does.
    let whole = Query {
        select: Select::Assign(vec![set("d", Expr::Character("x".into()))]),
        ..Query::default()
    };
    assert_eq!(
        warnings(&x, whole),
        ["column `d` holds doubles, so the assigned strings were converted to doubles"]
    );
}

fn read_text(text: &str) -> Table {
    io::read_csv_bytes(text.as_bytes().to_vec())
        .unwrap_or_else(|error| panic!("cannot read the text: {error}"))
}

fn written(table: &Table) -> String {
    let mut buffer = Vec::new();
    io::write_csv_to(table, &mut buffer).unwrap_or_else(|error| panic!("cannot write: {error}"));
    String::from_utf8(buffer).unwrap_or_else(|error| panic!("not UTF-8: {error}"))
}

#[test]
fn a_csv_file_reads_into_the_column_types_fread_gives() {
    let mut table =
        read_text("id,price,flag,name,empty\n1,1.5,TRUE,x,NA\n2, 3,FALSE,,\n NA,NA,,\"y, z\",\n");
    assert_eq!(
        table.schema().to_string(),
        "DataFrame{id: integer[], price: double[], flag: logical[], name: character[], empty: logical[]}"
    );
    assert_eq!(get(&mut table, "id"), ints(&[1, 2, NA_INTEGER]));
    assert_eq!(
        Read(get(&mut table, "price")),
        doubles(&[1.5, 3.0, NA_REAL])
    );
    assert_eq!(
        get(&mut table, "flag"),
        RVector::Logical(vec![1, 0, NA_INTEGER])
    );
    // An empty field is the empty string in a character column and `NA` everywhere else.
    assert_eq!(get(&mut table, "name"), strings(&["x", "", "y, z"]));
    assert_eq!(
        get(&mut table, "empty"),
        RVector::Logical(vec![NA_INTEGER; 3])
    );
}

/// Random and mutated delimited text reads or fails cleanly under `io::check_csv_input`, which
/// the coverage-guided `csv` target shares, with random options and slice sizes. Now and then the
/// text goes through a real file, read through its memory map with each slice's pages released.
#[test]
fn fuzz_csv_reading() {
    let seeds = [
        "id,price,flag,name,empty\n1,1.5,TRUE,x,NA\n2, 3,FALSE,,\n NA,NA,,\"y, z\",\n",
        "a\tb\n1\t\"q\nq\"\n2\t3\n",
        "x|y\n1|2.5\nInf|-inf\n",
        "1,2\n3,4\n",
        "a,a,\n1,2,3\n",
    ];
    for_each_seed(500, |seed| {
        let mut rng = SplitMix64(seed);
        let bytes = if rng.chance(1, 2) {
            let text = random_csv(&mut rng);
            if rng.chance(1, 3) {
                syntax::testing::mutate_bytes(&mut rng, &text)
            } else {
                text.into_bytes()
            }
        } else {
            let source = seeds[rng.below(seeds.len())];
            syntax::testing::mutate_bytes(&mut rng, source)
        };
        let options = random_read_options(&mut rng, &bytes);
        let slice_bytes = 1 + rng.below(bytes.len().max(1) / 2 + 2);
        io::check_csv_input(&bytes, &options, slice_bytes);
        if rng.chance(1, 8) {
            let path = std::env::temp_dir()
                .join(format!("ry-table-fuzz-{}-{seed}.csv", std::process::id()));
            std::fs::write(&path, &bytes).unwrap_or_else(|error| panic!("cannot write: {error}"));
            io::check_csv_file(&path, &options, slice_bytes);
            std::fs::remove_file(&path).unwrap_or_else(|error| panic!("cannot remove: {error}"));
        }
    });
}

/// The `csv` fuzz target's own decoding, `io::check_csv_bytes`, on random option bytes in front of
/// random and mutated text, so the default suite compiles and runs exactly what the target runs.
#[test]
fn fuzz_csv_target_bytes() {
    for_each_seed(200, |seed| {
        let mut rng = SplitMix64(seed);
        let text = random_csv(&mut rng);
        let mut data: Vec<u8> = (0..4).map(|_| rng.next_u64() as u8).collect();
        if rng.chance(1, 3) {
            data.extend(syntax::testing::mutate_bytes(&mut rng, &text));
        } else {
            data.extend(text.into_bytes());
        }
        if rng.chance(1, 10) {
            data.truncate(rng.below(5));
        }
        io::check_csv_bytes(&data);
    });
}

/// A comma-separated file of a few dozen rows whose columns each hold one kind of value, with
/// quoted fields that hold separators, doubled quotes and line breaks, missing values, and now
/// and then a value deep in the file that the sniffer's sample may miss.
fn random_csv(rng: &mut SplitMix64) -> String {
    let width = 1 + rng.below(5);
    let kinds: Vec<usize> = (0..width).map(|_| rng.below(5)).collect();
    let mut text = String::new();
    if rng.chance(3, 4) {
        let names: Vec<String> = (0..width).map(|index| format!("c{index}")).collect();
        text.push_str(&names.join(","));
        text.push('\n');
    }
    let rows = rng.below(80);
    for row in 0..rows {
        let fields: Vec<String> = kinds
            .iter()
            .map(|kind| {
                if rng.chance(1, 12) {
                    return ["", "NA"][rng.below(2)].to_string();
                }
                if row > 20 && rng.chance(1, 60) {
                    return ["2.5", "x", "TRUE", "3000000000"][rng.below(4)].to_string();
                }
                match kind {
                    0 => (rng.below(2000) as i32 - 1000).to_string(),
                    1 => format!("{}.{}", rng.below(100), rng.below(10)),
                    2 => ["TRUE", "FALSE", "T", "F"][rng.below(4)].to_string(),
                    3 => format!("k{}", rng.below(6)),
                    _ => match rng.below(4) {
                        0 => "\"a, b\"".to_string(),
                        1 => "\"say \"\"hi\"\"\"".to_string(),
                        2 => "\"line\nbreak\"".to_string(),
                        _ => format!("w{}", rng.below(4)),
                    },
                }
            })
            .collect();
        text.push_str(&fields.join(","));
        text.push_str(if rng.chance(1, 20) { "\r\n" } else { "\n" });
    }
    if rng.chance(1, 6) {
        text.push_str("\n\n");
    }
    text
}

/// Options a reader may be given for `bytes`: factors, a leading `head`, and a projection that
/// lists some of the sniffed columns in any order, now and then with a column the file lacks.
fn random_read_options(rng: &mut SplitMix64, bytes: &[u8]) -> io::ReadOptions {
    let columns = rng.chance(1, 2).then(|| {
        let mut names: Vec<PlSmallStr> = sniff::sniff(bytes)
            .columns
            .into_iter()
            .filter(|_| rng.chance(2, 3))
            .map(|column| PlSmallStr::from(column.name.as_str()))
            .collect();
        if rng.chance(1, 2) {
            names.reverse();
        }
        if rng.chance(1, 20) {
            names.push(PlSmallStr::from_static("absent"));
        }
        names
    });
    io::ReadOptions {
        columns,
        rows: rng.chance(1, 3).then(|| rng.below(30)),
        factors: rng.chance(1, 2),
    }
}

/// A read that needs no columns counts the rows, although Polars cannot parse no columns. Input:
/// `"a,b\n1,2\n3,4\n"` with `columns: Some(vec![])`.
#[test]
fn a_read_of_no_columns_counts_the_rows() {
    let path = std::env::temp_dir().join(format!("ry-table-no-columns-{}.csv", std::process::id()));
    std::fs::write(&path, "a,b\n1,2\n3,4\n").unwrap_or_else(|error| panic!("{error}"));
    let options = io::ReadOptions {
        columns: Some(Vec::new()),
        ..io::ReadOptions::default()
    };
    let table = io::read_csv_with(&path, &options);
    std::fs::remove_file(&path).unwrap_or_else(|error| panic!("{error}"));
    let table = table.unwrap_or_else(|error| panic!("{error}"));
    assert_eq!((table.frame().width(), table.height()), (0, 2));
}

/// A quote in the middle of a header field is text, as in every other row. Polars opened a quoted
/// field there, so a whole read swallowed the rows into the header while a read in slices kept
/// them. Input: `"c0,c1}\"x\n1,2\n3,4\n"`.
#[test]
fn a_stray_quote_in_the_header_is_text() {
    let mut table = read_text("c0,c1}\"x\n1,2\n3,4\n");
    assert_eq!(names(&table), ["c0", "c1}\"x"]);
    assert_eq!(get(&mut table, "c0"), ints(&[1, 3]));
}

/// Polars skips a badly quoted field by other rules than it reads one, so selecting `c0` gave its
/// last row as `break"`.
#[test]
fn a_selected_column_does_not_depend_on_the_quotes_of_the_others() {
    let text = "c0,c1\nO\"a, b\",70.9\n\"line\nbreak\",57.8\n";
    let options = io::ReadOptions {
        columns: Some(vec!["c0".into()]),
        ..io::ReadOptions::default()
    };
    for slice_bytes in [1, 19, 1 << 20] {
        io::check_csv_input(text.as_bytes(), &options, slice_bytes);
    }
}

/// A carriage return with no line feed after it neither starts nor ends a field.
#[test]
fn a_lone_carriage_return_beside_a_quote_is_text() {
    for text in [
        "a,b\n1,\r\"x, y\"\n2,\"line\nbreak\"\n3,z\n",
        "a,b\n1,\"x\"\r,\n2,\"line\nbreak\"\n3,z\n",
        "a,b\r\n1,\"x, y\"\r\n2,\"line\nbreak\"\r",
    ] {
        for slice_bytes in 1..text.len() {
            io::check_csv_input(text.as_bytes(), &io::ReadOptions::default(), slice_bytes);
        }
    }
}

#[test]
fn a_first_row_that_fits_the_columns_is_data() {
    let table = read_text("1,2\n3,4\n");
    assert_eq!(
        table.schema().to_string(),
        "DataFrame{V1: integer[], V2: integer[]}"
    );
    assert_eq!(table.height(), 2);
    let table = read_text("a,a,\n1,2,3\n");
    assert_eq!(
        table.schema().to_string(),
        "DataFrame{a: integer[], a.1: integer[], V3: integer[]}"
    );
}

#[test]
fn a_value_the_sample_missed_rereads_the_column_from_all_its_values() {
    let rows = 200_000;
    let build = |odd: &str| {
        let mut text = String::from("id,value,flag\n");
        for row in 0..rows {
            let value = if row == 150_001 {
                odd.to_string()
            } else {
                row.to_string()
            };
            text.push_str(&format!("{row},{value},TRUE\n"));
        }
        text
    };
    for (odd, expected) in [
        ("2.5", "double[]"),
        ("x", "character[]"),
        ("3000000000", "double[]"),
    ] {
        let text = build(odd);
        assert_eq!(
            sniff::sniff(text.as_bytes()).columns[1].kind.name(),
            "integer[]",
            "the sample must miss {odd:?} for this test to exercise the reread"
        );
        let table = read_text(&text);
        assert_eq!(
            table.schema().to_string(),
            format!("DataFrame{{id: integer[], value: {expected}, flag: logical[]}}"),
            "{odd:?}"
        );
        assert_eq!(table.height(), rows);
    }
}

#[test]
fn a_table_writes_as_fwrite_writes_it() {
    let table = frame(vec![
        ("a", strings(&["x", "", "NA"])),
        ("b", doubles(&[1.0, NA_REAL, 2.5])),
        ("l", RVector::Logical(vec![1, NA_INTEGER, 0])),
        (
            "f",
            RVector::Factor {
                codes: vec![1, NA_INTEGER, 2],
                levels: vec!["u".into(), "v".into()],
            },
        ),
        ("i", ints(&[1, NA_INTEGER, 3])),
        ("s", strings(&["a,b", "q\"t", ""])),
    ]);
    // The expected text is `fwrite`'s output for the same data.table.
    assert_eq!(
        written(&table),
        "a,b,l,f,i,s\nx,1,TRUE,u,1,\"a,b\"\n\"\",,,,,\"q\"\"t\"\n,2.5,FALSE,v,3,\"\"\n"
    );
}

#[test]
fn a_written_table_reads_back_unchanged() {
    let mut table = frame(vec![
        ("i", ints(&[1, NA_INTEGER, -7, 2147483647])),
        (
            "d",
            doubles(&[0.1 + 0.2, 1e300, f64::NAN, f64::NEG_INFINITY]),
        ),
        ("c", strings(&["", "\"", "line\nbreak", " padded"])),
        ("l", RVector::Logical(vec![0, 1, NA_INTEGER, 1])),
        ("na", strings(&["x", "NA", "", "y"])),
    ]);
    let mut back = read_text(&written(&table));
    assert_eq!(back.schema(), table.schema());
    for name in ["i", "d", "c", "l"] {
        assert_eq!(Read(get(&mut back, name)), get(&mut table, name), "{name}");
    }
    // `NA` in a character column writes as an empty field, which reads back as the empty string,
    // exactly as `fwrite` and `fread` round-trip it.
    assert_eq!(get(&mut back, "na"), strings(&["x", "", "", "y"]));
}

#[test]
fn files_read_and_write_through_the_file_system() {
    let path = std::env::temp_dir().join(format!("ry-table-io-{}.csv", std::process::id()));
    let table = frame(vec![("k", strings(&["a", "b"])), ("v", ints(&[1, 2]))]);
    io::write_csv(&table, &path).unwrap_or_else(|error| panic!("cannot write: {error}"));
    let mut back = io::read_csv(&path).unwrap_or_else(|error| panic!("cannot read: {error}"));
    std::fs::remove_file(&path).unwrap_or_else(|error| panic!("cannot remove: {error}"));
    assert_eq!(get(&mut back, "v"), ints(&[1, 2]));
    io::strings_as_factors(&mut back).unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(
        back.schema().to_string(),
        "DataFrame{k: factor, v: integer[]}"
    );
}

#[test]
fn a_factor_read_parses_codes_and_matches_reading_text_then_converting() {
    let mut text = String::from("plain,missing,quoted,n\n");
    for row in 0..5000 {
        let missing = match row % 7 {
            0 => "",
            1 => "NA",
            other => ["x", "y", "z", "w", "v"][other - 2],
        };
        text.push_str(&format!(
            "id{:03},{missing},\"a,{}\",{row}\n",
            (row * 37) % 997,
            row % 3
        ));
    }
    let path = std::env::temp_dir().join(format!("ry-table-factors-{}.csv", std::process::id()));
    std::fs::write(&path, &text).unwrap_or_else(|error| panic!("cannot write: {error}"));
    let options = io::ReadOptions {
        factors: true,
        ..io::ReadOptions::default()
    };
    let mut direct =
        io::read_csv_with(&path, &options).unwrap_or_else(|error| panic!("cannot read: {error}"));
    let mut converted = io::read_csv(&path).unwrap_or_else(|error| panic!("cannot read: {error}"));
    std::fs::remove_file(&path).unwrap_or_else(|error| panic!("cannot remove: {error}"));
    io::strings_as_factors(&mut converted).unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(
        direct.schema().to_string(),
        "DataFrame{plain: factor, missing: factor, quoted: factor, n: integer[]}"
    );
    for name in ["plain", "missing", "quoted", "n"] {
        assert_eq!(get(&mut direct, name), get(&mut converted, name), "{name}");
    }
    // The empty field is the level `""`, and only `NA` is missing, as `fread` reads them.
    let RVector::Factor { codes, levels } = get(&mut direct, "missing") else {
        panic!("`missing` is not a factor");
    };
    assert_eq!(levels.first().map(String::as_str), Some(""));
    assert_eq!(codes[0], 1);
    assert_eq!(codes[1], NA_INTEGER);
}

#[test]
fn an_all_missing_string_column_becomes_a_factor_without_levels() {
    let column = column_of("k", strings(&["NA", "NA"]));
    let factor = factor::from_strings(column.as_materialized_series())
        .unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(
        to_r(&factor).unwrap_or_else(|error| panic!("{error}")),
        RVector::Factor {
            codes: vec![NA_INTEGER, NA_INTEGER],
            levels: vec![],
        }
    );
}

/// A label drawn so that labels share prefixes of every length the level table encodes
/// differently: none, a few bytes, more than a header holds, and a prefix that ends inside a
/// multi-byte character.
fn random_label(rng: &mut SplitMix64) -> String {
    let prefix = match rng.below(6) {
        0 => "",
        1 => "id",
        2 => "a shared prefix that is longer than fifteen bytes/",
        3 => "é",
        4 => "è",
        _ => "zone-",
    };
    let tail = match rng.below(4) {
        0 => String::new(),
        1 => rng.below(40).to_string(),
        2 => format!("{}-a tail of more than fifteen bytes", rng.below(6)),
        _ => (0..rng.below(4))
            .map(|_| ['a', 'b', 'é', '0'][rng.below(4)])
            .collect(),
    };
    format!("{prefix}{tail}")
}

/// Level tables over random labels, in a chosen order and in byte order, checked label by label
/// against plain vectors of strings: lookups in both directions, the translation between two
/// tables, and a factor column's text and recoding over each.
#[test]
fn fuzz_level_tables_against_a_reference() {
    for_each_seed(150, |seed| {
        let mut rng = SplitMix64(seed);
        let distinct = |rng: &mut SplitMix64| {
            let mut labels: Vec<String> = Vec::new();
            for _ in 0..rng.below(120) {
                let label = random_label(rng);
                if !labels.contains(&label) {
                    labels.push(label);
                }
            }
            if rng.chance(1, 2) {
                labels.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
            }
            labels
        };
        let labels = distinct(&mut rng);
        let others = distinct(&mut rng);
        let levels = factor::Levels::from_labels(labels.iter().map(String::as_str));
        let other_levels = std::sync::Arc::new(factor::Levels::from_labels(
            others.iter().map(String::as_str),
        ));

        assert_eq!(levels.len(), labels.len());
        assert_eq!(levels.to_strings(), labels);
        for (code, label) in labels.iter().enumerate() {
            assert_eq!(levels.get(code as u32).as_ref(), Some(label));
            assert_eq!(levels.position(label), Some(code as u32));
        }
        assert_eq!(levels.get(labels.len() as u32), None);
        for _ in 0..40 {
            let label = random_label(&mut rng);
            let expected = labels.iter().position(|known| *known == label);
            assert_eq!(levels.position(&label), expected.map(|code| code as u32));
        }
        let repeated =
            factor::Levels::from_labels(labels.iter().chain(labels.iter()).map(String::as_str));
        assert_eq!(repeated.to_strings(), labels);

        let absent = u32::MAX;
        let expected: Vec<u32> = labels
            .iter()
            .map(|label| {
                others
                    .iter()
                    .position(|other| other == label)
                    .map_or(absent, |code| code as u32)
            })
            .collect();
        assert_eq!(levels.translation(&other_levels, absent), expected);

        // A column far shorter than its level table reads its labels one by one, and a longer
        // one decodes the table once, so both lengths are drawn.
        let rows = match (labels.is_empty(), rng.chance(1, 2)) {
            (true, _) => 0,
            (false, true) => rng.below(4),
            (false, false) => rng.below(200),
        };
        let codes: Vec<i32> = (0..rows)
            .map(|_| match rng.chance(1, 8) {
                true => NA_INTEGER,
                false => 1 + rng.below(labels.len()) as i32,
            })
            .collect();
        let label_of =
            |code: &i32| (*code != NA_INTEGER).then(|| labels[*code as usize - 1].clone());
        let column = column_of(
            "f",
            RVector::Factor {
                codes: codes.clone(),
                levels: labels.clone(),
            },
        );
        let text = factor::text(&column).unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(
            to_r(text.as_materialized_series()).unwrap_or_else(|error| panic!("{error}")),
            RVector::Character(codes.iter().map(label_of).collect())
        );
        assert!(text.n_chunks() >= 1, "the text of {rows} rows has no chunk");

        let recoded = |column: &table::polars::prelude::Column| {
            let series =
                factor::recode(column, &other_levels).unwrap_or_else(|error| panic!("{error}"));
            to_r(&series).unwrap_or_else(|error| panic!("{error}"))
        };
        let expected = RVector::Factor {
            codes: codes
                .iter()
                .map(|code| {
                    label_of(code)
                        .and_then(|label| others.iter().position(|other| *other == label))
                        .map_or(NA_INTEGER, |code| code as i32 + 1)
                })
                .collect(),
            levels: others.clone(),
        };
        assert_eq!(recoded(&column), expected);
        assert_eq!(recoded(&text), expected);

        let interned = factor::from_strings(text.as_materialized_series())
            .unwrap_or_else(|error| panic!("{error}"));
        let mut used: Vec<String> = codes.iter().filter_map(label_of).collect();
        used.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
        used.dedup();
        let RVector::Factor {
            codes: interned_codes,
            levels: interned_levels,
        } = to_r(&interned).unwrap_or_else(|error| panic!("{error}"))
        else {
            panic!("interning a string column did not give a factor");
        };
        assert_eq!(interned_levels, used);
        let interned_labels: Vec<Option<String>> = interned_codes
            .iter()
            .map(|code| (*code != NA_INTEGER).then(|| used[*code as usize - 1].clone()))
            .collect();
        assert_eq!(
            interned_labels,
            codes.iter().map(label_of).collect::<Vec<_>>()
        );
    });
}

/// A string column of many distinct labels, some sharing their first 12 bytes, becomes a factor
/// whose levels are in byte order and whose rows read back unchanged. The labels fill many
/// blocks of the level table, and the long ones sort by more than their sort key holds.
#[test]
fn a_large_string_column_becomes_a_factor_with_sorted_levels() {
    let mut rng = SplitMix64(7);
    let values: Vec<Option<String>> = (0..40_000)
        .map(|_| match rng.below(3) {
            0 => Some(format!("id{}", rng.below(30_000))),
            1 => Some(format!("a shared prefix/{}", rng.below(5_000))),
            _ => Some(format!("{}", rng.below(1_000))),
        })
        .collect();
    let column = column_of("k", RVector::Character(values.clone()));
    let factor = factor::from_strings(column.as_materialized_series())
        .unwrap_or_else(|error| panic!("{error}"));
    let mut expected: Vec<String> = values.iter().flatten().cloned().collect();
    expected.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
    expected.dedup();
    let levels =
        factor::levels(factor.dtype()).unwrap_or_else(|| panic!("the column is not a factor"));
    assert_eq!(levels.to_strings(), expected);
    for (code, label) in expected.iter().enumerate().step_by(97) {
        assert_eq!(levels.position(label), Some(code as u32));
        assert_eq!(levels.get(code as u32).as_ref(), Some(label));
    }
    let text = factor::text(&factor.into_column()).unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(
        to_r(text.as_materialized_series()).unwrap_or_else(|error| panic!("{error}")),
        RVector::Character(values)
    );
}

/// A factor column without rows is still text in one chunk. Polars rejects a column that has no
/// chunk when it rechunks or concatenates it, which writing a table, `%chin%` and a planned join
/// on the column all do.
#[test]
fn a_factor_without_rows_reads_as_text() {
    let mut table = frame(vec![
        ("f", factor(&[1, 2, 1], &["a", "b"])),
        ("v", ints(&[1, 2, 3])),
    ]);
    assert_eq!(written(&table), "f,v\na,1\nb,2\na,3\n");
    let no_row = Rows::Filter(binary(BinaryOp::Greater, column("v"), Expr::Integer(9)));
    let empty = run_table(&mut table, query(no_row, Select::All));
    assert_eq!(empty.height(), 0);
    assert_eq!(written(&empty), "f,v\n");

    let column = column_of("f", factor(&[], &["a", "b"]));
    let text = factor::text(&column).unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(text.n_chunks(), 1);
    assert_eq!(vector(&text), RVector::Character(vec![]));
    let listed = ops::chin(&column, &[Some("a")]).unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(vector(&listed), RVector::Logical(vec![]));

    let other = frame(vec![
        ("f", factor(&[2, 1], &["b", "c"])),
        ("w", ints(&[7, 8])),
    ]);
    let joined = Query {
        rows: Rows::Join(Join {
            other,
            on: vec![On::equal("f", "f")],
            drop_unmatched: false,
            roll: Roll::None,
            mult: Mult::All,
            each_i: false,
        }),
        ..Query::default()
    };
    assert_same_output(
        execute(&mut empty.fork(), joined.clone()),
        execute_with_plans_only(&mut empty.fork(), joined),
        "a join onto a table without rows",
    );
}

/// A factor stores its codes in one, two or four bytes by its level count, so level counts on
/// both sides of each width are built, read back, turned into text and recoded onto a level
/// table in another order.
#[test]
fn a_factor_reads_back_at_every_code_width() {
    for count in [1_i32, 2, 255, 256, 257, 65_535, 65_536, 65_537] {
        let levels: Vec<String> = (0..count)
            .map(|level| format!("level {level:05}"))
            .collect();
        let codes: Vec<i32> = vec![1, count, NA_INTEGER, 1 + count / 2, count];
        let label_of =
            |code: &i32| (*code != NA_INTEGER).then(|| levels[*code as usize - 1].clone());
        let built = RVector::Factor {
            codes: codes.clone(),
            levels: levels.clone(),
        };
        let column = column_of("f", built.clone());
        assert_eq!(vector(&column), built, "{count} levels");
        let text = factor::text(&column).unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(
            vector(&text),
            RVector::Character(codes.iter().map(label_of).collect()),
            "{count} levels as text"
        );

        let reversed: Vec<String> = levels.iter().rev().cloned().collect();
        let reversed_levels = std::sync::Arc::new(factor::Levels::from_labels(
            reversed.iter().map(String::as_str),
        ));
        let recoded =
            factor::recode(&column, &reversed_levels).unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(
            to_r(&recoded).unwrap_or_else(|error| panic!("{error}")),
            RVector::Factor {
                codes: codes
                    .iter()
                    .map(|code| match *code {
                        NA_INTEGER => NA_INTEGER,
                        code => count + 1 - code,
                    })
                    .collect(),
                levels: reversed,
            },
            "{count} levels recoded"
        );
    }
}

/// A level table stores each label as the length of the prefix it shares with the label before
/// it, the length of the rest, and the rest. Both lengths take one byte or several, so labels
/// are built whose shared prefix and whose rest are empty, short, and long enough for every
/// width of the length.
#[test]
fn a_level_table_holds_labels_of_every_length() {
    let lengths = [
        0, 1, 13, 14, 15, 16, 17, 141, 142, 143, 144, 145, 300, 16_500, 70_000,
    ];
    let mut labels: Vec<String> = Vec::new();
    for shared in lengths {
        for rest in lengths {
            // The digits keep labels apart whose lengths add up to the same total.
            labels.push(format!(
                "{}{}|{shared}|{rest}",
                "s".repeat(shared),
                "r".repeat(rest)
            ));
        }
    }
    for sorted in [false, true] {
        if sorted {
            labels.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
        }
        let levels = factor::Levels::from_labels(labels.iter().map(String::as_str));
        assert_eq!(levels.len(), labels.len());
        assert_eq!(levels.to_strings(), labels);
        for (code, label) in labels.iter().enumerate() {
            assert_eq!(levels.get(code as u32).as_ref(), Some(label));
            assert_eq!(levels.position(label), Some(code as u32));
        }
        assert_eq!(levels.position(&"s".repeat(70_001)), None);
    }
}

fn column_of(name: &str, vector: RVector) -> table::polars::prelude::Column {
    to_series(PlSmallStr::from(name), vector)
        .unwrap_or_else(|error| panic!("cannot build {name}: {error}"))
        .into_column()
}

fn vector(column: &table::polars::prelude::Column) -> RVector {
    to_r(column.as_materialized_series()).unwrap_or_else(|error| panic!("{error}"))
}

fn output_table(executed: Executed) -> Table {
    match executed.output {
        Output::Table(table) => table,
        other => panic!("expected a table, got {other:?}"),
    }
}

#[test]
fn setorder_sorts_na_first_and_keeps_ties_in_order() {
    let mut x = frame(vec![
        ("a", doubles(&[2.0, 1.0, NA_REAL, 1.0])),
        ("b", strings(&["x", "y", "z", "a"])),
    ]);
    x.set_key(&["a"]).unwrap_or_else(|error| panic!("{error}"));
    ops::set_order(&mut x, &[("a", false), ("b", true)]).unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(Read(get(&mut x, "a")), doubles(&[NA_REAL, 1.0, 1.0, 2.0]));
    assert_eq!(get(&mut x, "b"), strings(&["z", "y", "a", "x"]));
    assert!(x.key().is_empty());
}

#[test]
fn the_viewer_filters_by_text_ignoring_case_and_sorts_the_rows_left() {
    let x = frame(vec![
        ("name", strings(&["Bo", "ÄNNE", "Cy", "dan"])),
        ("age", doubles(&[30.0, 25.0, NA_REAL, 25.5])),
    ]);
    let rows = |search: &str, sort: Option<(&str, bool)>| {
        ops::view_rows(&x, search, sort).unwrap_or_else(|error| panic!("{error}"))
    };
    assert_eq!(rows("", None), [0, 1, 2, 3]);
    assert_eq!(rows("än", None), [1]);
    assert_eq!(rows("25", Some(("age", true))), [3, 1]);
    // A missing value contains no text, not even "NA".
    assert_eq!(rows("na", None), Vec::<u32>::new());
    assert_eq!(rows("", Some(("age", false))), [2, 1, 3, 0]);
    assert!(ops::view_rows(&x, "", Some(("nope", false))).is_err());
    let taken = ops::take_rows(&x, &[3, 0]).unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(taken.height(), 2);
}

#[test]
fn setnames_and_setcolorder_rename_and_reorder_in_place() {
    let mut x = frame(vec![
        ("a", ints(&[2, 1])),
        ("b", ints(&[3, 4])),
        ("c", ints(&[5, 6])),
    ]);
    x.set_key(&["a"]).unwrap_or_else(|error| panic!("{error}"));
    ops::set_names(&mut x, &[("a", "id")]).unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(x.key(), ["id"]);
    ops::set_column_order(&mut x, &["c"]).unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(
        x.schema().to_string(),
        "DataFrame{c: integer[], id: integer[], b: integer[]}"
    );
    assert!(ops::set_names(&mut x, &[("b", "c")]).is_err());
    assert!(ops::set_names(&mut x, &[("nope", "d")]).is_err());
}

#[test]
fn rbindlist_widens_types_and_fills_by_name() {
    let a = frame(vec![("a", ints(&[1])), ("b", strings(&["x"]))]);
    let b = frame(vec![("a", doubles(&[2.5])), ("b", strings(&["y"]))]);
    let mut stacked =
        ops::rbind_list(&[&a, &b], ops::Bind::Position).unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(
        stacked.schema().to_string(),
        "DataFrame{a: double[], b: character[]}"
    );
    assert_eq!(Read(get(&mut stacked, "a")), doubles(&[1.0, 2.5]));

    let factor = |label: &str| RVector::Factor {
        codes: vec![1],
        levels: vec![label.to_string()],
    };
    let c = frame(vec![("a", ints(&[1])), ("b", factor("x"))]);
    let d = frame(vec![("b", factor("y")), ("c", RVector::Logical(vec![1]))]);
    let mut filled =
        ops::rbind_list(&[&c, &d], ops::Bind::Fill).unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(
        filled.schema().to_string(),
        "DataFrame{a: integer[], b: factor, c: logical[]}"
    );
    assert_eq!(get(&mut filled, "a"), ints(&[1, NA_INTEGER]));
    assert_eq!(
        get(&mut filled, "b"),
        RVector::Factor {
            codes: vec![1, 2],
            levels: vec!["x".into(), "y".into()]
        }
    );
    assert_eq!(get(&mut filled, "c"), RVector::Logical(vec![NA_INTEGER, 1]));

    // By position, the second table's `b` lands under `a`, so both columns become character.
    let e = frame(vec![("b", strings(&["y"])), ("a", ints(&[2]))]);
    let mut positional =
        ops::rbind_list(&[&a, &e], ops::Bind::Position).unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(get(&mut positional, "a"), strings(&["1", "y"]));
    let mut named =
        ops::rbind_list(&[&a, &e], ops::Bind::Name).unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(get(&mut named, "a"), ints(&[1, 2]));
    assert!(ops::rbind_list(&[&a, &d], ops::Bind::Position).is_ok());
    assert!(ops::rbind_list(&[&a, &d], ops::Bind::Name).is_err());
}

#[test]
fn melt_stacks_measures_under_a_factor_of_their_names() {
    let x = frame(vec![
        ("id", ints(&[1, 2])),
        ("v1", ints(&[1, 2])),
        ("v2", doubles(&[1.5, 2.5])),
    ]);
    let executed = ops::melt(&x, &["id"], &["v1", "v2"], "variable", "value")
        .unwrap_or_else(|error| panic!("{error}"));
    assert!(executed.warnings.is_empty());
    let mut long = output_table(executed);
    assert_eq!(
        long.schema().to_string(),
        "DataFrame{id: integer[], variable: factor, value: double[]}"
    );
    assert_eq!(get(&mut long, "id"), ints(&[1, 2, 1, 2]));
    assert_eq!(
        get(&mut long, "variable"),
        RVector::Factor {
            codes: vec![1, 1, 2, 2],
            levels: vec!["v1".into(), "v2".into()]
        }
    );
    assert_eq!(
        Read(get(&mut long, "value")),
        doubles(&[1.0, 2.0, 1.5, 2.5])
    );

    let mixed = frame(vec![("v1", ints(&[1, 2])), ("v2", strings(&["a", "b"]))]);
    let executed = ops::melt(&mixed, &[], &["v1", "v2"], "variable", "value")
        .unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(executed.warnings, [table::query::Warning::MeltCoerced]);
    let mut long = output_table(executed);
    assert_eq!(get(&mut long, "value"), strings(&["1", "2", "a", "b"]));
}

#[test]
fn dcast_spreads_sorted_values_into_sorted_columns() {
    let d = frame(vec![
        ("r", strings(&["b", "a", "b", "a", "a"])),
        ("c", strings(&["y", "x", "x", "x", "z"])),
        ("v", ints(&[1, 2, 3, 4, 5])),
    ]);
    let cast = |function| {
        ops::dcast(&d, &["r"], "c", "v", function).unwrap_or_else(|error| panic!("{error}"))
    };
    let mut summed = output_table(cast(Some(Aggregate::Sum)));
    assert_eq!(
        summed.schema().to_string(),
        "DataFrame{r: character[], x: integer[], y: integer[], z: integer[]}"
    );
    assert_eq!(summed.key(), ["r"]);
    assert_eq!(get(&mut summed, "r"), strings(&["a", "b"]));
    assert_eq!(get(&mut summed, "x"), ints(&[6, 3]));
    assert_eq!(get(&mut summed, "y"), ints(&[0, 1]));
    assert_eq!(get(&mut summed, "z"), ints(&[5, 0]));

    let mut averaged = output_table(cast(Some(Aggregate::Mean)));
    assert_eq!(Read(get(&mut averaged, "y")), doubles(&[f64::NAN, 1.0]));
    assert_eq!(Read(get(&mut averaged, "x")), doubles(&[3.0, 3.0]));

    let counted = cast(None);
    assert_eq!(counted.warnings, [table::query::Warning::CastCounted]);
    let mut counted = output_table(counted);
    assert_eq!(get(&mut counted, "x"), ints(&[2, 1]));
    assert_eq!(get(&mut counted, "y"), ints(&[0, 1]));

    let unique = frame(vec![
        ("r", strings(&["a", "b"])),
        ("c", strings(&["x", "y"])),
        ("v", doubles(&[1.5, 2.5])),
    ]);
    let executed =
        ops::dcast(&unique, &["r"], "c", "v", None).unwrap_or_else(|error| panic!("{error}"));
    assert!(executed.warnings.is_empty());
    let mut wide = output_table(executed);
    assert_eq!(Read(get(&mut wide, "x")), doubles(&[1.5, NA_REAL]));
}

#[test]
fn dcast_names_and_orders_columns_as_r_spells_and_sorts_the_values() {
    let numbers = frame(vec![
        ("r", strings(&["a", "a"])),
        ("c", doubles(&[0.5, 1.0])),
        ("v", ints(&[1, 2])),
    ]);
    let cast =
        ops::dcast(&numbers, &["r"], "c", "v", None).unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(
        output_table(cast).schema().to_string(),
        "DataFrame{r: character[], 0.5: integer[], 1: integer[]}"
    );

    // Dates sort as dates, and an `NA` value of the column variable names the first column.
    let d = frame(vec![
        ("day", RVector::Date(vec![19725.0, 19724.0, 19725.0])),
        ("c", ints(&[2, NA_INTEGER, 1])),
        ("v", doubles(&[1.5, 2.5, 3.5])),
    ]);
    let cast = ops::dcast(&d, &["day"], "c", "v", None).unwrap_or_else(|error| panic!("{error}"));
    let mut wide = output_table(cast);
    assert_eq!(
        wide.schema().to_string(),
        "DataFrame{day: Date, NA: double[], 1: double[], 2: double[]}"
    );
    assert_eq!(get(&mut wide, "day"), RVector::Date(vec![19724.0, 19725.0]));
    assert_eq!(Read(get(&mut wide, "NA")), doubles(&[2.5, NA_REAL]));
    assert_eq!(Read(get(&mut wide, "2")), doubles(&[NA_REAL, 1.5]));
}

#[test]
fn the_vector_helpers_follow_data_table() {
    let lagged = ops::shift(&column_of("x", ints(&[1, 2, 3])), 1);
    assert_eq!(vector(&lagged), ints(&[NA_INTEGER, 1, 2]));
    let led = ops::shift(&column_of("x", ints(&[1, 2, 3])), -1);
    assert_eq!(vector(&led), ints(&[2, 3, NA_INTEGER]));

    let test = column_of("t", RVector::Logical(vec![1, NA_INTEGER, 0]));
    let picked = ops::fifelse(
        &test,
        &column_of("yes", ints(&[1])),
        &column_of("no", doubles(&[2.5])),
        None,
    )
    .unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(Read(vector(&picked)), doubles(&[1.0, NA_REAL, 2.5]));
    let with_na = ops::fifelse(
        &test,
        &column_of("yes", doubles(&[1.0])),
        &column_of("no", doubles(&[2.0])),
        Some(&column_of("na", doubles(&[0.0]))),
    )
    .unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(Read(vector(&with_na)), doubles(&[1.0, 0.0, 2.0]));
    assert!(
        ops::fifelse(
            &test,
            &column_of("yes", ints(&[1])),
            &column_of("no", strings(&["a"])),
            None
        )
        .is_err()
    );

    let coalesced = ops::fcoalesce(&[
        &column_of("a", doubles(&[1.0, NA_REAL, NA_REAL])),
        &column_of("b", doubles(&[NA_REAL, 2.0, NA_REAL])),
        &column_of("c", doubles(&[0.0])),
    ])
    .unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(Read(vector(&coalesced)), doubles(&[1.0, 2.0, 0.0]));
    assert!(
        ops::fcoalesce(&[
            &column_of("a", ints(&[1, NA_INTEGER])),
            &column_of("b", doubles(&[2.5, 3.0]))
        ])
        .is_err()
    );

    let runs = ops::rleid(&[&column_of(
        "x",
        doubles(&[1.0, 1.0, NA_REAL, NA_REAL, 2.0, 1.0]),
    )])
    .unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(vector(&runs), ints(&[1, 1, 2, 2, 3, 4]));
    let runs = ops::rleid(&[
        &column_of("a", strings(&["a", "a", "b"])),
        &column_of("b", doubles(&[1.0, 2.0, 2.0])),
    ])
    .unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(vector(&runs), ints(&[1, 2, 3]));

    let gaps = column_of("x", doubles(&[NA_REAL, 1.0, NA_REAL, 3.0, NA_REAL]));
    let filled = |fill| ops::nafill(&gaps, fill).unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(
        Read(vector(&filled(ops::Fill::Forward))),
        doubles(&[NA_REAL, 1.0, 1.0, 3.0, 3.0])
    );
    assert_eq!(
        Read(vector(&filled(ops::Fill::Backward))),
        doubles(&[1.0, 1.0, 3.0, 3.0, NA_REAL])
    );
    assert_eq!(
        Read(vector(&filled(ops::Fill::Value(0.0)))),
        doubles(&[0.0, 1.0, 0.0, 3.0, 0.0])
    );
    assert!(ops::nafill(&column_of("s", strings(&["a"])), ops::Fill::Forward).is_err());
    // `NaN` is a gap like `NA`, and a leading one stays missing as `NA`.
    let nan_gaps = column_of("x", doubles(&[f64::NAN, 1.0, f64::NAN]));
    let filled = |fill| ops::nafill(&nan_gaps, fill).unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(
        Read(vector(&filled(ops::Fill::Forward))),
        doubles(&[NA_REAL, 1.0, 1.0])
    );
    assert_eq!(
        Read(vector(&filled(ops::Fill::Value(0.0)))),
        doubles(&[0.0, 1.0, 0.0])
    );

    let values = column_of("x", doubles(&[1.0, 5.0, NA_REAL, 10.0]));
    let inside = ops::between(&values, 2.0, 10.0, true).unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(vector(&inside), RVector::Logical(vec![0, 1, NA_INTEGER, 1]));
    let strictly =
        ops::between(&values, 2.0, 10.0, false).unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(
        vector(&strictly),
        RVector::Logical(vec![0, 1, NA_INTEGER, 0])
    );

    let found = ops::chin(
        &column_of("x", strings(&["a", "b", "NA"])),
        &[Some("a"), None],
    )
    .unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(vector(&found), RVector::Logical(vec![1, 0, 1]));

    let parts = ops::tstrsplit(&column_of("x", strings(&["a-b", "c-d-e", "f"])), "-")
        .unwrap_or_else(|error| panic!("{error}"));
    let parts: Vec<RVector> = parts.iter().map(vector).collect();
    assert_eq!(
        parts,
        [
            strings(&["a", "c", "f"]),
            strings(&["b", "d", "NA"]),
            strings(&["NA", "e", "NA"])
        ]
    );

    // As `strsplit`, a trailing separator adds no empty piece and an empty string has none.
    let parts = ops::tstrsplit(&column_of("x", strings(&["a,b,", "", ","])), ",")
        .unwrap_or_else(|error| panic!("{error}"));
    let parts: Vec<RVector> = parts.iter().map(vector).collect();
    assert_eq!(
        parts,
        [strings(&["a", "NA", ""]), strings(&["b", "NA", "NA"])]
    );
}

#[test]
fn unique_keeps_the_first_row_of_each_combination() {
    let d = frame(vec![
        ("r", strings(&["b", "a", "b", "a", "a"])),
        ("c", strings(&["y", "x", "x", "x", "z"])),
    ]);
    assert_eq!(
        ops::unique_count(&d, &["r"]).unwrap_or_else(|error| panic!("{error}")),
        2
    );
    assert_eq!(
        ops::unique_count(&d, &[]).unwrap_or_else(|error| panic!("{error}")),
        4
    );
    let mut unique = ops::unique_rows(&d, &["r"]).unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(get(&mut unique, "r"), strings(&["b", "a"]));
    assert_eq!(get(&mut unique, "c"), strings(&["y", "x"]));

    // Two doubles spanning almost the whole range need more key bits than one packed integer
    // holds, so the rows take the general path.
    let d = frame(vec![
        ("a", doubles(&[1e-300, 1e300, 1e-300, 1e300, -1e300])),
        ("b", doubles(&[1e300, 1e-300, 1e300, 1e-300, -1e-300])),
    ]);
    let mut unique = ops::unique_rows(&d, &[]).unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(get(&mut unique, "a"), doubles(&[1e-300, 1e300, -1e300]));
    assert_eq!(
        ops::unique_count(&d, &[]).unwrap_or_else(|error| panic!("{error}")),
        3
    );

    let d = frame(vec![("k", ints(&[0, 9_000_000, 0, 9_000_000, 4]))]);
    let mut unique = ops::unique_rows(&d, &["k"]).unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(get(&mut unique, "k"), ints(&[0, 9_000_000, 4]));
}

/// R's order of two values of one column under `setorder`: `NA` first and `NaN` next in both
/// directions, then the values ascending or descending, strings by their bytes.
fn r_order(vector: &RVector, left: usize, right: usize, descending: bool) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    // 0 is `NA`, 1 is `NaN`, and 2 is a value.
    let class = |row: usize| -> u8 {
        match vector {
            RVector::Logical(values) | RVector::Integer(values) => {
                2 * u8::from(values[row] != NA_INTEGER)
            }
            RVector::Factor { codes, .. } => 2 * u8::from(codes[row] != NA_INTEGER),
            RVector::Double(values)
            | RVector::Date(values)
            | RVector::Datetime {
                seconds: values, ..
            } if is_na_real(values[row]) => 0,
            RVector::Double(values)
            | RVector::Date(values)
            | RVector::Datetime {
                seconds: values, ..
            } if values[row].is_nan() => 1,
            RVector::Double(_) | RVector::Date(_) | RVector::Datetime { .. } => 2,
            RVector::Character(values) => 2 * u8::from(values[row].is_some()),
        }
    };
    let (left_class, right_class) = (class(left), class(right));
    if left_class != right_class || left_class < 2 {
        return left_class.cmp(&right_class);
    }
    let ordering = match vector {
        RVector::Logical(values) | RVector::Integer(values) => values[left].cmp(&values[right]),
        RVector::Factor { codes, .. } => codes[left].cmp(&codes[right]),
        RVector::Double(values)
        | RVector::Date(values)
        | RVector::Datetime {
            seconds: values, ..
        } => values[left]
            .partial_cmp(&values[right])
            .unwrap_or(Ordering::Equal),
        RVector::Character(values) => values[left]
            .as_deref()
            .map(str::as_bytes)
            .cmp(&values[right].as_deref().map(str::as_bytes)),
    };
    if descending {
        ordering.reverse()
    } else {
        ordering
    }
}

/// A random column of `length` rows of one of the types the sort kernels code, with `NA`s, and
/// `NaN`, `-0.0` and infinities among the doubles.
fn random_column(rng: &mut SplitMix64, kind: usize, length: usize) -> RVector {
    let distinct = 1 + rng.below(200);
    match kind {
        0 => RVector::Integer(
            (0..length)
                .map(|_| {
                    if rng.chance(1, 10) {
                        NA_INTEGER
                    } else {
                        rng.below(distinct) as i32 - 50
                    }
                })
                .collect(),
        ),
        1 => RVector::Double(
            (0..length)
                .map(|_| match rng.below(12) {
                    0 => NA_REAL,
                    1 => f64::NAN,
                    2 => -0.0,
                    3 => f64::NEG_INFINITY,
                    _ => (rng.below(distinct) as f64 - 50.0) / 4.0,
                })
                .collect(),
        ),
        2 => RVector::Logical(
            (0..length)
                .map(|_| [0, 1, NA_INTEGER][rng.below(3)])
                .collect(),
        ),
        3 => RVector::Character(
            (0..length)
                .map(|_| {
                    (!rng.chance(1, 10)).then(|| {
                        // The long prefix puts strings out of line and makes them tie on their
                        // first 16 bytes.
                        let prefix = ["", "B", "a", "a_long_shared_prefix_"][rng.below(4)];
                        format!("{prefix}k{}", rng.below(distinct))
                    })
                })
                .collect(),
        ),
        _ => RVector::Factor {
            codes: (0..length)
                .map(|_| {
                    if rng.chance(1, 10) {
                        NA_INTEGER
                    } else {
                        1 + rng.below(5) as i32
                    }
                })
                .collect(),
            levels: ["z", "b", "y", "a", "x"]
                .iter()
                .map(|level| level.to_string())
                .collect(),
        },
    }
}

fn permuted(vector: &RVector, rows: &[usize]) -> RVector {
    match vector {
        RVector::Logical(values) => RVector::Logical(rows.iter().map(|row| values[*row]).collect()),
        RVector::Integer(values) => RVector::Integer(rows.iter().map(|row| values[*row]).collect()),
        RVector::Double(values) => RVector::Double(rows.iter().map(|row| values[*row]).collect()),
        RVector::Date(values) => RVector::Date(rows.iter().map(|row| values[*row]).collect()),
        RVector::Datetime { seconds, zone } => RVector::Datetime {
            seconds: rows.iter().map(|row| seconds[*row]).collect(),
            zone: zone.clone(),
        },
        RVector::Character(values) => {
            RVector::Character(rows.iter().map(|row| values[*row].clone()).collect())
        }
        RVector::Factor { codes, levels } => RVector::Factor {
            codes: rows.iter().map(|row| codes[*row]).collect(),
            levels: levels.clone(),
        },
    }
}

/// The sort, unique and run kernels on tables large enough to split into parallel runs, against
/// a reference that applies data.table's rules one row at a time.
#[test]
fn fuzz_sort_unique_and_runs_against_a_reference() {
    for_each_seed(3, |seed| {
        let mut rng = SplitMix64(seed);
        let length = 70_000 + rng.below(70_000);
        let names = ["a", "b", "c", "row"];
        let mut vectors: Vec<RVector> = (0..3)
            .map(|_| {
                let kind = rng.below(5);
                random_column(&mut rng, kind, length)
            })
            .collect();
        vectors.push(RVector::Integer((0..length as i32).collect()));
        let by: Vec<(&str, bool)> = (0..1 + rng.below(3))
            .map(|index| (names[index], rng.chance(1, 2)))
            .collect();

        let mut expected: Vec<usize> = (0..length).collect();
        expected.sort_by(|left, right| {
            by.iter()
                .enumerate()
                .map(|(index, (_, descending))| {
                    r_order(&vectors[index], *left, *right, *descending)
                })
                .find(|ordering| ordering.is_ne())
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let columns: Vec<(&str, RVector)> =
            names.iter().copied().zip(vectors.iter().cloned()).collect();
        let mut x = frame(columns);
        ops::set_order(&mut x, &by).unwrap_or_else(|error| panic!("{error}"));
        for (name, vector) in names.iter().zip(&vectors) {
            assert_eq!(
                Read(get(&mut x, name)),
                permuted(vector, &expected),
                "column {name} sorted by {by:?}"
            );
        }

        let x = frame(names.iter().copied().zip(vectors.iter().cloned()).collect());
        if let [(name, descending)] = by[..] {
            let shown = ops::view_rows(&x, "", Some((name, descending)))
                .unwrap_or_else(|error| panic!("{error}"));
            let expected: Vec<u32> = expected.iter().map(|&row| row as u32).collect();
            assert!(shown == expected, "the viewer's rows sorted by {name}");
        }
        let key_names: Vec<&str> = by.iter().map(|(name, _)| *name).collect();
        let same = |left: usize, right: usize| {
            (0..key_names.len()).all(|index| r_order(&vectors[index], left, right, false).is_eq())
        };
        // The sort above is stable, so the first row of each run of equal keys in `expected` is
        // that combination's first row in the table. Direction does not change which rows are
        // equal.
        let mut firsts: Vec<usize> = expected
            .iter()
            .enumerate()
            .filter(|(index, row)| *index == 0 || !same(expected[index - 1], **row))
            .map(|(_, row)| *row)
            .collect();
        firsts.sort_unstable();
        assert_eq!(
            ops::unique_count(&x, &key_names).unwrap_or_else(|error| panic!("{error}")),
            firsts.len(),
            "uniqueN by {key_names:?}"
        );
        let mut unique = ops::unique_rows(&x, &key_names).unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(
            get(&mut unique, "row"),
            RVector::Integer(firsts.iter().map(|row| *row as i32).collect()),
            "unique by {key_names:?}"
        );

        let key_columns: Vec<table::polars::prelude::Column> = key_names
            .iter()
            .zip(&vectors)
            .map(|(name, vector)| column_of(name, vector.clone()))
            .collect();
        let runs = ops::rleid(&key_columns.iter().collect::<Vec<_>>())
            .unwrap_or_else(|error| panic!("{error}"));
        let mut run = 0;
        let expected_runs: Vec<i32> = (0..length)
            .map(|row| {
                if row == 0 || !same(row - 1, row) {
                    run += 1;
                }
                run
            })
            .collect();
        assert_eq!(
            vector(&runs),
            RVector::Integer(expected_runs),
            "rleid of {key_names:?}"
        );

        let gaps: Vec<f64> = (0..length)
            .map(|row| {
                if rng.chance(1, 3) || row < 5 || row + 5 > length {
                    NA_REAL
                } else {
                    row as f64
                }
            })
            .collect();
        let gappy = column_of("g", RVector::Double(gaps.clone()));
        for (fill, backward) in [(ops::Fill::Forward, false), (ops::Fill::Backward, true)] {
            let mut expected = gaps.clone();
            let mut last = NA_REAL;
            let rows: Vec<usize> = if backward {
                (0..length).rev().collect()
            } else {
                (0..length).collect()
            };
            for row in rows {
                if is_na_real(expected[row]) {
                    expected[row] = last;
                } else {
                    last = expected[row];
                }
            }
            let filled = ops::nafill(&gappy, fill).unwrap_or_else(|error| panic!("{error}"));
            assert_eq!(
                Read(vector(&filled)),
                RVector::Double(expected),
                "nafill {fill:?}"
            );
        }
    });
}

#[test]
fn a_minimum_over_a_group_with_no_values_left_warns() {
    let minimum = Expr::Aggregate {
        function: Aggregate::Min,
        arg: Box::new(column("y")),
        na_rm: true,
    };
    for (kernels, bare) in [(true, false), (false, false), (true, true), (false, true)] {
        let mut table = frame(vec![
            ("k", ints(&[1, 1, 2, 2])),
            ("y", ints(&[3, NA_INTEGER, NA_INTEGER, NA_INTEGER])),
        ]);
        let query = Query {
            select: if bare {
                Select::Value(minimum.clone())
            } else {
                Select::Columns(vec![named("V1", minimum.clone())])
            },
            by: vec![named("k", column("k"))],
            ..Query::default()
        };
        let Executed { output, warnings } = if kernels {
            execute(&mut table, query)
        } else {
            execute_with_plans_only(&mut table, query)
        }
        .unwrap_or_else(|error| panic!("query failed: {error}"));
        let Output::Table(mut result) = output else {
            panic!("expected a table")
        };
        assert_eq!(read(&mut result, "V1"), ints(&[3, NA_INTEGER]));
        assert_eq!(warnings.len(), 1, "kernels: {kernels}, bare: {bare}");
    }
}

#[test]
fn a_rolling_join_keeps_every_exact_match() {
    let cases = [
        (Roll::Backward(None), vec![1, 2, 2, 4]),
        (Roll::Forward(None), vec![1, 2, 3, NA_INTEGER]),
    ];
    for (roll, expected) in cases {
        let mut x = frame(vec![
            ("k", doubles(&[1.0, 1.0, 3.0, 3.0])),
            ("v", ints(&[1, 2, 3, 4])),
        ]);
        let mut i = frame(vec![("k", doubles(&[1.0, 2.0, 4.0]))]);
        let rows = join(&mut i, &[("k", "k")], false, roll);
        let mut result = run_table(
            &mut x,
            Query {
                rows,
                ..Query::default()
            },
        );
        assert_eq!(read(&mut result, "v"), ints(&expected), "{roll:?}");
        assert_eq!(
            read(&mut result, "k"),
            doubles(&[1.0, 1.0, 2.0, 4.0]),
            "{roll:?}"
        );
    }
}
