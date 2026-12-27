//! What Snowflake's `INFER_SCHEMA` answered for CSV and JSON files
//! (2026-12-27).

use super::{FileColumn, Kind, csv, json};
use crate::load::{CsvFormat, JsonFormat};

fn shown(columns: &[FileColumn]) -> Vec<String> {
    columns
        .iter()
        .map(|c| c.kind.map_or("TEXT".to_string(), |k| k.to_string()))
        .collect()
}

fn header() -> CsvFormat {
    CsvFormat {
        parse_header: true,
        enclosed_by: Some('"'),
        ..CsvFormat::default()
    }
}

/// The type of one CSV column with these values, or the error's code.
fn column(values: &[&str]) -> String {
    let quoted: Vec<String> = values
        .iter()
        .map(|v| {
            if v.contains(',') || v.contains('"') {
                format!("\"{}\"", v.replace('"', "\"\""))
            } else {
                (*v).to_string()
            }
        })
        .collect();
    let format = CsvFormat {
        enclosed_by: Some('"'),
        ..CsvFormat::default()
    };
    match csv(&format!("{}\n", quoted.join("\n")), &format) {
        Ok(columns) => shown(&columns).join(","),
        Err(e) => e.code,
    }
}

fn check(cases: &[(&[&str], &str)]) {
    for (values, expected) in cases {
        assert_eq!(column(values), *expected, "{values:?}");
    }
}

const TEXT: &str = "TEXT";
const DATE: &str = "DATE";
const TIME: &str = "TIME";
const TS: &str = "TIMESTAMP_NTZ";
const REAL: &str = "REAL";
const BOOLEAN: &str = "BOOLEAN";
const REFUSED: &str = "SNOWMOCK-0001";

#[test]
fn numbers() {
    check(&[
        (&["1", "22"], "NUMBER(2, 0)"),
        (&["-1", "-333"], "NUMBER(3, 0)"),
        (&["1.5", "10.25"], "NUMBER(4, 2)"),
        (&["1.50", "100.000"], "NUMBER(6, 3)"),
        (&["007", "010"], "NUMBER(2, 0)"),
        (&["+5", "6"], "NUMBER(1, 0)"),
        (&[".5", "1"], "NUMBER(2, 1)"),
        (&["5.", "2"], "NUMBER(1, 0)"),
        (&["0.00", "0.00"], "NUMBER(1, 0)"),
        (&["0.000", "1.5"], "NUMBER(2, 1)"),
        (&["0.05", "0.5"], "NUMBER(3, 2)"),
        (&["-0", "0.0"], "NUMBER(1, 0)"),
        (&["100", "1.25"], "NUMBER(5, 2)"),
        (
            &["12345678901234567890123456789012345678", "1"],
            "NUMBER(38, 0)",
        ),
        (&["123456789012345678901234567890123456789", "1"], REAL),
        (&["0.1234567890123456789012345678901234567890", "0"], REAL),
        (&["12345678901234567890123456789012345678", "1.5"], REFUSED),
        (&["1e3", "2"], REAL),
        (&["1.5E-7", "3"], REAL),
        (&["1.e3"], REAL),
        (&["-1E+2", "3"], REAL),
        (&["1e1", "2.5"], REAL),
        (&["NaN", "1"], REAL),
        (&["-inf"], REAL),
        (&["infinity"], REAL),
        // Only a `REAL` that comes first takes the others.
        (&["2", "1e3"], TEXT),
        (&["2.5", "1e1"], TEXT),
        (&["1", "NaN"], TEXT),
        (&["1", "0x1A"], REFUSED),
        (&["0x1A"], REFUSED),
        (&["."], REFUSED),
        (&["1e400"], TEXT),
        (&["1,000"], TEXT),
        (&["12%"], TEXT),
        (&["(1)"], TEXT),
        (&["$5"], TEXT),
        (&["1_000"], TEXT),
        (&["--1"], TEXT),
        (&["1.2.3"], TEXT),
        (&["-"], TEXT),
        (&[".e3"], TEXT),
        (&["e3"], TEXT),
        (&["1e"], TEXT),
        (&["0b1"], TEXT),
        (&["1d"], TEXT),
        (&[" 1 "], TEXT),
        (&["\t1"], TEXT),
    ]);
}

#[test]
fn booleans_and_mixed_values() {
    check(&[
        (&["true", "false"], BOOLEAN),
        (&["TRUE", "False"], BOOLEAN),
        (&["yes", "no"], BOOLEAN),
        (&["t", "f"], BOOLEAN),
        (&["y", "n"], BOOLEAN),
        (&["On", "off"], BOOLEAN),
        (&["true", "0", "1"], BOOLEAN),
        (&["true", "2"], TEXT),
        (&["true", "1.0"], TEXT),
        (&["true", "maybe"], TEXT),
        (&["0", "true"], TEXT),
        (&["1", "0"], "NUMBER(1, 0)"),
        (&["1", "abc"], TEXT),
        (&["abc", "1"], TEXT),
        (&["1e1", "true"], TEXT),
        (&["2026-01-02", "abc"], TEXT),
        (&["2026-01-02", "5"], TEXT),
        (&["5", "2026-01-02"], TEXT),
        (&["12:00:00", "2026-01-02"], TEXT),
        (&["2026-01-02", "12:00:00"], TEXT),
        (&["2026-01-02", "2026-01-02 01:02:03"], DATE),
        (&["2026-01-02 01:02:03", "2026-01-02"], TEXT),
        (&["12:00:00", "2026-01-02 01:02:03"], TEXT),
        (&["2026-01-02 01:02:03", "12:00:00"], TEXT),
        (&["2026-01-02", "2026-13-45"], TEXT),
        (&["2026-01-02 00:00:00", "5"], TEXT),
        (&["NULL", "5"], TEXT),
        (&["abc", "13:00:00 +1 2026"], TEXT),
        (&["SKU-123"], TEXT),
        (&["123 Main St"], TEXT),
        (&["555-1234"], TEXT),
        (&["May"], TEXT),
    ]);
}

#[test]
fn dates_times_and_timestamps() {
    for value in [
        "2026-01-02",
        "2026-1-2",
        "1/2/2026",
        "01/02/26",
        "2-JAN-2026",
        "2-Jan-26",
    ] {
        check(&[(&[value], DATE)]);
    }
    for value in [
        "12:34:56",
        "12:34",
        "1:2:3",
        "12:34:56.123456789",
        "1:02:03 PM",
        "11:59:59 AM",
        "12:00 PM",
        "12:00:00.123+09:00",
    ] {
        check(&[(&[value], TIME)]);
    }
    for value in [
        "2026-01-02 12",
        "2026-01-02 12:34",
        "2026-01-02T12:34",
        "2026-01-02 12:34:56.1234567891",
        "2026-01-02 12:34:56Z",
        "2026-01-02T12:34:56.123Z",
        "2026-01-02T12:34:56 Z",
        "2026-01-02T12:34:56+09:00",
        "2026-01-02T12:34:56.123456+00:00",
        "2026-01-02 12:34:56 +09:00",
        "2026-01-02 12:34:56 +0900",
        "01/02/2026 12:34:56",
    ] {
        check(&[(&[value], TS)]);
    }
    for value in [
        "2026/01/02",
        "13/01/2026",
        "01-02-2026",
        "2026-01",
        "2026-02-30",
        "25:00:00",
        "12:60:00",
        "T12:00:00",
        "2026-01-02T12:34:56+09",
        "2026-01-02T12:34:56-0800",
        "2026-01-02 1:02:03 PM",
        "02-Jan-2026 12:34:56",
        " 2026-01-02",
    ] {
        check(&[(&[value], TEXT)]);
    }
    // Snowflake reads some of these as dates or times; the others aren't
    // recorded.
    for value in [
        "January 2, 2026",
        "02-January-2026",
        "Fri, 02 Jan 2026",
        "Fri, 02 Jan 2026 12:34:56 +0900",
        "0000-01-01",
        "10000-01-01",
        "2026-01-02 12:34:56+09:00",
        "1/2/2026 1:00 PM",
        "01/02/2026 12:34",
        "01/02/2026 12:34:56.5",
        "2026-01-02 12 +09:00",
        "2026-01-02T12+09:00",
        "2026-01-02 12Z",
        "2026-01-02 12:34 +0900",
        "12:34+09:00",
        "1/2/0000",
        "-0001-01-01",
    ] {
        check(&[(&[value], REFUSED)]);
    }
    // After a value that made the column text, anything goes.
    check(&[(&["abc", "January 2, 2026"], TEXT)]);
}

#[test]
fn headers_and_nulls() {
    let columns = csv("a,A,b c\nx,,\\N\n,1,\n", &header()).unwrap();
    let names: Vec<&str> = columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["a", "A", "b c"]);
    assert_eq!(shown(&columns), ["TEXT", "NUMBER(1, 0)", "TEXT"]);
    assert_eq!(columns[2].kind, None);
    // A header alone has no columns, but a lone line without one is data.
    assert_eq!(csv("a,b\n", &header()).unwrap(), Vec::new());
    assert_eq!(
        shown(&csv("a,b\n", &CsvFormat::default()).unwrap()),
        [TEXT, TEXT]
    );
    assert_eq!(csv("", &header()).unwrap(), Vec::new());
    for text in ["a,,c\n1,2,3\n", "a,a\n1,2\n", "a,b\n1\n", "a,b\n1,2,3\n"] {
        assert_eq!(csv(text, &header()).unwrap_err().code, REFUSED, "{text}");
    }
}

fn objects(text: &str) -> Vec<(String, String)> {
    let mut columns = json(text, JsonFormat::default()).unwrap();
    columns.sort_by(|a, b| (a.order, &a.name).cmp(&(b.order, &b.name)));
    let kinds = shown(&columns);
    columns.into_iter().map(|c| c.name).zip(kinds).collect()
}

#[test]
fn json_values() {
    let first = r#"{"i":1,"d":1.5,"d0":1.50,"e":1e3,"big":12345678901234567890,"s":"x","sd":"2026-01-02","st":"12:00:00","sts":"2026-01-02 01:02:03","sn":"5","sb":"true","b":true,"n":null,"o":{"a":1},"a":[1,2],"mix1":1,"mix3":1,"mix5":true,"mix6":null,"int_e":1,"zero":0.0,"es":""}"#;
    let second = r#"{"i":200,"d":10.25,"d0":2,"e":2,"big":1,"s":"y","sd":"2025-12-31 00:00:00","st":"00:00:00","sts":"2025-12-31 00:00:00","sn":"6","sb":"false","b":false,"n":null,"o":{},"a":[],"mix1":"a","mix3":1.5,"mix5":1,"mix6":7,"int_e":1e3,"zero":0,"es":"a"}"#;
    let found = objects(&format!("{first}\n{second}\n"));
    let expected = [
        ("a", "ARRAY"),
        ("b", BOOLEAN),
        ("big", "NUMBER(20, 0)"),
        ("d", "NUMBER(4, 2)"),
        ("d0", "NUMBER(3, 2)"),
        ("e", TEXT),
        ("es", TEXT),
        ("i", "NUMBER(3, 0)"),
        ("int_e", TEXT),
        ("mix1", TEXT),
        ("mix3", "NUMBER(2, 1)"),
        ("mix5", TEXT),
        ("mix6", "NUMBER(1, 0)"),
        ("n", TEXT),
        ("o", "OBJECT"),
        ("s", TEXT),
        ("sb", TEXT),
        ("sd", DATE),
        ("sn", TEXT),
        ("st", TIME),
        ("sts", TS),
        ("zero", "NUMBER(2, 1)"),
    ];
    let expected: Vec<(String, String)> = expected
        .iter()
        .map(|(n, t)| ((*n).to_string(), (*t).to_string()))
        .collect();
    assert_eq!(found, expected);
}

#[test]
fn json_order_is_the_place_in_the_first_record_with_the_name() {
    let columns = json(
        "{\"b\":1,\"a\":1}\n{\"c\":1,\"0\":1}\n",
        JsonFormat::default(),
    )
    .unwrap();
    let orders: Vec<(&str, usize)> = columns.iter().map(|c| (c.name.as_str(), c.order)).collect();
    assert_eq!(orders, [("a", 0), ("b", 1), ("0", 0), ("c", 1)]);
}

#[test]
fn json_that_is_refused() {
    let array = JsonFormat {
        strip_outer_array: true,
        ..JsonFormat::default()
    };
    assert_eq!(json("[{\"a\":1}]", array).unwrap().len(), 1);
    for text in [
        "[{\"a\":1}]",
        "1",
        "{\"a\":",
        "{\"a\":NaN}",
        "{\"a\":0x1F}",
        "{\"a\":123456789012345678901234567890123456789}",
        "{\"a\":\"January 2, 2026\"}",
    ] {
        let e = json(text, JsonFormat::default()).unwrap_err();
        assert_eq!(e.code, REFUSED, "{text}");
    }
    assert_eq!(Kind::Text.to_string(), TEXT);
}
