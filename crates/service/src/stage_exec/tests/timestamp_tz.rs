//! `COPY` with `TIMESTAMP_TZ` columns, as recorded on Snowflake 10.44 on 2026-12-26
//! (#221).

use arrow::array::{
    ArrayRef, Date32Array, Int64Array, RecordBatch, StringArray, TimestampMicrosecondArray,
};

use super::*;

/// The table `L` in Los Angeles, and how its rows are shown.
fn fixture() -> Fixture {
    let f = Fixture::new();
    f.run("create table l (id int, tz timestamp_tz, tz3 timestamp_tz(3))");
    f
}

fn shown(f: &Fixture) -> Vec<Vec<String>> {
    let text = |c: &str| format!("to_varchar({c}, 'YYYY-MM-DD HH24:MI:SS.FF9 TZHTZM')");
    let rows = f.texts(&format!(
        "select id, {}, {} from l order by id",
        text("tz"),
        text("tz3")
    ));
    f.run("truncate table l");
    rows
}

#[test]
fn csv_fields_keep_their_offsets() {
    let f = fixture();
    let rows = [
        ("1", "2024-01-02 03:04:05.123456789 +01:00"),
        ("2", "2024-01-02 03:04:05.5"),
        ("3", "2024-07-02"),
        ("4", "1700000000"),
        ("5", "2024-01-02T03:04:05Z"),
        ("6", "\\N"),
        ("7", "2024-03-10 02:30:00"),
    ];
    let lines: Vec<String> = rows.iter().map(|(id, tz)| format!("{id},{tz}")).collect();
    let csv = lines.join("\n");
    f.put("put file:///c.csv @s", "c.csv", &csv);
    let expected = [
        ["1", "2024-01-02 03:04:05.123456789 +0100", "NULL"],
        ["2", "2024-01-02 03:04:05.500000000 -0800", "NULL"],
        ["3", "2024-07-02 00:00:00.000000000 -0700", "NULL"],
        ["4", "2023-11-14 22:13:20.000000000 Z", "NULL"],
        ["5", "2024-01-02 03:04:05.000000000 Z", "NULL"],
        ["6", "NULL", "NULL"],
        ["7", "2024-03-10 02:30:00.000000000 -0700", "NULL"],
    ];
    for source in [
        "@s/c.csv file_format = (type = csv)",
        "@s/c.csv file_format = (type = csv) on_error = continue",
        "(select $1, $2::timestamp_tz from @s/c.csv) file_format = (type = csv)",
    ] {
        f.run(&format!("copy into l (id, tz) from {source} force = true"));
        assert_eq!(shown(&f), expected, "{source}");
    }
}

#[test]
fn a_csv_field_that_is_no_timestamp_is_an_error() {
    let f = fixture();
    let csv = "201,2024-01-02 03:04:05 +01:00\n202,nope\n204,05/06/2024 10:11 +0300\n";
    f.put("put file:///b.csv @s", "b.csv", csv);
    let error = f.error("copy into l (id, tz) from @s/b.csv file_format = (type = csv)");
    assert_eq!(error.code, "100035");
    assert!(
        error.message.starts_with(
            "Timestamp 'nope' is not recognized\n  File 'b.csv', line 2, character 5\n  \
             Row 2, column \"L\"[\"TZ\":2]"
        ),
        "{error}"
    );
    f.run(
        "copy into l (id, tz) from @s/b.csv on_error = continue file_format = \
         (type = csv timestamp_format = 'DD/MM/YYYY HH24:MI TZHTZM')",
    );
    assert_eq!(
        shown(&f),
        [["204", "2024-06-05 10:11:00.000000000 +0300", "NULL"]]
    );
}

/// A number is an instant in the session's zone, and a string of digits one in UTC.
#[test]
fn json_values_are_read_like_a_variant() {
    let f = fixture();
    let json = r#"{"id":11,"tz":"2024-01-02 03:04:05.123456789 +01:00","tz3":1700000000}
{"id":12,"tz":"2024-01-02 03:04:05","tz3":"1700000000123"}
{"id":13,"tz3":1700000000.5}"#;
    f.put("put file:///j.json @s", "j.json", json);
    for source in [
        "@s/j.json file_format = (type = json) match_by_column_name = case_insensitive",
        "(select $1:id, $1:tz, $1:tz3 from @s/j.json) file_format = (type = json)",
    ] {
        f.run(&format!("copy into l from {source} force = true"));
        assert_eq!(
            shown(&f),
            [
                [
                    "11",
                    "2024-01-02 03:04:05.123456789 +0100",
                    "2023-11-14 14:13:20.000000000 -0800"
                ],
                [
                    "12",
                    "2024-01-02 03:04:05.000000000 -0800",
                    "2023-11-14 22:13:20.123000000 Z"
                ],
                ["13", "NULL", "2023-11-14 14:13:20.500000000 -0800"],
            ],
            "{source}"
        );
    }
}

fn put_parquet(f: &Fixture, name: &str, tz: ArrayRef, tz3: ArrayRef) {
    let ids: ArrayRef = Arc::new(Int64Array::from(vec![31, 32, 33, 34]));
    let batch = RecordBatch::try_from_iter([("id", ids), ("tz", tz), ("tz3", tz3)]).unwrap();
    let bytes = snowmock_storage::stage::write_parquet(&batch).unwrap();
    f.put_bytes(&format!("put file:///{name} @s"), name, bytes);
}

#[test]
fn parquet_timestamps_take_the_offset_of_the_session() {
    let f = fixture();
    let micros = vec![
        Some(1_704_161_045_123_456),
        Some(1_719_889_445_000_000),
        None,
        Some(1_710_066_600_000_000),
    ];
    let wall = TimestampMicrosecondArray::from(micros);
    let utc = Arc::new(wall.clone().with_timezone("UTC"));
    put_parquet(&f, "u.parquet", utc.clone(), Arc::new(wall));
    let by_name = "match_by_column_name = case_insensitive";
    let logical = "file_format = (type = parquet use_logical_type = true)";
    for source in [
        format!("@s/u.parquet {logical} {by_name}"),
        format!("(select $1:id, $1:tz, $1:tz3 from @s/u.parquet) {logical}"),
        format!(
            "(select $1:id::number, $1:tz::timestamp_tz, $1:tz3::timestamp_tz from @s/u.parquet) \
             {logical}"
        ),
    ] {
        f.run(&format!("copy into l from {source} force = true"));
        assert_eq!(
            shown(&f),
            [
                [
                    "31",
                    "2024-01-01 18:04:05.123456000 -0800",
                    "2024-01-02 02:04:05.123000000 -0800"
                ],
                [
                    "32",
                    "2024-07-01 20:04:05.000000000 -0700",
                    "2024-07-02 03:04:05.000000000 -0700"
                ],
                ["33", "NULL", "NULL"],
                [
                    "34",
                    "2024-03-10 03:30:00.000000000 -0700",
                    "2024-03-10 10:30:00.000000000 -0700"
                ],
            ],
            "{source}"
        );
    }

    // Strings are read as the column reads them.
    let texts = vec![
        Some("2024-01-02 03:04:05.5 +01:00"),
        Some("2024-01-02 03:04:05"),
        None,
        Some("1700000000"),
    ];
    put_parquet(&f, "t.parquet", utc, Arc::new(StringArray::from(texts)));
    f.run(&format!(
        "copy into l from @s/t.parquet {logical} {by_name}"
    ));
    let read: Vec<String> = shown(&f).into_iter().map(|mut row| row.remove(2)).collect();
    assert_eq!(
        read,
        [
            "2024-01-02 03:04:05.500000000 +0100",
            "2024-01-02 03:04:05.000000000 -0800",
            "NULL",
            "2023-11-14 22:13:20.000000000 Z"
        ]
    );
}

/// By default a timestamp in UTC is the wall clock that it holds, and a whole number is
/// seconds since 1970.
#[test]
fn parquet_values_without_the_logical_types() {
    let f = fixture();
    let nulls = || Arc::new(StringArray::from(vec![None::<&str>; 4]));
    let utc = TimestampMicrosecondArray::from(vec![
        Some(1_704_161_045_123_456),
        Some(1_719_889_445_000_000),
        None,
        Some(1_710_066_600_000_000),
    ]);
    put_parquet(&f, "u.parquet", Arc::new(utc.with_timezone("UTC")), nulls());
    let numbers = Int64Array::from(vec![Some(31), Some(-1), None, Some(1_719_889_445)]);
    put_parquet(&f, "n.parquet", Arc::new(numbers), nulls());
    for (file, expected) in [
        (
            "u",
            [
                "2024-01-02 02:04:05.123456000 -0800",
                "2024-07-02 03:04:05.000000000 -0700",
                "NULL",
                "2024-03-10 10:30:00.000000000 -0700",
            ],
        ),
        (
            "n",
            [
                "1969-12-31 16:00:31.000000000 -0800",
                "1969-12-31 15:59:59.000000000 -0800",
                "NULL",
                "2024-07-01 20:04:05.000000000 -0700",
            ],
        ),
    ] {
        for source in [
            format!("@s/{file}.parquet match_by_column_name = case_insensitive"),
            format!("(select $1:id, $1:tz, $1:tz3 from @s/{file}.parquet)"),
        ] {
            f.run(&format!(
                "copy into l from {source} file_format = (type = parquet) force = true"
            ));
            let read: Vec<String> = shown(&f).into_iter().map(|mut row| row.remove(1)).collect();
            assert_eq!(read, expected, "{source}");
        }
    }

    let days = Date32Array::from(vec![19_724, 2, 3, 4]);
    put_parquet(&f, "d.parquet", Arc::new(days), nulls());
    let error = f.error(
        "copy into l from @s/d.parquet file_format = (type = parquet) \
         match_by_column_name = case_insensitive",
    );
    assert_eq!(
        (error.code.as_str(), error.message.as_str()),
        (
            "100071",
            "Failed to cast variant value \"2024-01-02\" to TIMESTAMP_TZ"
        )
    );
}

/// What a `COPY` unloads, another one loads.
#[test]
fn unloaded_values_load_again() {
    let f = fixture();
    f.run(
        "insert into l values (1, '2024-01-02 03:04:05.123 +05:30', null), \
         (2, '1969-12-31 23:59:59.5 -03:30', '2024-01-02 03:04:05.123 Z')",
    );
    for ty in ["csv", "json"] {
        let from = if ty == "csv" {
            "l"
        } else {
            "(select object_construct('id', id, 'tz', tz, 'tz3', tz3) from l)"
        };
        f.run(&format!(
            "copy into @s/{ty}/ from {from} file_format = (type = {ty})"
        ));
        let by_name = if ty == "csv" {
            ""
        } else {
            "match_by_column_name = case_insensitive"
        };
        f.run("create or replace table m like l");
        f.run(&format!(
            "copy into m from @s/{ty}/ file_format = (type = {ty}) {by_name}"
        ));
        let texts = "select id, tz::varchar, tz3::varchar from";
        assert_eq!(
            f.texts(&format!("{texts} m order by id")),
            f.texts(&format!("{texts} l order by id")),
            "{ty}"
        );
    }
}

/// A wall clock of Parquet is for a `TIMESTAMP_LTZ` what a cast of a `TIMESTAMP_NTZ` is, so
/// one that the clocks skip takes the offset from before the change (recorded 2026-12-27,
/// #928). A string takes the one after it.
#[test]
fn a_parquet_wall_clock_in_a_skipped_hour_is_read_as_a_cast_reads_it() {
    let f = Fixture::new();
    f.run("create table z (id int, at timestamp_ltz)");
    // 2024-03-10 02:00:00.5, 02:30:00 and 2024-11-03 01:30:00, which is repeated.
    let wall = TimestampMicrosecondArray::from(vec![
        1_710_036_000_500_000,
        1_710_037_800_000_000,
        1_730_597_400_000_000,
    ]);
    let utc = wall.clone().with_timezone("UTC");
    for (name, array) in [("w.parquet", wall), ("u.parquet", utc)] {
        let ids: ArrayRef = Arc::new(Int64Array::from(vec![1, 2, 3]));
        let batch =
            RecordBatch::try_from_iter([("id", ids), ("at", Arc::new(array) as ArrayRef)]).unwrap();
        let bytes = snowmock_storage::stage::write_parquet(&batch).unwrap();
        f.put_bytes(&format!("put file:///{name} @s"), name, bytes);
    }
    let text = "to_varchar(at, 'YYYY-MM-DD HH24:MI:SS.FF1 TZHTZM')";
    let expected = [
        ["2024-03-10 03:00:00.5 -0700"],
        ["2024-03-10 03:30:00.0 -0700"],
        ["2024-11-03 01:30:00.0 -0700"],
    ];
    let by_name = "match_by_column_name = case_insensitive";
    let logical = "file_format = (type = parquet use_logical_type = true)";
    for source in [
        format!("@s/w.parquet {logical} {by_name}"),
        format!("(select $1:id, $1:at from @s/w.parquet) {logical}"),
        format!("(select $1:id, $1:at::timestamp_ltz from @s/w.parquet) {logical}"),
        format!("@s/u.parquet file_format = (type = parquet) {by_name}"),
        "(select $1:id, $1:at from @s/u.parquet) file_format = (type = parquet)".to_string(),
    ] {
        f.run(&format!("copy into z from {source} force = true"));
        assert_eq!(
            f.texts(&format!("select {text} from z order by id")),
            expected,
            "{source}"
        );
        f.run("truncate table z");
    }

    f.put("put file:///s.csv @s", "s.csv", "1,2024-03-10 02:30:00");
    f.run("copy into z from @s/s.csv file_format = (type = csv)");
    assert_eq!(
        f.texts(&format!("select {text} from z")),
        [["2024-03-10 01:30:00.0 -0800"]]
    );
}
