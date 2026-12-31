//! A `BOOLEAN` as the default of `LAG` or `LEAD` beside a value of another type, as
//! recorded on Snowflake 2026-12-31 (#1596).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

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
        "create table t (i int, n number(5,0), f float, s varchar(10), b boolean)",
        "insert into t values (1, 5, 1.5, 'a', true), (2, 50, 2.5, '7', false)",
    ] {
        svc.execute(&token, sql).unwrap();
    }
    (svc, token)
}

/// A predicate is no default of a number, a text or a float.
#[test]
fn a_predicate_is_refused() {
    let (svc, token) = session();
    for value in ["100", "i", "n", "f", "s"] {
        for default in [
            "i = 1",
            "i > 1",
            "1 = 1",
            "i is null",
            "i is not null",
            "s like 'a%'",
            "contains(s, 'a')",
            "startswith(s, 'a')",
            "endswith(s, 'a')",
            "s rlike 'a.*'",
            "rlike(s, 'a.*')",
            "equal_null(i, 1)",
            "i in (1, 2)",
            "i between 1 and 2",
            "not (i = 1)",
            "b and i = 1",
            "n <> 0",
            "not (n != 0)",
            "n <> 0.0",
            "i != 0.00",
            "b and f <> .0",
        ] {
            for function in ["lag", "lead"] {
                let sql =
                    format!("select {function}({value}, 1, {default}) over (order by i) from t");
                let error = svc.execute(&token, &sql).err().map(|e| e.error.code);
                assert_eq!(error.as_deref(), Some("001038"), "{sql}");
            }
        }
    }
}

/// Any other `BOOLEAN` makes a number one: TRUE if it is not zero.
#[test]
fn another_boolean_makes_the_number_one() {
    let (svc, token) = session();
    let (t, f, null) = (Value::Boolean(true), Value::Boolean(false), Value::Null);
    for (default, second) in [
        ("true", &t),
        ("false", &f),
        ("b", &f),
        ("not b", &t),
        ("b and b", &f),
        ("not i", &f),
        ("not n", &f),
        ("b and i", &f),
        ("i and b", &f),
        ("b or i", &t),
        ("b or false", &f),
        ("not true", &f),
        ("null::boolean", &null),
        ("i::boolean", &t),
        ("coalesce(b, false)", &f),
        ("iff(true, true, false)", &t),
        ("'true'::boolean", &t),
    ] {
        for value in ["100", "i", "n", "1.5"] {
            let sql = format!("select lead({value}, 1, {default}) over (order by i) from t");
            let out = svc
                .execute(&token, &sql)
                .unwrap_or_else(|e| panic!("{sql}: {}", e.error));
            let got: Vec<Value> = out.rows.into_iter().flatten().collect();
            assert_eq!(got, [t.clone(), second.clone()], "{sql}");
        }
    }
    // What is around the call is planned for a BOOLEAN.
    let sql = "select not lead(n, 1, b) over (order by i) from t order by i";
    let out = svc.execute(&token, sql).unwrap();
    let got: Vec<Value> = out.rows.into_iter().flatten().collect();
    assert_eq!(got, [f, t]);
}
