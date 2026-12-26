//! Conversions to `NUMBER` where no `SELECT` of a function shows them: in a
//! column that is written and in a condition that another one guards (#650).
//! The values were recorded on Snowflake 2026-12-26.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

fn session() -> (Service, String) {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for sql in [
        "create database d",
        "create table d.public.t (a number(10,2), b number(38,0), c float)",
        "create table d.public.s (ok boolean, f float, x varchar)",
        "insert into d.public.s values (true, 1.5, '.'), (false, 1e40, 'no')",
    ] {
        assert!(svc.execute(&token, sql).is_ok(), "{sql}");
    }
    (svc, token)
}

fn texts(svc: &Service, token: &str, sql: &str) -> Vec<String> {
    let out = svc.execute(token, sql).map_err(|e| e.error).unwrap();
    let text = |value: &Value| match value {
        Value::Text(text) => text.clone(),
        Value::Null => "-".into(),
        other => panic!("{sql}: {other:?}"),
    };
    out.rows
        .iter()
        .map(|row| row.iter().map(text).collect::<Vec<_>>().join(" "))
        .collect()
}

#[test]
fn a_column_reads_as_a_cast_does() {
    let (svc, token) = session();
    for sql in [
        "insert into d.public.t select 2.675::float, 2.5::float, 0",
        "insert into d.public.t select '.', '1e', '0x1A'",
    ] {
        svc.execute(&token, sql).map_err(|e| e.error).unwrap();
    }
    let sql = "select a::varchar, b::varchar, c::varchar from d.public.t order by c";
    assert_eq!(texts(&svc, &token, sql), ["2.67 3 0", "0.00 1 26"]);
}

#[test]
fn a_condition_before_a_conversion_guards_it() {
    let (svc, token) = session();
    for (sql, rows) in [
        (
            "select f::number(10,2)::varchar from d.public.s where ok and f::number(10,2) > 0",
            "1.50",
        ),
        (
            "select x from d.public.s where ok and to_number(x) = 0",
            ".",
        ),
        (
            "select to_number(f, 10, 2)::varchar from d.public.s \
             where ok and to_number(f, 10, 2) > 0",
            "1.50",
        ),
    ] {
        assert_eq!(texts(&svc, &token, sql), [rows], "{sql}");
    }
}

#[test]
fn a_cast_of_a_float_that_does_not_fit_fails() {
    let (svc, token) = session();
    for sql in [
        "select f::number(10,2) from d.public.s",
        "select to_number(f) from d.public.s",
        "insert into d.public.t (a) select f from d.public.s",
    ] {
        let error = svc.execute(&token, sql).err().map(|e| e.error.code);
        assert_eq!(error.as_deref(), Some("100046"), "{sql}");
    }
}

/// `TRY_CAST` of a `FLOAT` can't fail, so it guards what is written after it,
/// also before a condition that can.
#[test]
fn a_try_cast_of_a_float_guards_as_any_condition_that_cannot_fail() {
    let (svc, token) = session();
    for sql in [
        "create table d.public.g (id int, f float, x int, s varchar)",
        "insert into d.public.g values (1, 1.5, 1, '1.5'), (2, 1e40, 0, 'abc')",
    ] {
        svc.execute(&token, sql).map_err(|e| e.error).unwrap();
    }
    for condition in [
        "1 / x > 0 and try_cast(f as number(10,2)) > 0",
        "ln(x) >= 0 and try_cast(f as number(10,2)) is not null",
        "s::float > 0 and try_cast(f as number(10,2)) > 0",
        "f::number(10,2) > 0 and try_cast(f as number(10,2)) is not null",
    ] {
        let sql = format!("select id::varchar from d.public.g where {condition}");
        assert_eq!(texts(&svc, &token, &sql), ["1"], "{condition}");
    }
}

/// A double in a `VARIANT` is rounded from its binary value, a decimal number
/// from its digits (#762).
#[test]
fn a_double_in_a_variant_is_rounded_as_a_float() {
    let (svc, token) = session();
    for (value, number) in [
        ("to_variant(2.675::float)::number(10,2)", "2.67"),
        ("to_variant(1.005::float)::number(10,2)", "1.00"),
        (
            "to_variant(0.1::float)::number(38,20)",
            "0.10000000000000000555",
        ),
        ("parse_json('2.675e0')::number(10,2)", "2.67"),
        ("parse_json('2.675')::number(10,2)", "2.68"),
        ("to_number(to_variant(2.675::float), 10, 2)", "2.67"),
        ("array_construct(2.675::float)[0]::number(10,2)", "2.67"),
        (
            "object_construct('a', 2.675::float):a::number(10,2)",
            "2.67",
        ),
        ("to_variant(2.5::float)::int", "3"),
        ("to_variant(0.49999999999999994::float)::int", "0"),
        (
            "to_variant(1e23::float)::number(38,0)",
            "99999999999999991611392",
        ),
        (
            "parse_json('[1.5e-7]')[0]::number(38,30)",
            "0.000000149999999999999993212217",
        ),
    ] {
        let sql = format!("select ({value})::varchar");
        assert_eq!(texts(&svc, &token, &sql), [number], "{value}");
    }
}

/// A double that doesn't fit its column fails as one with few digits does.
#[test]
fn a_double_in_a_variant_that_does_not_fit_a_column() {
    let (svc, token) = session();
    svc.execute(&token, "create table d.public.small (a number(5,2))")
        .map_err(|e| e.error)
        .unwrap();
    for value in ["1000.1", "999.999", "-999.996", "1000.5"] {
        let sql = format!("insert into d.public.small select to_variant({value}::float)");
        let error = svc.execute(&token, &sql).err().map(|e| e.error.code);
        assert_eq!(error.as_deref(), Some("100046"), "{value}");
    }
}

/// What doesn't fit, and booleans (#762), with the codes and values that were
/// recorded.
#[test]
fn casts_of_variants_and_booleans() {
    let (svc, token) = session();
    let range =
        |value: &str| format!("Number out of representable range: type FIXED, value {value}");
    let string = |value: &str| format!("Failed to cast variant value \"{value}\" to FIXED");
    for (cast, code, message) in [
        ("parse_json('1234')::number(3,0)", "100046", range("1234")),
        (
            "parse_json('999.999')::number(5,2)",
            "100046",
            range("1000.00"),
        ),
        (
            "parse_json('1234.5e0')::number(3,0)",
            "100046",
            range("1234.5"),
        ),
        ("to_number(parse_json('1234'), 3)", "100046", range("1234")),
        ("parse_json('1e40')::number(38,0)", "100046", range("1e+40")),
        (
            "parse_json('\"1234\"')::number(3,0)",
            "100071",
            string("1234"),
        ),
        (
            "parse_json('\"999.999\"')::number(5,2)",
            "100071",
            string("999.999"),
        ),
    ] {
        let error = svc
            .execute(&token, &format!("select {cast}"))
            .err()
            .unwrap()
            .error;
        assert_eq!(
            (error.code, error.message),
            (code.to_string(), message),
            "{cast}"
        );
    }
    for (value, number) in [
        ("true::number", "1"),
        ("false::number(5,2)", "0.00"),
        ("true::int", "1"),
        ("cast(true as number(3,1))", "1.0"),
    ] {
        let sql = format!("select ({value})::varchar");
        assert_eq!(texts(&svc, &token, &sql), [number], "{value}");
    }
    for (value, code) in [
        ("true::number(1,1)", "100046"),
        ("try_cast(true as number)", "001065"),
        ("true::float", "001007"),
        ("try_cast(true as double)", "001007"),
        ("ok::float", "001007"),
    ] {
        let sql = format!("select {value} from d.public.s");
        let error = svc.execute(&token, &sql).err().map(|e| e.error.code);
        assert_eq!(error.as_deref(), Some(code), "{value}");
    }
    // The cases of #530.
    for (cast, value) in [
        ("to_variant(1000000000)::number(9,0)", "value 1000000000"),
        (
            "to_number(parse_json('1000000000'), 9, 0)",
            "value 1000000000",
        ),
        ("parse_json('123.456')::number(4,2)", "value 123.46"),
        ("to_variant(1e10::float)::number(9,0)", "value 10000000000"),
    ] {
        let sql = format!("select {cast}");
        let error = svc.execute(&token, &sql).err().map(|e| e.error);
        let (code, message) = error.map(|e| (e.code, e.message)).unwrap_or_default();
        assert_eq!(code.to_string(), "100046", "{cast}");
        assert!(message.ends_with(value), "{cast}: {message}");
    }
    // Many digits and an exponent: the exponent is not cut off.
    let long = "parse_json('\"1234.000000000000000000000000000000000000e-3\"')::number(3,0)";
    let sql = format!("select ({long})::varchar");
    assert_eq!(texts(&svc, &token, &sql), ["1"]);
    // The value of the error is shown in the session's time zone.
    svc.execute(&token, "alter session set timezone = 'Asia/Tokyo'")
        .map_err(|e| e.error.message)
        .expect("alter session");
    let sql = "select to_variant(to_timestamp_ltz('2024-01-01 00:00:00'))::number";
    let message = svc.execute(&token, sql).err().map(|e| e.error.message);
    let message = message.unwrap_or_default();
    assert!(
        message.contains("2024-01-01 00:00:00.000 +0900"),
        "{message}"
    );
}
