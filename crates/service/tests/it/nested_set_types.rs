//! A set operation around a subquery or CTE whose column mixes numbers and
//! texts takes that column's type (#1305). The types and values are
//! Snowflake's, recorded 2026-12-29.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

/// The number as Snowflake writes it.
fn written(value: &Value) -> String {
    match *value {
        Value::Number { unscaled, scale: 0 } => unscaled.to_string(),
        Value::Number { unscaled, scale } => {
            let one = 10_i128.pow(u32::from(scale));
            let width = usize::from(scale);
            format!("{}.{:0width$}", unscaled / one, unscaled % one)
        }
        Value::Float(float) => format!("{float:e}"),
        ref other => format!("{other:?}"),
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn the_outer_column_has_the_type_of_the_inner_one() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let inner = "(select 1 x union all select '2')";
    for (sql, ty, values) in [
        (
            format!("select x from {inner} union all select 7"),
            "NUMBER(1,0)",
            "1 2 7",
        ),
        (
            format!("select x from (select x from {inner}) union all select 7"),
            "NUMBER(1,0)",
            "1 2 7",
        ),
        (
            format!("select 7 union all select x from {inner}"),
            "NUMBER(1,0)",
            "1 2 7",
        ),
        (
            "with c as (select x from (select 1e20::float x union all select '0.1')) \
             select x from c union all select 7"
                .to_string(),
            "FLOAT",
            "1e-1 1e20 7e0",
        ),
        (
            format!(
                "select x from (select x from {inner} union all select 7) union all select 1.25"
            ),
            "NUMBER(3,2)",
            "1.00 1.25 2.00 7.00",
        ),
        (
            "select x from (select 1 x union all select '2.50') union all select 7 union all \
             select x from (select 10.125 x union all select '3')"
                .to_string(),
            "NUMBER(5,3)",
            "1.000 10.125 2.500 3.000 7.000",
        ),
        (
            "with a as (select 1 x union all select '2') select x from a union all select x from a"
                .to_string(),
            "NUMBER(1,0)",
            "1 1 2 2",
        ),
        (
            format!("select x + 0 from {inner} union all select 7"),
            "NUMBER(2,0)",
            "1 2 7",
        ),
        (
            format!("select x from {inner} union all select '7.5'"),
            "NUMBER(2,1)",
            "1.0 2.0 7.5",
        ),
        (
            format!("select x from {inner} except select 2"),
            "NUMBER(1,0)",
            "1",
        ),
        (
            format!("select max(x) from {inner} union all select 7.5"),
            "NUMBER(2,1)",
            "2.0 7.5",
        ),
        (
            format!("select (select max(x) from {inner}) union all select 7"),
            "NUMBER(1,0)",
            "2 7",
        ),
        (
            "select x from (select 1 x union all select 2) union all select '7'".to_string(),
            "NUMBER(1,0)",
            "1 2 7",
        ),
        (
            format!("select x from (select x from {inner} union all select 1.5::float) union all select '7'"),
            "FLOAT",
            "1.5e0 1e0 2e0 7e0",
        ),
        (
            format!("select x from (select x from {inner} union all select 1.5::float) union all select 7.5"),
            "FLOAT",
            "1.5e0 1e0 2e0 7.5e0",
        ),
        (
            "select x from (select x from (select 1 x union all select 2) union all select 1.5::float) \
             union all select '7'".to_string(),
            "FLOAT",
            "1.5e0 1e0 2e0 7e0",
        ),
        (
            format!("with c as (select x from {inner}), d as (select x from c union all select 1.5::float) \
             select x from d union all select '7'"),
            "FLOAT",
            "1.5e0 1e0 2e0 7e0",
        ),
        (
            "select x from (select 1e0::float x union all select x from (select 1 y, 1 x union all \
             select '2', '2')) union all select '7'".to_string(),
            "FLOAT",
            "1e0 1e0 2e0 7e0",
        ),
        (
            "select x from (select x from (select 1e0::float x union all select '2')) union all select '7'".to_string(),
            "FLOAT",
            "1e0 2e0 7e0",
        ),
    ] {
        let out = svc.execute(&token, &sql);
        let out = out.unwrap_or_else(|e| panic!("{sql}: {}", e.error));
        let mut got: Vec<String> = out.rows.iter().map(|row| written(&row[0])).collect();
        got.sort();
        assert_eq!(
            (
                out.columns[0].ty.to_string().as_str(),
                got.join(" ").as_str()
            ),
            (ty, values),
            "{sql}"
        );
    }
}
