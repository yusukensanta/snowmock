//! Parquet records as values. What they look like was recorded on Snowflake on
//! 2026-12-25 with files of these columns that pyarrow wrote.

use arrow::array::{
    Array, ArrayRef, BinaryArray, BinaryBuilder, BooleanArray, Date32Array, Decimal128Array,
    FixedSizeBinaryArray, Float32Array, Float64Array, Int64Array, Int64Builder, ListBuilder,
    MapBuilder, RecordBatch, StringArray, StringBuilder, StructArray, Time64MicrosecondArray,
    TimestampMicrosecondArray, TimestampNanosecondArray, UInt64Array,
};
use arrow::datatypes::{DataType, Field};

use super::*;

/// 2026-12-25 06:07:08.123456 in microseconds.
const MICROS: i64 = 1_798_178_828_123_456;

fn file(columns: Vec<(&str, ArrayRef)>) -> Vec<u8> {
    let columns = columns.into_iter().map(|(name, array)| (name, array, true));
    let batch = RecordBatch::try_from_iter_with_nullable(columns).unwrap();
    snowmock_storage::stage::write_parquet(&batch).unwrap()
}

/// A row of values of simple types, and one of NULLs.
fn types() -> Vec<u8> {
    let decimals = Decimal128Array::from(vec![Some(1250), None]);
    let in_utc = TimestampMicrosecondArray::from(vec![Some(MICROS), None]).with_timezone("UTC");
    file(vec![
        (
            "u64",
            Arc::new(UInt64Array::from(vec![Some(1 << 63), None])),
        ),
        ("f32", Arc::new(Float32Array::from(vec![Some(0.1), None]))),
        ("whole", Arc::new(Float64Array::from(vec![Some(3.0), None]))),
        (
            "dec",
            Arc::new(decimals.with_precision_and_scale(10, 2).unwrap()),
        ),
        ("s", Arc::new(StringArray::from(vec![Some("x"), None]))),
        ("date", Arc::new(Date32Array::from(vec![Some(20812), None]))),
        (
            "time_us",
            Arc::new(Time64MicrosecondArray::from(vec![
                Some(3_723_500_000),
                None,
            ])),
        ),
        (
            "ts_us",
            Arc::new(TimestampMicrosecondArray::from(vec![Some(MICROS), None])),
        ),
        ("ts_utc", Arc::new(in_utc)),
        (
            "ts_ns",
            Arc::new(TimestampNanosecondArray::from(vec![
                Some(MICROS * 1000),
                None,
            ])),
        ),
        (
            "bin",
            Arc::new(BinaryArray::from(vec![Some(b"ab".as_slice()), None])),
        ),
        ("b", Arc::new(BooleanArray::from(vec![Some(true), None]))),
    ])
}

/// The columns `id`, `l` (a list), `s` (a struct with a struct) and `m` (a map).
fn nested() -> Vec<u8> {
    let mut l = ListBuilder::new(Int64Builder::new());
    l.append_null();
    l.append(true);
    l.append_value([None]);
    l.append_value([Some(1), None, Some(3)]);
    let inner = StructArray::new(
        vec![Field::new("i", DataType::Int64, true)].into(),
        vec![Arc::new(Int64Array::from(vec![None, None, None, Some(5)]))],
        Some(vec![false, false, true, true].into()),
    );
    let x = Int64Array::from(vec![None, Some(1), Some(1), None]);
    let s = StructArray::new(
        vec![
            Field::new("x", DataType::Int64, true),
            Field::new("O", inner.data_type().clone(), true),
        ]
        .into(),
        vec![Arc::new(x), Arc::new(inner)],
        Some(vec![false, true, true, true].into()),
    );
    let mut m = MapBuilder::new(None, StringBuilder::new(), Int64Builder::new());
    m.append(false).unwrap();
    m.append(true).unwrap();
    m.keys().append_value("a");
    m.values().append_null();
    m.append(true).unwrap();
    m.keys().append_value("k2");
    m.values().append_value(2);
    m.keys().append_value("k1");
    m.values().append_value(1);
    m.append(true).unwrap();
    file(vec![
        ("id", Arc::new(Int64Array::from(vec![1, 2, 3, 4]))),
        ("l", Arc::new(l.finish())),
        ("s", Arc::new(s)),
        ("m", Arc::new(m.finish())),
    ])
}

fn staged() -> Fixture {
    let f = Fixture::new();
    f.run("create stage p file_format = (type = parquet)");
    f.run("create file format logical type = parquet use_logical_type = true");
    f.run("create file format hex type = parquet binary_as_text = false");
    f.run("create file format fast type = parquet use_vectorized_scanner = true");
    f.put_bytes("PUT file:///t @p/types", "t.parquet", types());
    f.put_bytes("PUT file:///n @p/nested", "n.parquet", nested());
    f
}

const RECORDS: [&str; 4] = [
    r#"{"id":1}"#,
    r#"{"id":2,"l":[],"m":null,"s":{"x":1}}"#,
    r#"{"id":3,"l":[null],"m":{"key_value":[{"key":"a"}]},"s":{"O":null,"x":1}}"#,
    r#"{"id":4,"l":[1,null,3],"m":{"key_value":[{"key":"k2","value":2},{"key":"k1","value":1}]},"s":{"O":{"i":5}}}"#,
];

fn column(rows: &[Vec<String>], at: usize) -> Vec<&str> {
    rows.iter().map(|row| row[at].as_str()).collect()
}

#[test]
fn a_record_is_a_value() {
    let f = staged();
    let sql = "select to_json($1), $1:l is null, $1:m is null, $1:s.\"O\" is null \
               from @p/nested order by $1:id::int";
    let rows = f.texts(sql);
    assert_eq!(column(&rows, 0), RECORDS);
    let (yes, no) = ("Boolean(true)", "Boolean(false)");
    assert_eq!(column(&rows, 1), [yes, no, no, no]);
    assert_eq!(column(&rows, 2), [yes, no, no, no]);
    assert_eq!(column(&rows, 3), [yes, yes, no, no]);

    // Times and timestamps that aren't in UTC are the numbers of the file.
    let simple = "{\"b\":true,\"bin\":\"ab\",\"date\":\"2026-12-25\",\"dec\":12.5,\
                  \"f32\":1.000000014901161e-01,\"s\":\"x\",\"time_us\":3723500000,\
                  \"ts_ns\":1798178828123456000,\"ts_us\":1798178828123456,\
                  \"ts_utc\":\"2026-12-25 06:07:08.123\",\"u64\":9223372036854775808,\
                  \"whole\":3.000000000000000e+00}";
    let sql = "select to_json($1) from @p/types order by metadata$file_row_number";
    assert_eq!(f.texts(sql), [[simple], ["null"]]);
}

#[test]
fn a_path_reads_nested_columns() {
    let f = staged();
    let sql = "select $1:s.x, $1:l[2]::int, $1:m.key_value[0].key::varchar, metadata$filename \
               from @p/nested where $1:id::int in (2, 4) order by $1:id::int";
    let nulls = ["NULL", "NULL"];
    let file = "nested/n.parquet";
    assert_eq!(
        f.texts(sql),
        [["1", nulls[0], nulls[1], file], ["NULL", "3", "k2", file]]
    );
    assert_eq!(f.texts("select count(*) from @p"), [["6"]]);
    let sql = "select $1:id::int, f.value::int from @p/nested, lateral flatten(input => $1:l) f \
               where f.value::int = 3";
    assert_eq!(f.error(sql).code, "002028");
    let sql = "select n.$1:id::int, f.value::int from @p/nested n, \
               lateral flatten(input => n.$1:l) f where f.value::int = 3";
    assert_eq!(f.texts(sql), [["4", "3"]]);
}

#[test]
fn the_file_format_says_how_values_are_read() {
    let f = staged();
    let one = |item: &str, format: &str| {
        let sql = format!(
            "select {item}::varchar from @p/types (file_format => {format}) \
             where metadata$file_row_number = 1"
        );
        f.svc.execute(&f.token, &sql).map_err(|e| e.error.code)
    };
    let text = |item: &str, format: &str| one(item, format).unwrap().rows[0][0].clone();
    assert_eq!(text("$1:bin", "hex"), Value::text("6162"));
    // This scanner gives other values.
    assert_eq!(one("$1:s", "fast").unwrap_err(), "SNOWMOCK-0001");
    let columns = vec![(
        "ts",
        Arc::new(TimestampMicrosecondArray::from(vec![MICROS, 0])) as ArrayRef,
    )];
    f.put_bytes("PUT file:///n @p/plain", "n.parquet", file(columns));
    let sql = "select $1:ts::varchar, $1:ts::timestamp_ntz \
               from @p/plain (file_format => logical) order by metadata$file_row_number desc";
    assert_eq!(
        column(&f.texts(sql), 0),
        ["1970-01-01 00:00:00.000", "2026-12-25 06:07:08.123"]
    );
    let e = f.error("select $2 from @p");
    assert_eq!((e.code.as_str(), e.sqlstate.as_str()), ("002019", "0A000"));
    assert!(e.message.contains("PARQUET file format"), "{}", e.message);
    f.put("PUT file:///a.csv @s", "a.csv", "1\n");
    let e = f.error("select count(*) from @s (file_format => hex)");
    assert_eq!(e.code, "100152");
    assert!(e.message.ends_with("line 0, column "), "{}", e.message);
}

/// Recorded on 2026-12-26, with the session in Los Angeles.
#[test]
fn dates_times_and_bytes_keep_their_types() {
    let f = staged();
    f.run("alter session set timezone = 'America/Los_Angeles'");
    f.run("create file format typed type = parquet use_logical_type = true binary_as_text = false");
    let values = |item: &str, format: &str| {
        let sql = format!(
            "select {item} from @p/types (file_format => {format}) \
             where metadata$file_row_number = 1"
        );
        let out = f.svc.execute(&f.token, &sql).map_err(|e| e.error);
        out.map(|out| out.rows[0].clone())
    };
    f.run("create file format plain type = parquet");
    let columns = ["date", "time_us", "ts_us", "ts_utc", "bin"];
    let of = |call: &dyn Fn(&str) -> String| columns.map(call).join(", ");
    let kinds = of(&|c| format!("typeof($1:{c})"));
    let texts = of(&|c| format!("$1:{c}::varchar"));
    for (format, kind, text) in [
        (
            "plain",
            ["DATE", "INTEGER", "INTEGER", "TIMESTAMP_NTZ", "VARCHAR"],
            [
                "2026-12-25",
                "3723500000",
                "1798178828123456",
                "2026-12-25 06:07:08.123",
                "ab",
            ],
        ),
        (
            "typed",
            ["DATE", "TIME", "TIMESTAMP_NTZ", "TIMESTAMP_LTZ", "BINARY"],
            [
                "2026-12-25",
                "01:02:03",
                "2026-12-25 06:07:08.123",
                "2026-12-24 22:07:08.123 -0800",
                "6162",
            ],
        ),
    ] {
        assert_eq!(values(&kinds, format).unwrap(), kind.map(Value::text));
        assert_eq!(values(&texts, format).unwrap(), text.map(Value::text));
        // Only its own type takes a date, and only timestamps a timestamp.
        for (item, ty) in [("date", "TIMESTAMP_NTZ"), ("ts_utc", "DATE")] {
            let e = values(&format!("$1:{item}::{ty}"), format).unwrap_err();
            assert_eq!(e.code, "100071", "{}", e.message);
            let value = if item == "date" { text[0] } else { text[3] };
            let message = format!("Failed to cast variant value \"{value}\" to {ty}");
            assert!(e.message.contains(&message), "{}", e.message);
        }
        let ts = text[3].trim_end_matches(" -0800");
        assert_eq!(
            values(
                "$1:ts_utc::timestamp_ntz::varchar, $1:ts_utc::timestamp_ltz::varchar, \
                 $1:date > '2026-01-01'",
                format
            )
            .unwrap(),
            [
                Value::text(ts),
                Value::text(format!("{ts} -0800")),
                Value::Boolean(true)
            ]
        );
    }
    assert_eq!(
        values("$1:bin::binary", "typed").unwrap(),
        [Value::Binary(b"ab".to_vec())]
    );
    // All digits are there.
    let digits = values("to_char($1:ts_utc::timestamp_ltz, 'FF6')", "typed").unwrap();
    assert_eq!(digits, [Value::text("123456")]);
    // The same values from a table, loaded by path and as a whole record.
    f.run("create table v (r variant, d variant, t variant)");
    f.run("COPY INTO v FROM (SELECT $1, $1:date, $1:ts_utc FROM @p/types) FILE_FORMAT = (FORMAT_NAME = typed)");
    let sql = "select typeof(r:time_us), typeof(r:bin), typeof(d), typeof(t), t::varchar from v \
               where d is not null";
    let row = [
        "TIME",
        "BINARY",
        "DATE",
        "TIMESTAMP_LTZ",
        "2026-12-24 22:07:08.123 -0800",
    ];
    assert_eq!(f.texts(sql), [row]);
    // Bytes that are computed go to a BINARY column too.
    f.run("create table b (b binary)");
    for item in ["($1:bin)::binary", "iff(true, $1:bin::binary, null)"] {
        f.run("truncate table b");
        f.run(&format!(
            "COPY INTO b FROM (SELECT {item} FROM @p/types) FILE_FORMAT = (FORMAT_NAME = typed) \
             FORCE = TRUE"
        ));
        let rows = f.run("select b from b where b is not null").rows;
        assert_eq!(rows, [[Value::Binary(b"ab".to_vec())]], "{item}");
    }
    f.run("create table short (b binary(1))");
    let sql = "COPY INTO short FROM (SELECT ($1:bin)::binary FROM @p/types) \
               FILE_FORMAT = (FORMAT_NAME = typed)";
    assert_eq!(f.error(sql).code, "100145");
}

#[test]
fn copy_loads_whole_records() {
    let f = staged();
    let parquet = "FILE_FORMAT = (TYPE = PARQUET)";
    f.run("create table v (v variant)");
    let out = f.run(&format!("COPY INTO v FROM @p/nested {parquet}"));
    assert_eq!(out.rows[0][2], number(4));
    let rows = f.texts("select to_json(v) from v order by v:id::int");
    assert_eq!(column(&rows, 0), RECORDS);
    // A record of NULLs is JSON null.
    f.run("create or replace table v (v variant)");
    f.run(&format!("COPY INTO v FROM @p/types {parquet}"));
    let sql = "select count(*) from v where v is not null and is_null_value(v)";
    assert_eq!(f.texts(sql), [["1"]]);

    f.run("create table two (a variant, b variant)");
    f.run("create table o (o object)");
    let copy = |t: &str| f.error(&format!("COPY INTO {t} FROM @p/nested {parquet}"));
    assert_eq!(copy("two").code, "002019");
    assert_eq!(copy("t").code, "002019");
    assert_eq!(copy("o").code, "SNOWMOCK-0001");
}

#[test]
fn copy_computes_expressions_over_records() {
    let f = staged();
    let parquet = "FILE_FORMAT = (TYPE = PARQUET)";
    f.run("create table n (id number, l array, s object, m variant, x varchar, f varchar)");
    f.run(&format!(
        "COPY INTO n FROM (SELECT $1:id, $1:l, $1:s, $1:m, $1:s.x::int + 1, METADATA$FILENAME \
         FROM @p/nested) {parquet}"
    ));
    let sql = "select id, to_json(l), to_json(s), m:key_value[0].key::varchar, x, f \
               from n order by id";
    let file = "nested/n.parquet";
    let null = "NULL";
    assert_eq!(
        f.texts(sql),
        [
            ["1", null, null, null, null, file],
            ["2", "[]", r#"{"x":1}"#, null, "2", file],
            ["3", "[null]", r#"{"O":null,"x":1}"#, "a", "2", file],
            ["4", "[1,null,3]", r#"{"O":{"i":5}}"#, "k2", null, file],
        ]
    );
    // The same columns by name; those that aren't semi-structured beside them.
    f.run("truncate table n");
    f.run(&format!(
        "COPY INTO n FROM @p/nested {parquet} MATCH_BY_COLUMN_NAME = CASE_INSENSITIVE"
    ));
    let sql =
        "select id, to_json(l), to_json(s), m is null, x from n where id in (1, 4) order by id";
    assert_eq!(
        f.texts(sql),
        [
            ["1", null, null, "Boolean(true)", null],
            [
                "4",
                "[1,null,3]",
                r#"{"O":{"i":5}}"#,
                "Boolean(false)",
                null
            ],
        ]
    );
    // A nested column that isn't read is in no one's way.
    f.run(&format!(
        "COPY INTO t (id) FROM (SELECT $1:id FROM @p/nested) {parquet}"
    ));
    assert_eq!(f.texts("select sum(id) from t"), [["10"]]);
    f.run("create table u (a varchar, b number)");
    f.run(&format!(
        "COPY INTO u FROM (SELECT UPPER($1:s::varchar), $1:dec::number(10, 2) * 2 FROM @p/types) {parquet}"
    ));
    assert_eq!(
        f.texts("select * from u where a is not null"),
        [["X", "25"]]
    );
}

#[test]
fn a_value_keeps_its_kind_in_a_variant_column() {
    let f = staged();
    f.run("create table k (u64 variant, dec variant, s variant, b variant, date variant)");
    f.run(
        "COPY INTO k FROM @p/types FILE_FORMAT = (TYPE = PARQUET) \
         MATCH_BY_COLUMN_NAME = CASE_INSENSITIVE",
    );
    let sql = "select typeof(u64), typeof(dec), typeof(s), typeof(b), date::date::varchar from k \
               where u64 is not null";
    assert_eq!(
        f.texts(sql),
        [["INTEGER", "DECIMAL", "VARCHAR", "BOOLEAN", "2026-12-25"]]
    );
}

#[test]
fn columns_that_are_not_read_as_values_are_in_no_ones_way() {
    let f = staged();
    let all = "u64 variant, s variant, bin binary, ts_utc timestamp_ltz";
    f.run(&format!("create table w ({all})"));
    let logical = "FILE_FORMAT = (TYPE = PARQUET USE_LOGICAL_TYPE = TRUE BINARY_AS_TEXT = FALSE)";
    let by_name =
        format!("COPY INTO w FROM @p/types {logical} MATCH_BY_COLUMN_NAME = CASE_INSENSITIVE");
    f.run(&by_name);
    let by_item = format!(
        "COPY INTO w FROM (SELECT $1:u64, $1:s::VARIANT, $1:bin, $1:ts_utc FROM @p/types) \
         {logical} FORCE = TRUE"
    );
    f.run(&by_item);
    let sql = "select typeof(u64), typeof(s), bin, ts_utc from w where s is not null";
    let rows = f.run(sql).rows;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0], rows[1]);
    let ts = Value::TimestampLtz(i128::from(MICROS) * 1000);
    let kinds = [Value::text("INTEGER"), Value::text("VARCHAR")];
    assert_eq!([&rows[0][..2], &rows[0][3..]], [&kinds[..], &[ts][..]]);
    assert_eq!(f.texts("select count(*) from w where s is null"), [["2"]]);
}

#[test]
fn the_vectorized_scanner_reads_plain_columns() {
    let f = staged();
    f.run("create table w (s variant, dec variant, bin variant)");
    let fast = "FILE_FORMAT = (TYPE = PARQUET USE_VECTORIZED_SCANNER = TRUE)";
    let sql = "select s, dec, bin, typeof(s) from w order by s is null, is_null_value(s)";
    f.run(&format!(
        "COPY INTO w FROM (SELECT $1:s, $1:dec, $1:bin FROM @p/types) {fast}"
    ));
    let null = "NULL";
    let first = ["\"x\"", "12.5", "\"6162\"", "VARCHAR"];
    assert_eq!(f.texts(sql), [first, [null, null, null, null]]);
    // By name, NULL is JSON null (recorded).
    f.run("truncate table w");
    f.run(&format!(
        "COPY INTO w FROM @p/types {fast} MATCH_BY_COLUMN_NAME = CASE_INSENSITIVE"
    ));
    assert_eq!(
        f.texts(sql),
        [first, ["null", "null", "null", "NULL_VALUE"]]
    );
    f.run("create table l (l variant)");
    for copy in [
        format!("COPY INTO l FROM (SELECT $1:l FROM @p/nested) {fast}"),
        format!("COPY INTO l FROM @p/nested {fast}"),
    ] {
        assert_eq!(f.error(&copy).code, "SNOWMOCK-0001", "{copy}");
    }
    let count = "select count(*) from @p/types (file_format => fast)";
    assert_eq!(f.texts(count), [["2"]]);
}

#[test]
fn only_the_keys_that_are_read_are_built() {
    let f = staged();
    // `bad` can't be a value, so a record that has it fails.
    let bytes = BinaryArray::from(vec![Some(b"\xff".as_slice()), None]);
    let columns: Vec<(&str, ArrayRef)> = vec![
        ("s", Arc::new(StringArray::from(vec![Some("x"), None]))),
        (
            "u64",
            Arc::new(UInt64Array::from(vec![Some(1 << 63), None])),
        ),
        ("bad", Arc::new(bytes)),
    ];
    f.put_bytes("PUT file:///b @p/bad", "b.parquet", file(columns));
    let from = "from @p/bad t";
    let one = [["x"]];
    let whole = "100146";
    for item in [
        "$1:s::varchar",
        "t.$1:s::varchar",
        "$1['s']::varchar",
        "get($1, 's')::varchar",
        "coalesce($1:s::varchar, $1:u64::varchar)",
        "iff(t.$1:u64::varchar > '1', $1:s::varchar, 'no')",
    ] {
        let sql = format!("select {item} {from} where $1:u64 is not null");
        assert_eq!(f.texts(&sql), one, "{item}");
    }
    assert_eq!(
        f.texts(&format!(
            "select $1:s::varchar {from} where $1:s is not null"
        )),
        one
    );
    for item in [
        "$1",
        "$1:s, $1",
        "$1:bad",
        "to_json($1)",
        "object_keys($1)",
        "get_path($1, 's')",
        "$1[t.$1:s::varchar]",
    ] {
        let e = f.error(&format!("select {item} {from}"));
        assert_eq!(e.code, whole, "{item}: {}", e.message);
    }
    let sql = "select f.key from @p/bad t, \
               lateral flatten(input => t.$1) f";
    assert!(f.error(sql).message.contains("Invalid UTF8"));

    f.run("create table k (s varchar, l variant)");
    let logical = "FILE_FORMAT = (TYPE = PARQUET)";
    f.run(&format!(
        "COPY INTO k (s) FROM (SELECT UPPER($1:s::VARCHAR) FROM @p/bad) {logical}"
    ));
    assert_eq!(f.texts("select s from k where s is not null"), [["X"]]);
    let all =
        format!("COPY INTO k (l) FROM (SELECT TO_JSON($1) FROM @p/bad) {logical} FORCE = TRUE");
    assert!(f.error(&all).message.contains("Invalid UTF8"));
}

#[test]
fn a_record_without_the_keys_that_are_read_is_still_a_row() {
    let f = staged();
    assert_eq!(
        f.texts("select count(*) from @p/types where $1:nope is null"),
        [["2"]]
    );
    let sql = "select $1:nope, $1:id::int from @p/nested order by 2";
    let rows = f.texts(sql);
    assert_eq!(column(&rows, 0), ["NULL"; 4]);
    assert_eq!(column(&rows, 1), ["1", "2", "3", "4"]);
}

#[test]
fn infer_schema_fails_for_a_listed_file_that_is_gone() {
    let f = Fixture::new();
    f.run("create stage p");
    f.run("create file format pq type = parquet");
    let id = || {
        file(vec![(
            "id",
            Arc::new(Int64Array::from(vec![1])) as ArrayRef,
        )])
    };
    f.put_bytes("PUT file:///a @p/i", "a.parquet", id());
    let files = f.svc.stages.list("named").unwrap();
    f.svc.stages.remove_bytes(&files[0].key).unwrap();
    let sql = "SELECT * FROM TABLE(INFER_SCHEMA(LOCATION => '@p/i', FILE_FORMAT => 'pq'))";
    assert_eq!(f.error(sql).code, "091016");
}

/// One column of the file loaded into a column of `ty`: the value, or the
/// error's code and message.
fn loaded(f: &Fixture, column: &str, ty: &str, options: &str) -> String {
    f.run(&format!("create or replace table one (\"{column}\" {ty})"));
    let copy = format!(
        "copy into one from @p/types file_format = (type = parquet {options}) \
         match_by_column_name = case_insensitive force = true"
    );
    match f.run_bound(&copy, &[]) {
        Ok(_) => {
            let text =
                format!("select \"{column}\"::varchar from one where \"{column}\" is not null");
            f.texts(&text).concat().concat()
        }
        Err(e) => format!("{} {}", e.code, e.message),
    }
}

/// Bytes of the size that the engine holds a timestamp in, such as a UUID, are bytes.
#[test]
fn a_uuid_in_a_file_is_no_timestamp() {
    let f = Fixture::new();
    f.run("create stage p file_format = (type = parquet)");
    for size in [16, 17] {
        let bytes = vec![0x80_u8; size];
        let one = std::iter::once(bytes.clone());
        let column = Arc::new(FixedSizeBinaryArray::try_from_iter(one).unwrap()) as ArrayRef;
        f.put_bytes(
            "PUT file:///u @p/types OVERWRITE = TRUE",
            "t.parquet",
            file(vec![("u", column)]),
        );
        let hex = "80".repeat(size);
        for ty in ["binary", "varchar"] {
            assert_eq!(loaded(&f, "u", ty, "binary_as_text = false"), hex, "{ty}");
            // 16 of them are no text: a `UUID` is unloaded so (recorded 2026-12-31).
            if size == 16 {
                assert_eq!(loaded(&f, "u", ty, ""), hex, "{ty}");
            }
        }
        for ty in [
            "date",
            "timestamp_ntz",
            "timestamp_ltz",
            "timestamp_tz",
            "time",
        ] {
            let refused = loaded(&f, "u", ty, "binary_as_text = false");
            assert!(refused.contains(&hex), "{ty}: {refused}");
            assert!(!refused.contains(&format!("{hex}.")), "{ty}: {refused}");
        }
    }
}

/// With `BINARY_AS_TEXT = FALSE` bytes of any size are no number and no time, as those of
/// a `UUID` aren't: their hexadecimal digits are not read as one (recorded 2026-12-31,
/// #1571).
#[test]
fn bytes_in_a_file_are_no_number() {
    let f = Fixture::new();
    f.run("create stage p file_format = (type = parquet)");
    let column = Arc::new(BinaryArray::from_iter([Some(&[0x12_u8, 0x34][..]), None])) as ArrayRef;
    f.put_bytes(
        "PUT file:///u @p/types",
        "t.parquet",
        file(vec![("u", column)]),
    );
    for (ty, to) in [
        ("number", "FIXED"),
        ("float", "REAL"),
        ("boolean", "BOOLEAN"),
        ("date", "DATE"),
        ("time", "TIME"),
        ("timestamp_ntz", "TIMESTAMP_NTZ"),
        ("timestamp_ltz", "TIMESTAMP_LTZ"),
        ("timestamp_tz", "TIMESTAMP_TZ"),
    ] {
        let want = format!("100071 Failed to cast variant value \"1234\" to {to}");
        assert_eq!(loaded(&f, "u", ty, "binary_as_text = false"), want, "{ty}");
    }
    for ty in ["binary", "varchar"] {
        assert_eq!(
            loaded(&f, "u", ty, "binary_as_text = false"),
            "1234",
            "{ty}"
        );
    }
    // As a transformation picks it, with and without a cast.
    f.run("create table one_number (n number)");
    for select in ["$1:u", "$1:u::number"] {
        let copy = format!(
            "copy into one_number from (select {select} from @p/types) \
             file_format = (type = parquet binary_as_text = false) force = true"
        );
        let error = f.run_bound(&copy, &[]).map(|_| ()).unwrap_err();
        assert_eq!(
            format!("{} {}", error.code, error.message),
            "100071 Failed to cast variant value \"1234\" to FIXED",
            "{select}"
        );
    }
}

/// `USE_VECTORIZED_SCANNER = TRUE` reads bytes as bytes whatever `BINARY_AS_TEXT` says, for a
/// column that goes to its target as it is too (recorded 2026-12-31, #1587).
#[test]
fn the_vectorized_scanner_reads_no_text_from_bytes() {
    let f = Fixture::new();
    f.run("create stage p file_format = (type = parquet)");
    let column = Arc::new(BinaryArray::from_iter([Some(b"12".as_slice()), None])) as ArrayRef;
    f.put_bytes(
        "PUT file:///u @p/types",
        "t.parquet",
        file(vec![("u", column)]),
    );
    for options in ["", "binary_as_text = true", "binary_as_text = false"] {
        let options = format!("use_vectorized_scanner = true {options}");
        let want = "100071 Failed to cast variant value \"3132\" to FIXED";
        assert_eq!(loaded(&f, "u", "number", &options), want, "{options}");
        for ty in ["varchar", "binary"] {
            assert_eq!(loaded(&f, "u", ty, &options), "3132", "{options} {ty}");
        }
    }
    // Without it the bytes are text.
    assert_eq!(loaded(&f, "u", "number", ""), "12");
}

/// How Snowflake reads 16 bytes in a struct isn't recorded, so they are text as other bytes are.
#[test]
fn sixteen_bytes_in_a_struct_stay_text() {
    let f = Fixture::new();
    f.run("create stage p file_format = (type = parquet)");
    let one = std::iter::once(b"abcdefghijklmnop".to_vec());
    let column = Arc::new(FixedSizeBinaryArray::try_from_iter(one).unwrap()) as ArrayRef;
    let field = Field::new("u", column.data_type().clone(), true);
    let outer = StructArray::from(vec![(Arc::new(field), column.clone())]);
    f.put_bytes(
        "PUT file:///u @p/types",
        "t.parquet",
        file(vec![("s", Arc::new(outer)), ("u", column)]),
    );
    let read = "select $1:s:u::varchar, $1:u::varchar from @p/types";
    let hex = "6162636465666768696A6B6C6D6E6F70";
    assert_eq!(f.texts(read), [["abcdefghijklmnop", hex]]);
    assert_eq!(
        loaded(&f, "s", "variant", ""),
        "{\"u\":\"abcdefghijklmnop\"}"
    );
}

/// A column that goes to a typed column is converted as a `VARIANT` value of
/// it is (recorded 2026-12-26).
#[test]
fn a_typed_column_takes_what_a_variant_would() {
    let f = staged();
    for (column, ty, value, to) in [
        ("u64", "boolean", "9223372036854775808", "BOOLEAN"),
        ("whole", "boolean", "3.0", "BOOLEAN"),
        ("dec", "boolean", "12.5", "BOOLEAN"),
        ("whole", "date", "3.0", "DATE"),
        ("dec", "time", "12.5", "TIME"),
        ("u64", "binary", "9223372036854775808", "BINARY"),
        ("b", "binary", "true", "BINARY"),
        ("date", "timestamp_ntz", "\"2026-12-25\"", "TIMESTAMP_NTZ"),
        ("date", "timestamp_ltz", "\"2026-12-25\"", "TIMESTAMP_LTZ"),
        ("ts_us", "date", "\"2026-12-25 06:07:08.123\"", "DATE"),
        ("ts_utc", "date", "\"2026-12-25 06:07:08.123\"", "DATE"),
    ] {
        let want = format!("100071 Failed to cast variant value {value} to {to}");
        let got = loaded(&f, column, ty, "use_logical_type = true");
        assert_eq!(got, want, "{column} into {ty}");
    }
}

/// Text of a float and of a timestamp in a `VARCHAR` column.
#[test]
fn a_varchar_column_gets_the_text_of_the_value() {
    let f = staged();
    for (column, options, want) in [
        ("whole", "", "3"),
        ("f32", "", "0.1000000015"),
        ("dec", "", "12.5"),
        (
            "ts_us",
            "use_logical_type = true",
            "2026-12-25 06:07:08.123",
        ),
        ("ts_utc", "", "2026-12-25 06:07:08.123"),
        (
            "ts_utc",
            "use_logical_type = true",
            "2026-12-24 22:07:08.123 -0800",
        ),
        ("time_us", "use_logical_type = true", "01:02:03"),
    ] {
        assert_eq!(
            loaded(&f, column, "varchar", options),
            want,
            "{column} {options}"
        );
    }
}

#[test]
fn use_logical_type_gives_a_timestamp_in_utc_the_time_of_the_zone() {
    let f = staged();
    let ntz = |options| loaded(&f, "ts_utc", "timestamp_ntz(3)", options);
    assert_eq!(ntz(""), "2026-12-25 06:07:08.123");
    assert_eq!(ntz("use_logical_type = true"), "2026-12-24 22:07:08.123");
}

/// A number is seconds since 1970 as a timestamp, and a `TIMESTAMP_NTZ` shows
/// them in the session's zone (recorded 2026-12-26).
#[test]
fn a_whole_number_is_seconds_as_a_timestamp() {
    let f = Fixture::new();
    f.run("create stage p file_format = (type = parquet)");
    let n = Arc::new(Int64Array::from(vec![1])) as ArrayRef;
    let big = Arc::new(Int64Array::from(vec![1_766_642_828_123])) as ArrayRef;
    let far = Arc::new(Int64Array::from(vec![10_000_000_000])) as ArrayRef;
    f.put_bytes(
        "PUT file:///t @p/types",
        "t.parquet",
        file(vec![("n", n), ("big", big), ("far", far)]),
    );
    assert_eq!(
        loaded(&f, "n", "timestamp_ntz(0)", ""),
        "1969-12-31 16:00:01.000"
    );
    let ltz = loaded(&f, "n", "timestamp_ltz(0)", "");
    assert_eq!(ltz, "1969-12-31 16:00:01.000 -0800");
    let refused = loaded(&f, "big", "timestamp_ntz", "");
    assert!(refused.starts_with("SNOWMOCK-0001 "), "{refused}");
    // In the year 2286, which 64 bits have no nanoseconds for.
    for ty in ["timestamp_ntz", "timestamp_ltz", "timestamp_tz"] {
        let far = loaded(&f, "far", ty, "");
        assert!(far.starts_with("2286-11-20 09:46:40.000"), "{ty}: {far}");
    }
}

/// The session's formats change neither what is refused nor what snowmock
/// writes itself.
#[test]
fn input_formats_do_not_change_a_converted_value() {
    let f = staged();
    f.run("alter session set binary_input_format = 'UTF-8'");
    let refused = loaded(&f, "b", "binary", "");
    assert_eq!(
        refused,
        "100071 Failed to cast variant value true to BINARY"
    );
    f.run("alter session set timestamp_input_format = 'YYYY-DD-MM HH24:MI:SS.FF'");
    let ntz = loaded(&f, "ts_utc", "timestamp_ntz(3)", "use_logical_type = true");
    assert_eq!(ntz, "2026-12-24 22:07:08.123");
    let ltz = loaded(&f, "ts_utc", "timestamp_ltz(3)", "use_logical_type = true");
    assert_eq!(ltz, "2026-12-24 22:07:08.123 -0800");
}

/// The names and types that `INFER_SCHEMA` lists for the file of [`types`].
fn inferred(f: &Fixture, format: &str) -> Vec<String> {
    let sql = format!(
        "SELECT COLUMN_NAME, TYPE FROM TABLE(INFER_SCHEMA(LOCATION => '@p/types', \
         FILE_FORMAT => '{format}'))"
    );
    f.texts(&sql).iter().map(|row| row.join(" ")).collect()
}

/// Recorded on 2026-12-25 and -26, with a file that pyarrow wrote.
#[test]
fn infer_schema_gives_the_types_that_snowflake_gives() {
    let f = staged();
    f.run("create file format plain type = parquet");
    let expected = |time: &str, ts: &str, utc: &str, ns: &str| {
        [
            "u64 NUMBER(38, 0)".to_string(),
            "f32 REAL".into(),
            "whole REAL".into(),
            "dec NUMBER(10, 2)".into(),
            "s TEXT".into(),
            "date DATE".into(),
            format!("time_us {time}"),
            format!("ts_us {ts}"),
            format!("ts_utc {utc}"),
            format!("ts_ns {ns}"),
            "bin BINARY".into(),
            "b BOOLEAN".into(),
        ]
    };
    let number = "NUMBER(38, 0)";
    assert_eq!(
        inferred(&f, "plain"),
        expected(number, number, "TIMESTAMP_NTZ", number)
    );
    let ntz = "TIMESTAMP_NTZ";
    assert_eq!(
        inferred(&f, "logical"),
        expected("TIME", ntz, "TIMESTAMP_LTZ", ntz)
    );
}

/// Without `USE_LOGICAL_TYPE` a time or timestamp of only the newer logical
/// type is the file's number, and one in UTC is its wall clock (recorded
/// 2026-12-26).
#[test]
fn without_logical_types_a_column_gets_what_the_file_says() {
    let f = staged();
    let micros = MICROS.to_string();
    for column_type in ["number", "varchar"] {
        assert_eq!(
            loaded(&f, "ts_us", column_type, ""),
            micros,
            "{column_type}"
        );
    }
    assert_eq!(loaded(&f, "time_us", "varchar", ""), "3723500000");
    assert_eq!(
        loaded(&f, "time_us", "time", ""),
        "100071 Failed to cast variant value 3723500000 to TIME"
    );
    assert_eq!(
        loaded(&f, "ts_utc", "timestamp_ltz(3)", ""),
        "2026-12-25 06:07:08.123 -0800"
    );
    let on = "use_logical_type = true";
    assert_eq!(loaded(&f, "time_us", "time", on), "01:02:03");
    assert_eq!(
        loaded(&f, "ts_us", "timestamp_ntz(3)", on),
        "2026-12-25 06:07:08.123"
    );
}

#[test]
fn a_boolean_is_one_or_zero_in_a_number_column() {
    let f = staged();
    assert_eq!(loaded(&f, "b", "number", ""), "1");
    assert_eq!(loaded(&f, "b", "float", ""), "1");
}

/// A float or decimal is seconds since 1970 as a timestamp, with its fraction
/// (recorded 2026-12-26).
#[test]
fn a_number_with_a_fraction_is_seconds_as_a_timestamp() {
    let f = Fixture::new();
    f.run("create stage p file_format = (type = parquet)");
    let floats = Float64Array::from(vec![-1.5]);
    let exact = Float64Array::from(vec![1_766_642_828.123_456_7]);
    let decimals = Decimal128Array::from(vec![1_766_642_828_123_456_789]);
    let tiny = Decimal128Array::from(vec![1]);
    let nan = Float64Array::from(vec![f64::NAN]);
    let columns: Vec<(&str, ArrayRef)> = vec![
        ("f", Arc::new(floats)),
        ("exact", Arc::new(exact)),
        (
            "dec",
            Arc::new(decimals.with_precision_and_scale(38, 9).unwrap()),
        ),
        (
            "tiny",
            Arc::new(tiny.with_precision_and_scale(38, 9).unwrap()),
        ),
        ("nan", Arc::new(nan)),
    ];
    f.put_bytes("PUT file:///t @p/types", "t.parquet", file(columns));
    for (column, ty, want) in [
        ("f", "timestamp_ntz", "1969-12-31 15:59:58.500"),
        ("f", "timestamp_ltz(1)", "1969-12-31 15:59:58.500 -0800"),
        ("exact", "timestamp_ltz", "2025-12-24 22:07:08.123 -0800"),
        ("dec", "timestamp_ltz", "2025-12-24 22:07:08.123 -0800"),
        ("tiny", "timestamp_ntz", "1969-12-31 16:00:00.000"),
    ] {
        assert_eq!(loaded(&f, column, ty, ""), want, "{column} {ty}");
    }
    f.run("create table ns (exact timestamp_ntz, dec timestamp_ntz, tiny timestamp_ntz)");
    f.run("copy into ns from @p/types match_by_column_name = case_insensitive");
    let text = "select to_char(exact, 'SS.FF9'), to_char(dec, 'SS.FF9'), \
                to_char(tiny, 'SS.FF9') from ns";
    assert_eq!(
        f.texts(text),
        [["08.123456717", "08.123456789", "00.000000001"]]
    );
    let refused = loaded(&f, "nan", "timestamp_ntz", "");
    assert!(refused.starts_with("SNOWMOCK-0001 "), "{refused}");
}

/// A list, struct or map in a `VARCHAR` column is its compact JSON (recorded
/// 2026-12-26).
#[test]
fn a_nested_column_is_compact_json_in_a_varchar_column() {
    let f = staged();
    let load = |column: &str, options: &str| {
        f.run(&format!(
            "create or replace table one (id int, \"{column}\" varchar)"
        ));
        f.run(&format!(
            "copy into one from @p/nested file_format = (type = parquet {options}) \
             match_by_column_name = case_insensitive force = true"
        ));
        let sql = format!("select coalesce(\"{column}\", 'NULL') from one order by id");
        f.texts(&sql).concat()
    };
    assert_eq!(load("l", ""), ["NULL", "[]", "[null]", "[1,null,3]"]);
    assert_eq!(
        load("s", ""),
        [
            "NULL",
            r#"{"x":1}"#,
            r#"{"O":null,"x":1}"#,
            r#"{"O":{"i":5}}"#
        ]
    );
    let m = load("m", "");
    assert_eq!(m[0..3], ["NULL", "NULL", r#"{"key_value":[{"key":"a"}]}"#]);
    // The session's output formats count, at any depth.
    f.run("alter session set binary_output_format = 'BASE64'");
    let mut list = ListBuilder::new(BinaryBuilder::new());
    list.append_value([Some(b"ab")]);
    let list = Arc::new(list.finish()) as ArrayRef;
    f.put_bytes("PUT file:///b @p/bin", "b.parquet", file(vec![("b", list)]));
    f.run("create or replace table one (b varchar)");
    f.run(
        "copy into one from @p/bin file_format = (type = parquet binary_as_text = false) \
         match_by_column_name = case_insensitive",
    );
    assert_eq!(f.texts("select b from one"), [[r#"["YWI="]"#]]);
    // As a transformation picks it.
    f.run("create or replace table one (id int, l varchar)");
    f.run("copy into one from (select $1:id, $1:l from @p/nested)");
    assert_eq!(f.texts("select l from one where id = 4"), [["[1,null,3]"]]);
}

/// 0001-01-01, 1600-05-06 07:08:09.123456 and 9999-12-31 23:59:59.999999 in microseconds.
const FAR: [i64; 3] = [
    -62_135_596_800_000_000,
    -11_665_183_910_876_544,
    253_402_300_799_999_999,
];

/// Recorded 2026-12-28, with files of these values that pyarrow wrote (#968).
#[test]
fn far_timestamps_of_a_file() {
    let f = Fixture::new();
    f.run("alter session set timezone = 'America/Los_Angeles'");
    let us = TimestampMicrosecondArray::from(FAR.to_vec());
    f.put_bytes(
        "put file:///f @s/f",
        "f",
        file(vec![
            ("wall", Arc::new(us.clone())),
            ("utc", Arc::new(us.with_timezone("UTC"))),
        ]),
    );
    let format = "'YYYY-MM-DD HH24:MI:SS.FF9";
    let wall = [
        "0001-01-01 00:00:00.000000000",
        "1600-05-06 07:08:09.123456000",
        "9999-12-31 23:59:59.999999000",
    ];
    let instant = [
        "0000-12-31 16:07:02.000000000 -0752",
        "1600-05-05 23:15:11.123456000 -0752",
        "9999-12-31 15:59:59.999999000 -0800",
    ];
    // The offset has whole minutes, and the clock follows it.
    let zoned = [
        "0000-12-31 16:08:00.000000000 -0752",
        "1600-05-05 23:16:09.123456000 -0752",
        "9999-12-31 15:59:59.999999000 -0800",
    ];
    for (logical, column, ty, zone, want) in [
        (true, "wall", "timestamp_ntz", "", wall),
        (false, "utc", "timestamp_ntz", "", wall),
        (true, "utc", "timestamp_ltz", " TZHTZM", instant),
        (true, "utc", "timestamp_tz", " TZHTZM", zoned),
    ] {
        f.run(&format!(
            "create or replace file format l type = parquet use_logical_type = {logical}"
        ));
        let from = "from @s/f (file_format => l) order by metadata$file_row_number";
        let read = format!("select to_varchar($1:{column}::{ty}, {format}{zone}') {from}");
        assert_eq!(f.texts(&read), want.map(|text| [text]), "{read}");
        // Loaded into a column, and kept there in a VARIANT.
        for ty in [ty, "variant"] {
            f.run(&format!("create or replace table t ({column} {ty})"));
            f.run(
                "copy into t from @s/f file_format = (format_name = l) \
                 match_by_column_name = case_insensitive",
            );
            let cast = if ty == "variant" {
                "::timestamp_ntz"
            } else {
                ""
            };
            let clock = format!("{format}'");
            let read = format!("select to_varchar({column}{cast}, {clock}) from t order by 1");
            let mut clocks = want.map(|text| [&text[..29]]);
            if ty == "variant" && column == "utc" && logical {
                clocks = instant.map(|text| [&text[..29]]);
            }
            assert_eq!(f.texts(&read), clocks, "{column} {ty}");
        }
    }
}

/// A file can count further than snowmock (#973). Snowflake takes these.
#[test]
fn a_timestamp_past_the_calendar_is_refused() {
    let f = Fixture::new();
    f.run("create table past (w timestamp_ntz)");
    for (name, at) in [("max", i64::MAX), ("min", -i64::MAX)] {
        let array = TimestampMicrosecondArray::from(vec![at]).with_timezone("UTC");
        let put = format!("put file:///{name} @s/{name}");
        f.put_bytes(&put, name, file(vec![("w", Arc::new(array))]));
        for sql in [
            format!("select $1:w from @s/{name} (file_format => p)"),
            format!(
                "copy into past from @s/{name} file_format = (type = parquet) \
                 match_by_column_name = case_insensitive on_error = continue"
            ),
        ] {
            f.run("create or replace file format p type = parquet");
            let error = f.error(&sql);
            assert_eq!(error.code, "SNOWMOCK-0001", "{sql}: {}", error.message);
            let why = "a timestamp more than 246,000 years from 1970";
            assert!(error.message.contains(why), "{sql}: {}", error.message);
        }
    }
}

/// Recorded 2026-12-28: also a year that 64 bits have no nanoseconds for is unloaded with
/// milliseconds, cut towards 1970.
#[test]
fn far_timestamps_into_a_file() {
    let f = Fixture::new();
    f.run(
        "copy into @s/out from (select '9999-12-31 23:59:59.999999999'::timestamp_ntz a, \
         '0001-01-01 00:00:00.0019'::timestamp_ntz b, \
         dateadd(day, 1, '9999-12-31'::timestamp_ntz) c) \
         file_format = (type = parquet) header = true",
    );
    f.run("create file format p type = parquet");
    assert_eq!(
        f.texts(
            "select $1:A::varchar, $1:B::varchar, $1:C::varchar from @s/out (file_format => p)"
        ),
        [[
            "9999-12-31 23:59:59.999",
            "0001-01-01 00:00:00.002",
            "10000-01-01 00:00:00.000"
        ]]
    );
}

/// A timestamp without a zone, as pandas writes one, is its number unless the
/// file format asks for the logical types, and the refusal says so (#1197).
#[test]
fn a_timestamp_read_as_its_number_names_the_option() {
    let f = Fixture::new();
    let column: ArrayRef = Arc::new(TimestampMicrosecondArray::from(vec![Some(MICROS)]));
    f.put_bytes(
        "put file:///tmp/pd.parquet @s/pd",
        "pd.parquet",
        file(vec![("TS", column)]),
    );
    f.run("create table u (ts timestamp_ntz)");
    let copy = |options: &str| {
        format!(
            "copy into u from @s/pd/ file_format = (type = parquet{options}) \
             match_by_column_name = case_insensitive"
        )
    };
    let error = f.error(&copy(""));
    assert_eq!(error.code, "SNOWMOCK-0001", "{error:?}");
    assert!(
        error.message.contains("USE_LOGICAL_TYPE = TRUE"),
        "{}",
        error.message
    );
    // With the option the number is no timestamp's: the hint would not help.
    let whole: ArrayRef = Arc::new(Int64Array::from(vec![Some(MICROS)]));
    f.put_bytes(
        "put file:///tmp/n.parquet @s/n",
        "n.parquet",
        file(vec![("TS", whole)]),
    );
    let error = f.error(
        "copy into u from @s/n/ file_format = (type = parquet use_logical_type = true) \
         match_by_column_name = case_insensitive",
    );
    assert!(
        !error.message.contains("USE_LOGICAL_TYPE"),
        "{}",
        error.message
    );
    f.run(&copy(" use_logical_type = true"));
}

/// `GET_DDL` writes `NULL_IF = ()` for Parquet and JSON, so their text has to
/// load too.
#[test]
fn a_format_made_from_its_ddl_loads() {
    let f = staged();
    f.run("create file format pq type = parquet null_if = ()");
    f.run("create file format js type = json null_if = ()");
    f.run("create stage j");
    f.put_bytes("PUT file:///j @j", "j.json", b"{\"a\":1}".to_vec());
    for (table, from, format) in [("p1", "@p/types", "pq"), ("j1", "@j", "js")] {
        f.run(&format!("create table {table} (v variant)"));
        f.run(&format!(
            "copy into {table} from {from} file_format = (format_name = {format})"
        ));
    }
    let error = f.error("copy into j1 from @j file_format = (type = json null_if = ('a'))");
    assert_eq!(error.code, "SNOWMOCK-0001", "{error}");
}
