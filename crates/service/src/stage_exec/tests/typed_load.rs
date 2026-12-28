//! What a `COPY` into typed columns answers: odd values for each type, and what
//! is around the values. The snapshots were taken when such a load still went
//! through a `VALUES` list (#1179), so they hold the way it loads today to the
//! same answers and error texts.

use std::fmt::Write;
use std::sync::Arc;

use arrow::array::{
    ArrayRef, BinaryArray, BooleanArray, Date32Array, Decimal128Array, Float64Array, Int64Array,
    RecordBatch, StringArray, TimestampMicrosecondArray,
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
    let rows: String = (1..=30_000).map(|i| format!("{i}\n")).collect();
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
