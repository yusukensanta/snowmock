//! `FROM DUAL`, as Snowflake has it (recorded 2027-01-02, #1780).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn dual_is_one_row_whatever_else_has_the_name() {
    let clock = Arc::new(VirtualClock::starting_at(Timestamp::from_micros(0)));
    let svc = Service::new(clock);
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let rows = |sql: &str| {
        svc.execute(&token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error))
            .rows
    };
    let one = Value::Number {
        unscaled: 1,
        scale: 0,
    };
    // Without a current database.
    assert_eq!(rows("select 1 from DuAl"), [[one]]);
    rows("create database d");
    rows("create table dual (y int)");
    rows("insert into dual values (5)");
    let five = Value::Number {
        unscaled: 5,
        scale: 0,
    };
    // The built-in one beats the table, and a `WITH` query of the name.
    assert_eq!(rows("select * from dual"), [[Value::Null]]);
    assert_eq!(
        rows("with dual as (select 7 x) select * from dual"),
        [[Value::Null]]
    );
    assert_eq!(rows("select d.column1 from dual d"), [[Value::Null]]);
    // Also where a `WITH` query of the name is further out, or reads it.
    for sql in [
        "with dual as (select 1 x) select * from (with dual as (select 2 x) select * from dual)",
        "with dual as (select * from dual) select * from dual",
    ] {
        assert_eq!(rows(sql), [[Value::Null]], "{sql}");
    }
    assert_eq!(rows("select * from dual sample (0 rows)").len(), 0);
    // Quoted and qualified names are the table.
    for sql in ["select * from \"DUAL\"", "select * from public.dual"] {
        assert_eq!(rows(sql), [[five.clone()]], "{sql}");
    }
    for (sql, code) in [
        ("select dual.column1 from dual", "000904"),
        ("select dual.* from dual", "002001"),
    ] {
        let error = svc.execute(&token, sql).unwrap_err().error;
        assert_eq!(error.code, code, "{sql}");
    }
}
