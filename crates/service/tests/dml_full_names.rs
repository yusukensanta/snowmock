//! A data change knows the full name of the table it changes, and of a `MERGE`
//! source, also where the statement writes a short one (#756).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn a_full_name_reads_the_table_that_the_short_one_means() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        1_798_200_000_000_000,
    ))));
    let token = svc
        .login(
            &Credentials {
                account: None,
                user: Some("names".into()),
            },
            &RequestedContext::default(),
        )
        .unwrap()
        .session_token;
    let run = |sql: &str| svc.execute(&token, sql).map_err(|e| e.error.code);
    for sql in [
        "create database d",
        "use schema d.public",
        "create schema o",
        "use schema d.public",
        "create table t (id int)",
        "create table s (id int)",
        "create table o.t (id int)",
        "create view v as select id from s",
    ] {
        run(sql).unwrap();
    }
    for sql in [
        "delete from t where public.t.id = 1",
        "delete from t where d.public.t.id = 1",
        "update t set id = public.t.id where d.public.t.id = 1",
        "delete from t where exists (select 1 from s where s.id = public.t.id)",
        "merge into t using s on public.t.id = public.s.id when matched then delete",
        "merge into t using s on d.public.t.id = s.id when matched and public.s.id = 1 then delete",
        "delete from o.t where o.t.id = 1",
        "merge into t using v on public.v.id = t.id when matched then delete",
        "delete from t using s where d.public.t.id = s.id",
        "update t set id = d.public.t.id + 1",
    ] {
        assert!(run(sql).is_ok(), "{sql}: {:?}", run(sql));
    }
    for sql in [
        "delete from t where o.t.id = 1",
        "delete from o.t where public.t.id = 1",
        "merge into t using s on o.t.id = s.id when matched then delete",
    ] {
        assert_eq!(run(sql).unwrap_err(), "000904", "{sql}");
    }
}
