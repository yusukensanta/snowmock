//! `MEDIAN` and `PERCENTILE_CONT` of a `VARIANT`, and `STDDEV` of strings, as
//! Snowflake answered them (recorded 2026-12-26, #621).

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
    (svc, token)
}

fn answer(svc: &Service, token: &str, sql: &str) -> String {
    match svc.execute(token, sql) {
        Ok(out) => {
            let cells = out.rows[0].iter().zip(&out.columns);
            let cell = |(v, ty): (&Value, String)| {
                let v = match v {
                    Value::Null => "NULL".into(),
                    Value::Float(f) => f.to_string(),
                    Value::Number { unscaled, scale } => {
                        format!("{unscaled}e-{scale}")
                    }
                    other => panic!("{other:?}"),
                };
                format!("{v} {ty}")
            };
            cells
                .map(|(v, c)| cell((v, c.ty.to_string())))
                .collect::<Vec<_>>()
                .join(", ")
        }
        Err(e) => format!("ERR {}", e.error.code),
    }
}

#[test]
fn variants_are_ordered_as_variants_and_read_as_whole_numbers() {
    let (svc, token) = session();
    let n = "NUMBER(12,3)";
    for (sql, expected) in [
        (
            "select median(to_variant(column1)), percentile_cont(0.25) within group \
             (order by to_variant(column1)) from values ('10'), ('9'), ('8')",
            format!("8000e-3 {n}, 9000e-3 {n}"),
        ),
        (
            "select median(to_variant(column1)), median(to_variant(column2)), \
             percentile_cont(0.25) within group (order by to_variant(column3)), \
             median(to_variant(column3)) from values (1.5::float, 1.5, 100), \
             (2.25, 2.25, 20), (null, null, 3)",
            format!("2000e-3 {n}, 2000e-3 {n}, 11500e-3 {n}, 20000e-3 {n}"),
        ),
        (
            "select percentile_cont(0.5) within group (order by parse_json(column1)), \
             median(parse_json(column1)) from values ('10'), ('\"9\"'), ('8'), ('null')",
            format!("9500e-3 {n}, 9500e-3 {n}"),
        ),
        (
            "select median(parse_json(column1)), median(parse_json(column2)), \
             median(parse_json(column3)) from values ('10', 'null', '1'), \
             ('null', 'null', 'null'), ('8', '8', null), (null, null, null)",
            format!("10000e-3 {n}, NULL {n}, NULL {n}"),
        ),
        // `MEDIAN` takes no `DISTINCT` (recorded 2027-01-01, #1716).
        (
            "select median(distinct to_variant(column1)) from values (1.2), (1.4), (3)",
            "ERR 001014".into(),
        ),
        (
            "select median(parse_json(column1)) from values ('true'), ('false')",
            format!("500e-3 {n}"),
        ),
        (
            "select median(to_variant(column1)) from values ('a'), ('b')",
            "ERR 100071".into(),
        ),
        (
            "select median(to_variant(column1)) from values (1234567890123)",
            "ERR 100046".into(),
        ),
    ] {
        assert_eq!(answer(&svc, &token, sql), expected, "{sql}");
    }
    for sql in [
        "create database d",
        "create table d.public.t (g int, v variant)",
        "insert into d.public.t select column1, to_variant(column2) from values \
         (1, 10), (1, 9), (2, 8)",
    ] {
        assert!(svc.execute(&token, sql).is_ok(), "{sql}");
    }
    assert_eq!(
        answer(
            &svc,
            &token,
            "select median(v) from d.public.t group by g order by g"
        ),
        format!("9500e-3 {n}")
    );
    assert_eq!(
        answer(
            &svc,
            &token,
            "select median(v) over () from d.public.t limit 1"
        ),
        format!("9000e-3 {n}")
    );
}

#[test]
fn a_deviation_of_strings() {
    let (svc, token) = session();
    let sql = "select stddev(column1), stddev_pop(column1) from values ('1'), ('2'), (' 4 '), \
               (null)";
    // The last digits follow the order in which the values are added.
    let out = svc.execute(&token, sql).unwrap();
    let close = [1.527_525_231_651_946_8, 1.247_219_128_924_647];
    for (value, expected) in out.rows[0].iter().zip(close) {
        assert!(
            matches!(value, Value::Float(f) if (f - expected).abs() < 1e-14),
            "{value:?}"
        );
    }
}
