//! What a `COPY` into typed columns answers: odd values for each type, and what
//! is around the values. The snapshots were taken when such a load still went
//! through a `VALUES` list (#1179), so they hold the way it loads today to the
//! same answers and error texts.

use std::fmt::Write;
use std::sync::Arc;

use arrow::array::{
    ArrayRef, BinaryArray, BooleanArray, Date32Array, Decimal128Array, Float64Array, Int64Array,
    RecordBatch, StringArray, TimestampMicrosecondArray, TimestampMillisecondArray,
    TimestampSecondArray,
};
use snowmock_core::Value;

use super::Fixture;

const TYPES: [&str; 13] = [
    "number(5,2)",
    "int",
    "float",
    "varchar(5)",
    "boolean",
    "date",
    "time(3)",
    "timestamp_ntz",
    "timestamp_ltz",
    "timestamp_tz(3)",
    "binary(4)",
    "variant",
    "array",
];

const VALUES: [&str; 40] = [
    "",
    " ",
    "  12  ",
    "+5",
    "-0",
    "1e3",
    "1E-2",
    "123456789012345678901234567890123456789",
    "12.345",
    "99999",
    ".5",
    "5.",
    "1,000",
    "abc",
    "toolongvalue",
    "NULL",
    "\\N",
    "true",
    "yes",
    "on",
    "0",
    "NaN",
    "-inf",
    "2024-01-31",
    "01/31/2024",
    "31-Jan-2024",
    "2024-02-30",
    "0001-01-01",
    "9999-12-31",
    "12:34:56.123456789",
    "2024-01-31 12:34:56 +0900",
    "2024-01-31T12:34:56Z",
    "2024-03-10 02:30:00",
    "1700000000",
    "deadBEEF",
    "xyz",
    "{\"a\":1}",
    "[1,2]",
    "\u{1}x",
    "é🎉",
];

/// What `sql` answers: its rows, or its error.
fn answer(f: &Fixture, sql: &str) -> String {
    match f.try_run(sql) {
        Err(e) => format!(
            "ERR {} {} {}",
            e.code,
            e.sqlstate,
            e.message.replace('\n', "\\n")
        ),
        Ok(out) => {
            let cell = |v: &Value| match v {
                Value::Text(t) => format!("{t:?}"),
                Value::Null => "NULL".into(),
                v => format!("{v:?}"),
            };
            let rows: Vec<String> = out
                .rows
                .iter()
                .map(|row| row.iter().map(cell).collect::<Vec<_>>().join(", "))
                .collect();
            rows.join(" | ")
        }
    }
}

fn csv_field(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

fn parquet(columns: &[(&str, Vec<Option<&str>>)]) -> Vec<u8> {
    let columns = columns.iter().map(|(name, values)| {
        let values: ArrayRef = Arc::new(StringArray::from(values.clone()));
        (*name, values)
    });
    let batch = RecordBatch::try_from_iter(columns).unwrap();
    snowmock_storage::stage::write_parquet(&batch).unwrap()
}

#[test]
fn every_odd_value_into_every_type_from_csv() {
    let f = Fixture::new();
    f.run("alter session set timezone = 'America/Los_Angeles'");
    let mut seen = String::new();
    for (v, value) in VALUES.iter().enumerate() {
        // Quoted, and as it stands.
        f.put(
            &format!("put file:///tmp/a.csv @s/q{v} auto_compress = false"),
            "a.csv",
            &format!("{}\n", csv_field(value)),
        );
    }
    for ty in TYPES {
        f.run(&format!("create or replace table t (c {ty})"));
        for (v, value) in VALUES.iter().enumerate() {
            f.run("truncate table t");
            let copy = format!(
                "copy into t from @s/q{v}/ file_format = (type = csv \
                 field_optionally_enclosed_by = '\"')"
            );
            let copied = answer(&f, &copy);
            let stored = answer(&f, "select c::varchar from t");
            writeln!(seen, "{ty} <- {value:?}: {copied} => {stored}").unwrap();
        }
    }
    insta::assert_snapshot!(seen);
}

#[test]
fn every_odd_value_into_every_type_from_parquet() {
    let f = Fixture::new();
    f.run("alter session set timezone = 'America/Los_Angeles'");
    let mut seen = String::new();
    for (v, value) in VALUES.iter().enumerate() {
        f.put_bytes(
            &format!("put file:///tmp/a.parquet @s/p{v}"),
            "a.parquet",
            parquet(&[("C", vec![Some(value)])]),
        );
    }
    for ty in TYPES {
        f.run(&format!("create or replace table t (c {ty})"));
        for (v, value) in VALUES.iter().enumerate() {
            f.run("truncate table t");
            let copy = format!(
                "copy into t from @s/p{v}/ file_format = (type = parquet) \
                 match_by_column_name = case_insensitive"
            );
            let copied = answer(&f, &copy);
            let stored = answer(&f, "select c::varchar from t");
            writeln!(seen, "{ty} <- {value:?}: {copied} => {stored}").unwrap();
        }
    }
    insta::assert_snapshot!(seen);
}

// One story: each step reads what the ones before it left.
#[allow(clippy::too_many_lines)]
#[test]
fn what_is_around_the_values() {
    let f = Fixture::new();
    f.run("alter session set timezone = 'America/Los_Angeles'");
    let rows = "1,aa,2024-01-01\n2,toolongvalue,2024-01-02\nx,cc,2024-01-03\n4,dd,nodate\n5,,\n";
    f.put(
        "put file:///tmp/m.csv @s/m auto_compress = false",
        "m.csv",
        rows,
    );
    f.put(
        "put file:///tmp/good.csv @s/g auto_compress = false",
        "good.csv",
        "1,a,2024-01-01\n2,,\n",
    );
    f.put_bytes(
        "put file:///tmp/m.parquet @s/pm",
        "m.parquet",
        parquet(&[
            ("B", vec![Some("aa"), Some("toolongvalue"), None, Some("")]),
            ("A", vec![Some("1"), Some("2"), Some("x"), None]),
            ("EXTRA", vec![Some("1"), Some("1"), Some("1"), Some("1")]),
        ]),
    );
    f.run("create sequence seq start = 100");
    let mut seen = String::new();
    let mut step = |sql: &str| {
        let said = answer(&f, sql);
        writeln!(seen, "> {sql}\n{said}").unwrap();
    };
    let csv = "file_format = (type = csv)";
    let by_name = "file_format = (type = parquet) match_by_column_name = case_insensitive";
    step("create or replace table t (a int, b varchar(5), c date)");
    for options in [
        "",
        "on_error = continue",
        "on_error = skip_file",
        "on_error = skip_file_2",
        "on_error = 'skip_file_90%'",
        "on_error = continue truncatecolumns = true",
        "enforce_length = false on_error = continue",
        "validation_mode = return_errors",
        "validation_mode = return_all_errors",
        "validation_mode = return_1_rows",
        "truncatecolumns = true",
    ] {
        step("truncate table t");
        step(&format!("copy into t from @s/m/ {csv} {options}"));
        step("select * from t order by a");
    }
    step("copy into t from @s/g/ file_format = (type = csv null_if = ('a') trim_space = true)");
    step("copy into t from @s/g/ file_format = (type = csv null_if = ('a')) force = true");
    step("select * from t order by a");
    step("truncate table t");
    step("copy into t from @s/g/ file_format = (type = csv empty_field_as_null = false)");
    // A column list, defaults and numbers that are taken.
    step(
        "create or replace table t (id int autoincrement, n int default seq.nextval, a int, \
         b varchar(5) default 'd', c date not null default '2000-01-01'::date)",
    );
    step(&format!("copy into t (a, b, c) from @s/g/ {csv}"));
    step(&format!(
        "copy into t (c, a) from (select $3, $1 from @s/g/) {csv} force = true"
    ));
    step(&format!(
        "copy into t (a) from (select $1 from @s/g/) {csv} force = true"
    ));
    step("insert into t (a) values (9)");
    step("select * from t order by id");
    // Parquet by name, with a column that is missing and one that is extra.
    step("create or replace table t (a int, b varchar(5), z int default 7)");
    for options in [
        "",
        "on_error = continue",
        "on_error = skip_file",
        "truncatecolumns = true",
    ] {
        step("truncate table t");
        step(&format!("copy into t from @s/pm/ {by_name} {options}"));
        step("select * from t order by a");
    }
    step("create or replace table t (a int not null, b varchar(20))");
    step(&format!("copy into t from @s/pm/ {by_name}"));
    step(&format!(
        "copy into t from @s/pm/ {by_name} on_error = continue"
    ));
    // A transaction, and what the table remembers of the files.
    step("create or replace table t (a int, b varchar(5), c date)");
    step("begin");
    step(&format!("copy into t from @s/g/ {csv}"));
    step(&format!("copy into t from @s/g/ {csv}"));
    step("select count(*) from t");
    step("rollback");
    step("select count(*) from t");
    step(&format!("copy into t from @s/g/ {csv}"));
    step(&format!("copy into t from @s/g/ {csv}"));
    // Formats of the session.
    step("create or replace table t (d date, ts timestamp_ntz, tz timestamp_tz)");
    step(
        "alter session set date_input_format = 'DD/MM/YYYY' timestamp_input_format = 'DD/MM/YYYY HH24:MI'",
    );
    f.put(
        "put file:///tmp/f.csv @s/f auto_compress = false",
        "f.csv",
        "31/01/2024,31/01/2024 12:34,31/01/2024 12:34\n",
    );
    step(&format!("copy into t from @s/f/ {csv}"));
    step("select d::varchar, ts::varchar, tz::varchar from t");
    insta::assert_snapshot!(seen);
}

/// The rows of a load take one number each. Which row gets which follows how
/// the engine splits the rows, so that is not held here.
#[test]
fn every_row_takes_a_number_of_its_own() {
    let f = Fixture::new();
    f.run("create sequence seq");
    f.run("create table u (id int autoincrement order, n int default seq.nextval, a int)");
    let mut rows = String::new();
    for i in 1..=30_000 {
        writeln!(rows, "{i}").unwrap();
    }
    f.put(
        "put file:///tmp/r.csv @s/r auto_compress = false",
        "r.csv",
        &rows,
    );
    f.run("copy into u (a) from @s/r/ file_format = (type = csv)");
    let numbers = "select count(*), count(distinct id), min(id), max(id), count(distinct n), \
                   min(n), max(n), count(distinct a) from u";
    insta::assert_snapshot!(answer(&f, numbers));
}

/// The same for columns that a Parquet file has in types of its own.
#[test]
fn native_parquet_columns_into_every_type() {
    let f = Fixture::new();
    f.run("alter session set timezone = 'America/Los_Angeles'");
    let decimals = Decimal128Array::from(vec![Some(12_345), Some(-5), None])
        .with_precision_and_scale(10, 3)
        .unwrap();
    let columns: Vec<(&str, ArrayRef)> = vec![
        (
            "int",
            Arc::new(Int64Array::from(vec![Some(7), Some(i64::MIN), None])),
        ),
        (
            "double",
            Arc::new(Float64Array::from(vec![Some(1.5), Some(f64::NAN), None])),
        ),
        ("decimal", Arc::new(decimals)),
        (
            "bool",
            Arc::new(BooleanArray::from(vec![Some(true), Some(false), None])),
        ),
        (
            "date",
            Arc::new(Date32Array::from(vec![Some(19_753), Some(-800_000), None])),
        ),
        (
            "stamp",
            Arc::new(TimestampMicrosecondArray::from(vec![
                Some(1),
                Some(-1),
                None,
            ])),
        ),
        (
            "instant",
            Arc::new(
                TimestampMicrosecondArray::from(vec![Some(1), None, None]).with_timezone("UTC"),
            ),
        ),
        (
            "bytes",
            Arc::new(BinaryArray::from_opt_vec(vec![
                Some(b"ab"),
                Some(b"\xff\xfe\x00\x01\x02"),
                None,
            ])),
        ),
    ];
    let names: Vec<&str> = columns.iter().map(|(name, _)| *name).collect();
    for (name, values) in columns {
        let batch = RecordBatch::try_from_iter([("C", values)]).unwrap();
        let bytes = snowmock_storage::stage::write_parquet(&batch).unwrap();
        f.put_bytes(
            &format!("put file:///tmp/n.parquet @s/{name}"),
            "n.parquet",
            bytes,
        );
    }
    let mut seen = String::new();
    for ty in TYPES {
        f.run(&format!("create or replace table t (c {ty})"));
        for name in &names {
            f.run("truncate table t");
            let copy = format!(
                "copy into t from @s/{name}/ file_format = (type = parquet \
                 binary_as_text = false use_logical_type = true) \
                 match_by_column_name = case_insensitive"
            );
            let copied = answer(&f, &copy);
            let stored = answer(&f, "select c::varchar from t");
            writeln!(seen, "{ty} <- {name}: {copied} => {stored}").unwrap();
        }
    }
    insta::assert_snapshot!(seen);
}

/// Years at the ends of what a timestamp has, and past them, as text and as
/// numbers of each unit of a Parquet file.
#[test]
fn far_timestamps_into_the_three_kinds() {
    let f = Fixture::new();
    f.run("alter session set timezone = 'America/Los_Angeles'");
    let rows = "0000-01-01 00:00:00\n0001-01-01 00:00:00.000000001\n\
                9999-12-31 23:59:59.999999999\n10000-01-01 00:00:00\n\
                1500-06-15 12:00:00 +0530\n2262-04-12 00:00:00\n";
    f.put(
        "put file:///tmp/far.csv @s/far auto_compress = false",
        "far.csv",
        rows,
    );
    // The year 20,000 and the year -1, and one that fits.
    let far = [Some(568_971_820_800_i64), Some(-62_198_755_200), Some(1)];
    let units: [(&str, ArrayRef); 4] = [
        ("s", Arc::new(TimestampSecondArray::from(far.to_vec()))),
        (
            "ms",
            Arc::new(TimestampMillisecondArray::from(
                far.map(|v| v.map(|v| v * 1000)).to_vec(),
            )),
        ),
        (
            "us",
            Arc::new(TimestampMicrosecondArray::from(
                far.map(|v| v.map(|v| v * 1_000_000)).to_vec(),
            )),
        ),
        (
            "utc",
            Arc::new(
                TimestampMicrosecondArray::from(far.map(|v| v.map(|v| v * 1_000_000)).to_vec())
                    .with_timezone("UTC"),
            ),
        ),
    ];
    for (name, values) in &units {
        let batch = RecordBatch::try_from_iter([("C", values.clone())]).unwrap();
        let bytes = snowmock_storage::stage::write_parquet(&batch).unwrap();
        f.put_bytes(
            &format!("put file:///tmp/far.parquet @s/{name}"),
            "far.parquet",
            bytes,
        );
    }
    let mut seen = String::new();
    for ty in ["timestamp_ntz", "timestamp_ltz", "timestamp_tz", "date"] {
        f.run(&format!("create or replace table t (c {ty})"));
        for on_error in ["abort_statement", "continue"] {
            f.run("truncate table t");
            let copy = format!(
                "copy into t from @s/far/ file_format = (type = csv) on_error = {on_error}"
            );
            let copied = answer(&f, &copy);
            let stored = answer(&f, "select c::varchar from t");
            writeln!(seen, "{ty} <- csv {on_error}: {copied} => {stored}").unwrap();
        }
        for (name, _) in &units {
            f.run("truncate table t");
            let copy = format!(
                "copy into t from @s/{name}/ file_format = (type = parquet use_logical_type = true) \
                 match_by_column_name = case_insensitive"
            );
            let copied = answer(&f, &copy);
            let stored = answer(&f, "select c::varchar from t");
            writeln!(seen, "{ty} <- parquet {name}: {copied} => {stored}").unwrap();
        }
    }
    insta::assert_snapshot!(seen);
}

/// A typed load of a Parquet file has as many rows as the file, by name and by
/// a choice of columns.
#[test]
fn a_typed_parquet_load_has_every_row_of_the_file() {
    let f = Fixture::new();
    let values: Vec<String> = (0..3000).map(|i| i.to_string()).collect();
    let values: Vec<Option<&str>> = values.iter().map(|v| Some(v.as_str())).collect();
    f.put_bytes(
        "put file:///tmp/c.parquet @s/c",
        "c.parquet",
        parquet(&[("A", values)]),
    );
    for copy in [
        "copy into t from @s/c/ file_format = (type = parquet) \
         match_by_column_name = case_insensitive",
        "copy into t from (select $1:A from @s/c/) file_format = (type = parquet)",
    ] {
        f.run("create or replace table t (a int)");
        let out = f.run(copy);
        // Rows parsed and rows loaded.
        let three_thousand = Value::Number {
            unscaled: 3000,
            scale: 0,
        };
        assert_eq!(out.rows[0][2], three_thousand, "{copy}");
        assert_eq!(out.rows[0][3], three_thousand, "{copy}");
        assert_eq!(f.texts("select count(*) from t"), [["3000"]], "{copy}");
    }
}
