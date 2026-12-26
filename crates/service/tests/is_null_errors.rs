//! `IS [NOT] NULL` doesn't drop the errors of what it is asked about (#599), as
//! recorded on Snowflake 2026-12-26.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn what_fails_fails_under_is_null() {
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
        "create table d.public.n (s varchar not null, p varchar not null, x float not null)",
        "insert into d.public.n values ('abc', '(', -1)",
    ] {
        assert!(svc.execute(&token, sql).is_ok(), "{sql}");
    }
    for (value, code) in [
        ("regexp_like(s, p)", "100048"),
        ("regexp_count(s, p)", "100048"),
        ("regexp_instr(s, p)", "100048"),
        ("regexp_replace(s, p, '')", "100048"),
        ("regexp_substr(s, p)", "100048"),
        ("editdistance(s, p, s)", "100038"),
        ("ln(x)", "100043"),
        ("s::int", "100038"),
        ("s::boolean", "100037"),
        ("s::date", "100040"),
        ("sqrt(x) + 1", "100044"),
    ] {
        for sql in [
            format!("select {value} is null from d.public.n"),
            format!("select 1 from d.public.n where {value} is null"),
            format!("select 1 from d.public.n where {value} is not null"),
        ] {
            let error = svc.execute(&token, &sql).err().map(|e| e.error.code);
            assert_eq!(error.as_deref(), Some(code), "{sql}");
        }
    }
    for (sql, code) in [
        (
            "select a is null from (select ln(x) a from d.public.n)",
            "100043",
        ),
        (
            "with c as (select s::int a from d.public.n) select count(*) from c where a is not null",
            "100038",
        ),
        (
            "select 1 from (select a from (select s::int a from d.public.n) q order by 1) \
             where a is null",
            "100038",
        ),
    ] {
        let error = svc.execute(&token, sql).err().map(|e| e.error.code);
        assert_eq!(error.as_deref(), Some(code), "{sql}");
    }
    for sql in [
        "select ln(x) is null, grouping(ln(x) is null) from d.public.n where x > 0 \
         group by ln(x) is null",
        "select grouping(s::int is not null), count(*) from d.public.n where x > 0 \
         group by grouping sets (s::int is not null, ())",
        "select ln(x) is null from d.public.n where x > 0 group by 1",
    ] {
        let out = svc.execute(&token, sql);
        assert!(out.is_ok(), "{sql}: {:?}", out.err().map(|e| e.error));
    }
    // What has a result for every row is as before.
    for sql in [
        "select 1 from d.public.n where s is null",
        "select 1 from d.public.n where upper(s) is null",
        "select 1 from d.public.n where regexp_like(s, 'a.*') is null",
    ] {
        let out = svc.execute(&token, sql).unwrap();
        assert!(out.rows.is_empty(), "{sql}");
    }
}
