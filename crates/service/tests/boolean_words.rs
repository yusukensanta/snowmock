//! A string is a boolean only if it is one of Snowflake's words (#600). `TRY_CAST('tr' AS
//! BOOLEAN)` and `TRY_TO_BOOLEAN` of parts of words were NULL on Snowflake (recorded
//! 2026-12-26), where the engine reads `tr` as TRUE.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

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
        "create table d.public.t (i int, b boolean, s varchar)",
        "insert into d.public.t values (1, true, 'tr'), (2, false, ' YES '), (3, null, null)",
    ] {
        assert!(svc.execute(&token, sql).is_ok(), "{sql}");
    }
    (svc, token)
}

#[test]
fn a_part_of_a_word_is_no_boolean() {
    let (svc, token) = session();
    for sql in [
        "select 'tr'::boolean",
        "select 'maybe'::boolean from d.public.t where i > 9",
        "select s::boolean from d.public.t",
        "select cast('fal' as boolean)",
        "select case when 'ye' then 1 end",
        "select i from d.public.t where s::boolean",
        "insert into d.public.t values (4, 'tr', null)",
        "insert into d.public.t (i, b) select 4, 'of'",
        "insert into d.public.t (i, b) select 4, s from d.public.t where i = 1",
        "update d.public.t set b = 'tr' where i = 1",
        "update d.public.t set b = s where i = 1",
        "merge into d.public.t using (select 1 i, 'ye' s) u on d.public.t.i = u.i \
         when matched then update set b = u.s",
        "merge into d.public.t using (select 9 i, 'ye' s) u on d.public.t.i = u.i \
         when not matched then insert (i, b) values (u.i, u.s)",
    ] {
        let error = svc.execute(&token, sql).err().map(|e| e.error.code);
        assert_eq!(error.as_deref(), Some("100037"), "{sql}");
    }
    let out = svc.execute(&token, "select count(*), sum(iff(b, 1, 0)) from d.public.t");
    let row = &out.unwrap().rows[0];
    assert!(
        matches!(row[0], Value::Number { unscaled: 3, .. }),
        "{row:?}"
    );
    assert!(
        matches!(row[1], Value::Number { unscaled: 1, .. }),
        "{row:?}"
    );
}

#[test]
fn the_words_are_booleans() {
    let (svc, token) = session();
    for (sql, expected) in [
        ("select try_cast('tr' as boolean)", Value::Null),
        ("select try_cast(' off ' as boolean)", Value::Boolean(false)),
        ("select 'T'::boolean", Value::Boolean(true)),
        (
            "select try_cast(s as boolean) from d.public.t where i = 2",
            Value::Boolean(true),
        ),
        (
            "select try_cast(s as boolean) from d.public.t where i = 1",
            Value::Null,
        ),
        (
            "select count(*) from d.public.t where i = 2 and s::boolean",
            Value::Number {
                unscaled: 1,
                scale: 0,
            },
        ),
        (
            "select count(*) from d.public.t a join d.public.t b on a.i = b.i \
             where a.i = 2 and b.s::boolean",
            Value::Number {
                unscaled: 1,
                scale: 0,
            },
        ),
    ] {
        let out = svc
            .execute(&token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error));
        assert_eq!(
            format!("{:?}", out.rows[0][0]),
            format!("{expected:?}"),
            "{sql}"
        );
    }
}

/// The function in place of a cast has the cast's field, which unions and recursive
/// queries compare.
#[test]
fn a_cast_keeps_its_field() {
    let (svc, token) = session();
    for sql in [
        "create table d.public.g (s varchar not null)",
        "insert into d.public.g values ('yes'), ('no')",
    ] {
        assert!(svc.execute(&token, sql).is_ok(), "{sql}");
    }
    for (sql, rows) in [
        ("select s::boolean from d.public.g union select true", 2),
        (
            "select try_cast(s as boolean) from d.public.g union select true",
            2,
        ),
        (
            "select s::boolean from d.public.t where i = 2 union select s::boolean from d.public.g",
            2,
        ),
        (
            "with recursive r (i, b) as (select 1, 'yes'::boolean union all select i + 1, \
             (iff(b, 'no', 'yes'))::boolean from r where i < 4) select * from r",
            4,
        ),
        ("select to_boolean('abc') from d.public.g where false", 0),
        ("select iff(false, to_boolean('abc'), true)", 1),
    ] {
        let out = svc
            .execute(&token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error));
        assert_eq!(out.rows.len(), rows, "{sql}");
    }
}
