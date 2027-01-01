//! Arithmetic beside an untyped `NULL`, as Snowflake answers (recorded
//! 2027-01-01, #1716).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn null_beside_a_number_a_string_or_a_variant() {
    let clock = Arc::new(VirtualClock::starting_at(Timestamp::from_micros(0)));
    let svc = Service::new(clock);
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let run = |sql: &str| svc.execute(&token, sql).unwrap();
    run("create database d");
    run("create table t (n number(10,2), w number(20,6), s varchar, v variant)");
    run("insert into t select 1.25, 1, 'a', to_variant('b')");

    let types = run(
        "select system$typeof(n + null), system$typeof(null - w), system$typeof(n * null), \
         system$typeof(null % null), system$typeof(-null), system$typeof(s * null), \
         system$typeof(null / v) from t",
    );
    let text = |t: &str| Value::Text(t.into());
    assert_eq!(
        types.rows[0],
        [
            text("NUMBER(19,2)"),
            text("NUMBER(21,6)"),
            text("NUMBER(28,2)"),
            text("NUMBER(2,0)"),
            text("NUMBER(18,0)"),
            text("FLOAT[DOUBLE]"),
            text("FLOAT[DOUBLE]"),
        ]
    );
    // Neither the string nor the VARIANT is read.
    let values = run("select s + null, null - s, 'a' + null, v / null, null % v from t");
    assert_eq!(values.rows[0], vec![Value::Null; 5]);
    // Two columns that are alike but for the column beside NULL.
    assert_eq!(
        run("select v / null, s / null from t").rows[0],
        vec![Value::Null; 2]
    );
    // Two expressions that are alike but for the column stay two keys.
    run("create table u (s varchar, t varchar, v variant)");
    run("insert into u select 'a', 'b', to_variant('c')");
    let keys =
        run("select s + null, t + null, v + null from u group by s + null, t + null, v + null");
    assert_eq!(keys.rows[0], vec![Value::Null; 3]);
    run("select s / null, t / null, v % null from u group by all");
    // `-NULL` is a number, so a string column refuses it as a default.
    run("create table d (n number default -null)");
    for ty in ["varchar", "boolean", "variant"] {
        let sql = format!("create table e (a {ty} default -null)");
        svc.execute(&token, &sql).unwrap_err();
    }
    // What stays: beside a number a string is read, and a VARIANT too.
    for sql in ["select s + 1 from t", "select v / 1 from t"] {
        svc.execute(&token, sql).unwrap_err();
    }
}
