//! A `BOOLEAN` compared with a number (#1373), as recorded on Snowflake
//! 2026-12-30: a letter for each value, `t`, `f` or `-` for NULL.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

/// The columns of one row or of one column, as letters.
const RECORDED: [(&str, &str); 14] = [
    (
        "select iff(true, 5, false) = 1, true = 1, true = 2, true = -1, false = 0, true = 0, \
         true = 0.5, true = 1.0::float, true > 0, true < 2, null::boolean = 1, true = null::number",
        "tttttftttf--",
    ),
    (
        "select 1 = true, 2 = true, 0 = false, 2 > true, 0 < true, 2 <> true, -1.5 = true, \
         1e0 = true",
        "tttftftt",
    ),
    (
        "select true = 'nan'::float, false = 'nan'::float, true = 'inf'::float, \
         true = 0.0000000001, true = -0.0::float, \
         true = 99999999999999999999999999999999999999",
        "tfttft",
    ),
    (
        "select true in (0, 2), true in (0), 2 in (true, false), 2 in (true), \
         true between 0 and 5, 3 between false and true, true is distinct from 2, \
         2 is not distinct from true, equal_null(true, 2)",
        "tfttttftt",
    ),
    (
        "select 2 in (1, true), 2 in (true, 1), 2 in (1, false), true in (false, 2), \
         true in (2, false), 2 not in (true)",
        "tttttf",
    ),
    (
        "select 1 between 0 and true, 3 between 2 and true, true between false and 5, \
         0 between false and 5, 3 between true and 2, 2 between 1 and false, \
         3 between false and false",
        "ttttfff",
    ),
    (
        "select 2 in (3, false), 2 in (false, 3), 2 in (3, 4, true), 0 in (3, false), \
         0 in (3, true), 2 not in (3, false), true in (false, 0), 2 in (3, null, false)",
        "ttttffft",
    ),
    (
        "select 2 in (select true), true in (select 2), 2 = any (select true), \
         2 = (select true), (select 2) = true",
        "ttttt",
    ),
    ("select b = n from t order by i", "tt--f"),
    ("select b between n and 1 from t order by i", "tt--f"),
    ("select b >= f from t order by i", "tf-tf"),
    ("select b in (n, f) from t order by i", "tt-tf"),
    ("select n in (3, b) from t order by i", "ttt-t"),
    ("select equal_null(b, n) from t order by i", "ttfff"),
];

fn session() -> (Service, String) {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for sql in [
        "create database d",
        "create table t (b boolean, n number(38,2), f float, i int)",
        "insert into t select column1::boolean, column2::number(38,2), to_double(column3), \
         column4 from values (true, 2, '0', 1), (false, 0, '1.5', 2), (null, 1, null, 3), \
         (true, null, 'NaN', 4), (false, -1, 'inf', 5)",
    ] {
        svc.execute(&token, sql).unwrap();
    }
    (svc, token)
}

/// Every value of the result, row by row.
fn values((svc, token): &(Service, String), sql: &str) -> Vec<Value> {
    let out = svc
        .execute(token, sql)
        .unwrap_or_else(|e| panic!("{sql}: {}", e.error));
    out.rows.into_iter().flatten().collect()
}

fn letters(session: &(Service, String), sql: &str) -> String {
    let letter = |value| match value {
        Value::Boolean(true) => 't',
        Value::Boolean(false) => 'f',
        Value::Null => '-',
        other => panic!("{sql}: {other:?}"),
    };
    values(session, sql).into_iter().map(letter).collect()
}

#[test]
fn a_number_is_read_as_a_boolean() {
    let session = session();
    for (sql, recorded) in RECORDED {
        assert_eq!(letters(&session, sql), recorded, "{sql}");
    }
}

/// In `CASE x WHEN` and `DECODE` one `BOOLEAN` makes all numbers of the values one.
#[test]
fn a_list_of_values_is_read_alike() {
    let session = session();
    let text = |sql: &str| {
        let values = values(&session, sql);
        let text = |value| match value {
            Value::Text(text) => text,
            other => panic!("{sql}: {other:?}"),
        };
        values.into_iter().map(text).collect::<String>()
    };
    assert_eq!(
        text(
            "select case 2 when 1 then 'x' when true then 'y' else 'n' end, \
             case 0 when true then 'y' when 0 then 'z' else 'n' end, \
             case 2 when 3 then 'x' when false then 'y' else 'n' end"
        ),
        "xzx"
    );
    assert_eq!(
        text(
            "select decode(2, 3, 'x', false, 'y', 'n'), decode(2, 3, 'x', false, 'y'), \
             decode(2, false, 'x', 3, 'y', 'n'), decode(0, 3, 'x', false, 'y', 'n'), \
             decode(2, 3, 'x', 4, 'y', 'n'), decode(2, null, 'x', true, 'y', 'n'), \
             decode(null::int, null, 'x', true, 'y', 'n'), \
             decode(true, false, 'x', 2, 'y', 'n'), decode(1.5, 2.5, 'x', false, 'y', 'n')"
        ),
        "xxyynyxyx"
    );
    // A value that is evaluated once is read the same way.
    assert_eq!(
        text("select decode(random() * 0 + 2, 3, 'x', false, 'y', 'n')"),
        "x"
    );
    assert_eq!(
        text("select case n when b then 'y' else 'n' end from t order by i"),
        "yynnn"
    );
}

/// A list of tuples is read column by column on Snowflake, which is not done.
#[test]
fn a_list_of_tuples_stays_refused() {
    let (svc, token) = session();
    for sql in [
        "select (b, i) in ((2, 1), (0, 3)) from t",
        "select (b, i) not in ((2, 1), (0, null)) from t",
        "select i from t where (b, i) in ((2, 1), (null, 3))",
        "select (2, 1) in ((false, 1), (3, 1))",
    ] {
        assert!(svc.execute(&token, sql).is_err(), "{sql}");
    }
}

#[test]
fn joins_and_subqueries_read_it_too() {
    let session = session();
    let counts = "select \
        (select count(*) from t x join t y on x.b = y.n), \
        (select count(*) from t where b in (select n from t)), \
        (select count(*) from t where n in (select b from t)), \
        (select count(*) from t where n not in (select b from t where b is not null)), \
        (select count(*) from t where b = any (select n from t)), \
        (select count(*) from t where b = (select 5)), \
        (select count(*) from t where b = 1), \
        (select count(*) from t where n = true)";
    let counts: Vec<String> = values(&session, counts)
        .iter()
        .map(|value| format!("{value:?}"))
        .collect();
    let recorded = [8, 4, 4, 0, 4, 2, 2, 3].map(|n| {
        let value = Value::Number {
            unscaled: n,
            scale: 0,
        };
        format!("{value:?}")
    });
    assert_eq!(counts, recorded);
}

/// A `DECODE` with several searches is marked for its conditions. Its results
/// are still typed as those of a `CASE`.
#[test]
fn a_marked_decode_types_its_results() {
    let session = session();
    let types = "select \
        system$typeof(decode(i, 1, object_construct('a', 1), 2, parse_json('1'))), \
        system$typeof(decode(i, 1, '2024-01-02'::date, 2, '2024-01-01 10:00:00 +05:00'::timestamp_tz)) \
        from t where i = 1";
    let types: Vec<String> = values(&session, types)
        .iter()
        .map(|value| match value {
            Value::Text(text) => text.split(['(', '[']).next().unwrap().to_string(),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(types, ["OBJECT", "TIMESTAMP_TZ"]);
}
