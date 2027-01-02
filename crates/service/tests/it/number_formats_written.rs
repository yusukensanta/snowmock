//! `TO_CHAR` of a `NUMBER` with a format, recorded on Snowflake 2026-12-26.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

fn session() -> (Service, String) {
    let start = Timestamp::from_micros(0);
    let svc = Service::new(Arc::new(VirtualClock::starting_at(start)));
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    (svc, token)
}

/// The first column of `sql`, or the code of its error.
fn texts(svc: &Service, token: &str, sql: &str) -> Vec<String> {
    match svc.execute(token, sql) {
        Ok(result) => result
            .rows
            .into_iter()
            .map(|row| match row.into_iter().next() {
                Some(Value::Text(text)) => format!("[{text}]"),
                Some(Value::Null) => "NULL".to_string(),
                other => format!("{other:?}"),
            })
            .collect(),
        Err(e) => vec![e.error.code],
    }
}

/// A format, and what it writes for each value of a list.
fn check(values: &str, recorded: &str) {
    let (svc, token) = session();
    let mut wrong = Vec::new();
    for line in recorded.lines() {
        let Some((format, expected)) = line.split_once(" => ") else {
            continue;
        };
        let sql = format!(
            "select to_char(column2::number(12,3), '{format}') from values {values} order by column1"
        );
        let got = texts(&svc, &token, &sql).join(" ");
        if got != expected {
            wrong.push(format!("{format} => {got}\n  wanted {expected}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn padding_signs_and_overflow() {
    check(
        "(1,0),(2,1),(3,-1),(4,12.345),(5,-12.5),(6,0.5),(7,-0.004),(8,1234567)",
        include_str!("../number_formats_written/signs.txt"),
    );
}

#[test]
fn digits_that_are_required() {
    check(
        "(1,0),(2,5),(3,0.05),(4,-0.05),(5,1000),(6,100.5),(7,-7),(8,0.995),(9,999.995)",
        include_str!("../number_formats_written/digits.txt"),
    );
}

#[test]
fn groups_marks_and_literals() {
    check(
        "(1,0),(2,-5),(3,0.25),(4,-0.0),(5,1234.5),(6,-1000000),(7,-0.001)",
        include_str!("../number_formats_written/marks.txt"),
    );
}

#[test]
fn what_fails() {
    let (svc, token) = session();
    for (expression, code) in [
        ("to_char(12, 'abc')", "100138"),
        ("to_char(12, '9.9.9')", "100138"),
        ("to_char(12, 'YYYY')", "100138"),
        ("to_char(12, 'FM')", "100138"),
        ("to_char(12, 'RN')", "100138"),
        ("to_char(12, NULL)", "001026"),
        ("to_char('12', '999')", "000939"),
        // Not recorded well enough, or not supported.
        ("to_char(12, 'BXX')", "SNOWMOCK-0001"),
        ("to_char(12, '$XX')", "SNOWMOCK-0001"),
        ("to_char(12, 'XXMI')", "SNOWMOCK-0001"),
        ("to_char(12, 'XXFM')", "SNOWMOCK-0001"),
        ("to_char(-1, '0' || repeat('X', 32))", "SNOWMOCK-0001"),
        ("to_char(1, '0' || repeat('X', 70000))", "SNOWMOCK-0001"),
        ("to_char(1, repeat('X', 70000))", "SNOWMOCK-0001"),
        ("to_char(12, '99.9EEEE')", "SNOWMOCK-0001"),
        ("to_char(12, 'S9.99EEEE')", "SNOWMOCK-0001"),
        ("to_char(12, '9.99Eeee')", "SNOWMOCK-0001"),
        ("to_char(12, '0.00EEEE')", "SNOWMOCK-0001"),
        ("to_char(12, '99-99')", "SNOWMOCK-0001"),
        ("to_char(12, '.99')", "SNOWMOCK-0001"),
        ("to_char(12, '999.,')", "SNOWMOCK-0001"),
        ("to_char(12, 'B990')", "SNOWMOCK-0001"),
        ("to_char(12, '999B')", "SNOWMOCK-0001"),
        ("to_char(12, '999:')", "SNOWMOCK-0001"),
        ("to_char(12, '\"x\"S999')", "SNOWMOCK-0001"),
        ("to_char(12, '$999%')", "SNOWMOCK-0001"),
        ("to_char(12, 'FMTM9')", "SNOWMOCK-0001"),
        ("to_char(12, '999,,999')", "SNOWMOCK-0001"),
        // Recorded 2026-12-31; a `NULL` bind or variable takes a format.
        ("to_char(null, '999')", "000939"),
    ] {
        let got = texts(&svc, &token, &format!("select {expression}"));
        assert_eq!(got, [code], "{expression}");
    }
    let null = texts(&svc, &token, "select to_char(null::number, '999')");
    assert_eq!(null, ["NULL"]);
    let column = texts(
        &svc,
        &token,
        "select to_varchar(column1, column2) from values (7, 'FM000'), (8, '999')",
    );
    assert_eq!(column, ["[007]", "[   8]"]);
}

/// A `FLOAT` is written from 16 significant digits, then as a `NUMBER`, but
/// keeps the sign of a zero (recorded on Snowflake 2026-12-27, #762).
#[test]
fn floats() {
    let (svc, token) = session();
    let mut wrong = Vec::new();
    for (value, format, expected) in [
        ("1.5", "999.99", "   1.5 "),
        ("-1234.5678", "9,999.00", "-1,234.57"),
        ("0.125", "0.00", " 0.13"),
        ("2.675", "9.99", " 2.68"),
        ("1.005", "9.99", " 1.01"),
        (
            "100::float / 7",
            "000.00000000000000000000",
            " 014.28571428571429000000",
        ),
        (
            "123456789.12345678",
            "999999999.999999999999",
            " 123456789.1234568     ",
        ),
        (
            "12345678901234567890",
            "99999999999999999999999",
            "    12345678901234570000",
        ),
        ("2", "999.99", "   2.  "),
        ("-2.5", "999", "  -3"),
        ("-0.001", "999.99", "  -0.  "),
        ("'-0'", "999", "  -0"),
        ("'-0'", "0.00", "-0.00"),
        ("'-0'", "999MI", "  0-"),
        ("1234", "999", " ###"),
        ("1e20", "999", " ###"),
        ("1e300", "FM999", "###"),
        ("'nan'", "999", " ###"),
        ("'inf'", "9,999.00", " #,###.##"),
        ("'-inf'", "$999", "-$###"),
        ("'nan'", "B999", " ###"),
        ("1.5e-7", "0.000000000", " 0.000000150"),
        ("1e-300", "990.00", "   0.00"),
        ("1234.5", "TM9", "1234.5"),
        ("1e20", "TM9", "100000000000000000000"),
        ("1e-10", "TM9", "0.0000000001"),
        ("'-0'", "TM9", "-0"),
        ("'nan'", "TM9", "NAN"),
        ("'-inf'", "TM9", "-INF"),
        ("1.5", "", ""),
        ("-1e-300", "999.99", "  -0.  "),
        ("1e37", "999%", " ###%"),
    ] {
        let sql = format!("select to_char(({value})::float, '{format}')");
        let got = texts(&svc, &token, &sql).join(" ");
        if got != format!("[{expected}]") {
            wrong.push(format!("{sql}\n  wanted [{expected}]\n  got    {got}"));
        }
    }
    // What isn't recorded, rather than cut digits.
    let got = texts(&svc, &token, "select to_char(1e-300::float, 'TM9')").join(" ");
    if got != "SNOWMOCK-0001" {
        wrong.push(format!("TM9 of 1e-300: {got}"));
    }
    // The same over a column, and no value.
    let sql = "select to_char(column1::float, '990.0') from values (1.25), (null), (-3)";
    let got = texts(&svc, &token, sql).join(" ");
    if got != "[   1.3] NULL [  -3.0]" {
        wrong.push(format!("{sql}\n  got {got}"));
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// `X` writes a number in hexadecimal (recorded on Snowflake 2026-12-30).
#[test]
fn hexadecimal() {
    let (svc, token) = session();
    let mut wrong = Vec::new();
    for (value, format, expected) in [
        ("255", "XX", "FF"),
        ("255", "XXXX", "  FF"),
        ("255", "FMXXXX", "FF"),
        ("10", "fmxx", "a"),
        ("255", "0XXX", "00FF"),
        // A digit has the case of its place, and a `0` that of the next `X`.
        ("255", "xxxx", "  ff"),
        ("255", "XxXx", "  Ff"),
        ("255", "0x", "ff"),
        ("255", "x0", "fF"),
        ("255", "00x", "0ff"),
        ("255", "X0", "FF"),
        ("10", "x000", " 00A"),
        ("0", "XXX", "  0"),
        ("0", "X0XX", " 000"),
        ("0", "FMXXXX", "0"),
        ("10.5", "XXX", "  B"),
        ("11.5", "XXX", "  C"),
        ("-10.5", "XXX", "FF5"),
        ("-0.4", "XXX", "  0"),
        // Without `S` a negative number is its two's complement.
        ("-255", "XXXX", "FF01"),
        ("-128", "XX", "80"),
        ("-129", "XX", "7F"),
        ("-255", "XX", " 1"),
        ("-256", "XX", "##"),
        ("-4096", "XXX", "###"),
        ("-1", "0XX", "FFF"),
        ("-1", "FMXX", "FF"),
        ("-255", "FMXXXX", "FF01"),
        (
            "-1",
            "XXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXX",
            "FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF",
        ),
        (
            "-2",
            "XXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXX",
            "    FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFE",
        ),
        ("255", "X", "#"),
        ("256", "XX", "##"),
        ("256", "0X", "##"),
        ("256", "FMXX", "##"),
        ("255", "SXXXX", "  +FF"),
        ("-255", "SXXXX", "  -FF"),
        ("255", "S0XXX", "+00FF"),
        ("-255", "S0XXX", "-00FF"),
        ("255", "XXXXS", "  FF+"),
        ("-255", "XXXXS", "  FF-"),
        ("255", "FMXXXXS", "FF+"),
        ("5", "FMSXXX", "+5"),
        ("-5", "FM0XXX", "FFFB"),
        ("0", "SXX", " +0"),
        ("-0.4", "SXX", " -0"),
        ("0", "XS", "0+"),
        ("256", "SXX", "+##"),
        ("-256", "SXX", "-##"),
    ] {
        let sql = format!("select to_char({value}, '{format}')");
        let got = texts(&svc, &token, &sql).join(" ");
        if got != format!("[{expected}]") {
            wrong.push(format!("{value} {format} => {got}, wanted [{expected}]"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// `TME`: one digit before the point, those after it without trailing zeros, and the
/// exponent (recorded on Snowflake 2027-01-01, #762).
#[test]
fn minimal_with_an_exponent() {
    let (svc, token) = session();
    for (value, format, expected) in [
        ("12345.678", "TME", "1.2345678E4"),
        ("0", "TME", "0E0"),
        ("-0.00012", "TME", "-1.2E-4"),
        ("10", "TME", "1E1"),
        ("100.500", "TME", "1.005E2"),
        ("1.00", "TME", "1E0"),
        ("0.5", "TME", "5E-1"),
        ("-5", "TME", "-5E0"),
        (
            "123456789012345678901234567890",
            "TME",
            "1.2345678901234567890123456789E29",
        ),
        (
            "99999999999999999999999999999999999999",
            "TME",
            "9.9999999999999999999999999999999999999E37",
        ),
        ("0.0000000000000000000000000000000000001", "TME", "1E-37"),
        // The `E` has the case of the `T`.
        ("12345.678", "tme", "1.2345678e4"),
        ("12345.678", "Tme", "1.2345678E4"),
        ("12345.678", "tMe", "1.2345678e4"),
        ("12345.678", "tmE", "1.2345678e4"),
        ("5", "fmTME", "5E0"),
        ("1.5::float", "TME", "1.5E0"),
        ("0.1::float + 0.2::float", "TME", "3E-1"),
        ("1::float / 3", "TME", "3.333333333333333E-1"),
        ("12345678901234567::float", "TME", "1.234567890123457E16"),
        ("1e100::float", "TME", "1E100"),
        ("-1.5e-100::float", "TME", "-1.5E-100"),
        ("0::float", "TME", "0E0"),
        ("'-0'::float", "TME", "-0E0"),
        ("'inf'::float", "TME", "INF"),
        ("'-inf'::float", "TME", "-INF"),
        ("'nan'::float", "TME", "NAN"),
        // So have `INF` and `NAN`, by both letters of `TM`.
        ("'inf'::float", "tme", "inf"),
        ("'-inf'::float", "tme", "-inf"),
        ("'nan'::float", "tme", "nan"),
        ("'inf'::float", "Tme", "Inf"),
        ("'-inf'::float", "Tme", "-Inf"),
        ("'nan'::float", "Tme", "NaN"),
        ("'inf'::float", "tME", "iNF"),
        ("'nan'::float", "tME", "nAn"),
        ("'inf'::float", "tmE", "inf"),
        ("'inf'::float", "fmTme", "Inf"),
        ("'inf'::float", "tm9", "inf"),
        ("'nan'::float", "tm9", "nan"),
        ("'inf'::float", "Tm9", "Inf"),
        ("'-inf'::float", "tM9", "-iNF"),
        ("'nan'::float", "tM9", "nAn"),
        ("'nan'::float", "TM9", "NAN"),
        ("'nan'::float", "tm", "nan"),
    ] {
        let sql = format!("select to_char({value}, '{format}')");
        let got = texts(&svc, &token, &sql);
        assert_eq!(got, [format!("[{expected}]")], "{sql}");
    }
    let null = texts(&svc, &token, "select to_char(null::number, 'TME')");
    assert_eq!(null, ["NULL"]);
}
