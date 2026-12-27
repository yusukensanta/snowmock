//! `database..name` means the `PUBLIC` schema (issue #665), recorded on
//! Snowflake, 2026-12-26.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn an_empty_schema_part_is_public() {
    let clock = VirtualClock::starting_at(Timestamp::from_micros(1_798_200_000_000_000));
    let svc = Service::new(Arc::new(clock));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let token = svc
        .login(&credentials, &RequestedContext::default())
        .unwrap()
        .session_token;
    let mut failed = Vec::new();
    for sql in [
        "create database d",
        "create database e",
        "create table d..t (a int)",
        "insert into d..t values (1)",
        "select a from d..t",
        "select d..t.a from d..t",
        "select t.a from d..t t join d..t u on t.a = u.a",
        "update d..t set a = 2",
        "merge into d..t using d..t s on 1 = 0 when not matched then insert values (s.a)",
        "delete from d..t where a = 9",
        "truncate table d..t",
        "alter table d..t add column b int",
        "describe table d..t",
        "create view d..v as select a from d..t",
        "select * from d..v",
        "describe view d..v",
        "create sequence d..q",
        "select d..q.nextval",
        "create stage d..g",
        "list @d..g",
        "put file:///tmp/a..b.csv @d..g",
        "list @%d..t",
        "create file format d..f type = csv",
        "copy into @d..g/x from (select 1, 2) file_format = (format_name = 'd..f')",
        "copy into d..t from @d..g",
        "create table d..c clone d..t",
        "create table d..l like d..t",
        "create schema d.x clone d.public",
        "grant select on table d..t to role public",
        "show grants on table d..t",
        "comment on table d..t is 'x'",
        "drop table d..c",
        "undrop table d..c",
        "drop view d..v",
    ] {
        if let Err(e) = svc.execute(&token, sql) {
            failed.push(format!("{sql}: {}", e.error.message.replace('\n', " ")));
        }
    }
    assert_eq!(failed, Vec::<String>::new());
    let e = svc
        .execute(&token, "select * from d..nope")
        .map(|_| ())
        .unwrap_err()
        .error;
    assert!(e.message.contains("D.PUBLIC.NOPE"), "{}", e.message);
}
