//! `QUALIFY` without a `FROM`, and without a window function (#761), as
//! recorded on Snowflake 2026-12-26.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn as_recorded() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let run = |sql: &str| {
        svc.execute(&token, sql)
            .map(|out| out.rows.len())
            .map_err(|e| (e.error.code, e.error.message))
    };
    for (sql, rows) in [
        ("select 1 qualify row_number() over (order by 1) = 1", 1),
        ("select 1 qualify row_number() over (order by 1) = 2", 0),
        ("select 1, 2 qualify count(*) over () = 1", 1),
        (
            "select sum(1) qualify row_number() over (order by 1) = 1",
            1,
        ),
        (
            "select (select 1 qualify row_number() over (order by 1) = 1)",
            1,
        ),
        (
            "select distinct 1 qualify row_number() over (order by 1) = 1",
            1,
        ),
        (
            "select 1 union all select 2 qualify row_number() over (order by 1) = 1",
            2,
        ),
        (
            "select 1 where 1 = 0 qualify row_number() over (order by 1) = 1",
            0,
        ),
        (
            "select 1 as a, row_number() over (order by 1) as r qualify r = 1",
            1,
        ),
    ] {
        assert_eq!(run(sql), Ok(rows), "{sql}");
    }
    for (sql, position) in [
        ("select 1 qualify true", 9),
        ("select 1 as a qualify a = 1", 14),
        ("select 1 from (select 1 x) qualify true", 27),
        ("select count(*) from (select 1 x) qualify true", 34),
        ("select (select count(*) over ()) qualify true", 33),
    ] {
        let message = format!(
            "SQL compilation error: error line 1 at position {position}\nfound QUALIFY clause but \
             no window function."
        );
        assert_eq!(run(sql), Err(("000992".to_string(), message)), "{sql}");
    }
}

/// A column called `qualify` stays a column, and a view is checked too.
#[test]
fn other_uses_of_the_word() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let code = |sql: &str| svc.execute(&token, sql).err().map(|e| e.error.code);
    for sql in [
        "create database d",
        "create table k (qualify int, a int)",
        "select a + qualify, -qualify, a = qualify from k",
        "select case when qualify = 1 then 2 end, not qualify = 1 from k",
        "select a as x, a * qualify from k",
        "select qualify from k",
        "select a qualify from k",
    ] {
        assert_eq!(code(sql), None, "{sql}");
    }
    for sql in [
        "create view w as select 1 as a qualify true",
        "create view w as select a from k qualify true",
        "select 1 is distinct from 2 qualify true",
    ] {
        assert_eq!(code(sql).as_deref(), Some("000992"), "{sql}");
    }
    let many = format!("select 1{}", " + qualify".repeat(20_000));
    assert!(code(&many).is_some());
}
