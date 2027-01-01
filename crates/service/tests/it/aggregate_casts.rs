//! Aggregates of a column and of its cast in one SELECT, and `MEDIAN` of integers
//! (#644), as recorded on Snowflake 2026-12-26.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

/// Each column as its name, value and type.
fn answer(svc: &Service, token: &str, sql: &str) -> Vec<String> {
    let out = svc
        .execute(token, sql)
        .unwrap_or_else(|e| panic!("{sql}: {}", e.error));
    let cells = out.rows[0].iter().zip(&out.columns);
    cells
        .map(|(value, column)| {
            let value = match value {
                Value::Null => "NULL".into(),
                Value::Float(f) => f.to_string(),
                Value::Number { unscaled, scale } => format!("{unscaled}e-{scale}"),
                other => panic!("{other:?}"),
            };
            format!("{} {value} {}", column.name, column.ty)
        })
        .collect()
}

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
        "use schema d.public",
        "create table t (i int, s varchar, v variant)",
        "insert into t select 1, 'ab', to_variant('3') union all \
         select 2, 'abc', to_variant(4)",
    ] {
        assert!(svc.execute(&token, sql).is_ok(), "{sql}");
    }
    (svc, token)
}

#[test]
fn an_aggregate_of_a_column_and_of_its_cast() {
    let (svc, token) = session();
    assert_eq!(
        answer(&svc, &token, "select avg(i), avg(i::float) from t"),
        ["AVG(I) 1500000e-6 NUMBER(38,6)", "AVG(I::FLOAT) 1.5 FLOAT"]
    );
    assert_eq!(
        answer(
            &svc,
            &token,
            "select median(v::int), median(v::float) from t"
        ),
        [
            "MEDIAN(V::INT) 3500e-3 NUMBER(38,3)",
            "MEDIAN(V::FLOAT) 3.5 FLOAT"
        ]
    );
    for sql in [
        "select sum(i), sum(i::float) from t",
        "select median(i), median(i::float) from t",
        "select var_pop(i), var_pop(i::float) from t",
        "select min(i), min(i::float), count(i), count(i::float) from t",
        "select avg(i), avg(i::number(10,2)), avg(i::number(10,3)) from t",
        "select avg(i) over (), avg(i::float) over () from t",
        "select sum(i), sum(i::float) from t group by i order by sum(i)",
        "select sum(i::float) from t having sum(i) > 0",
        "select sum(i) + sum(i::float), sum(i) from t",
        "select count_if(i > (select avg(i) from t)), count_if(i > (select min(i) from t)) from t",
        "select sum(i::int + (select 1)), sum(i::int + (select 2)) from t",
        "select sum(i::float + (select 1)) over (), sum(i::float + (select 2)) over () from t",
        "select grouping(i::float), sum(i::float) from t group by rollup(i::float)",
    ] {
        answer(&svc, &token, sql);
    }
}

#[test]
fn a_median_of_integers_is_a_number() {
    let (svc, token) = session();
    for (sql, expected) in [
        ("select median(i::int) from t", "1500e-3 NUMBER(38,3)"),
        // Recorded on Snowflake: its `LENGTH` is a `NUMBER(18,0)`.
        ("select median(length(s)) from t", "2500e-3 NUMBER(21,3)"),
    ] {
        let got = answer(&svc, &token, sql);
        assert!(got[0].ends_with(expected), "{sql}: {got:?}");
    }
}

#[test]
fn a_count_has_its_digits_where_the_type_counts() {
    let (svc, token) = session();
    // Snowflake refuses this with `001090` too (recorded 2026-12-31).
    let sql = "select * from (select length(s) n, ascii(s) m from t) unpivot (v for k in (n, m))";
    let found = svc.execute(&token, sql).map_err(|e| e.error.code.clone());
    assert_eq!(found.err().as_deref(), Some("001090"), "{sql}");
    // It refuses a number as the condition of a `CASE` (`001038`), but runs one
    // on a later clause of a `MERGE`; both ran here before the count had digits.
    for sql in [
        "select case when length(s) then 1 end from t",
        "merge into t using (select 'x' k) u on false when not matched and length(u.k) then insert (s) values (u.k)",
    ] {
        let found = svc.execute(&token, sql).map_err(|e| e.error.code.clone());
        assert_eq!(found.err(), None, "{sql}");
    }
}
