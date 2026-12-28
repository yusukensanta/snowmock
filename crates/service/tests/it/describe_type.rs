//! `TYPE = COLUMNS` of `DESCRIBE TABLE | VIEW` (#871). Snowflake's answers
//! are recorded (2026-12-26).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn type_columns_describes_the_columns() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let token = svc
        .login(&credentials, &RequestedContext::default())
        .unwrap()
        .session_token;
    let run = |sql: &str| svc.execute(&token, sql).map_err(|e| e.error);
    for sql in [
        "create database d",
        "create table d.public.r (id int primary key, s varchar(10) not null)",
        "create view d.public.vr as select id, s from d.public.r",
        "create table d.public.\"a \"\"b\" (type int)",
    ] {
        run(sql).unwrap();
    }
    for (with, without) in [
        (
            "DESC /* sqlalchemy:_get_schema_columns */ TABLE d.public.r TYPE = COLUMNS",
            "desc table d.public.r",
        ),
        (
            "describe table d.public.r type='columns';",
            "desc table d.public.r",
        ),
        (
            "desc table d.public.vr type = columns",
            "desc table d.public.vr",
        ),
        (
            "DESC VIEW d.public.vr TYPE = COLUMNS",
            "desc view d.public.vr",
        ),
        (
            "desc table d.public.\"a \"\"b\" type = columns",
            "desc table d.public.\"a \"\"b\"",
        ),
    ] {
        let expected = run(without).unwrap().rows;
        assert!(!expected.is_empty(), "{without}");
        assert_eq!(run(with).unwrap().rows, expected, "{with}");
    }
    let error = run("desc table d.public.r type = nonsense").err().unwrap();
    assert_eq!(error.code, "001008");
    assert_eq!(
        error.message,
        "SQL compilation error:\ninvalid value [nonsense] for parameter 'TYPE'"
    );
    let error = run("desc table d.public.r type = stage").err().unwrap();
    assert_eq!(error.code, "SNOWMOCK-0001");
    let twice = "desc table d.public.r type = columns type = columns";
    match run(twice) {
        Ok(o) => panic!("{:?}", o.rows),
        Err(e) => assert_eq!(e.code, "001003"),
    }
    // A table of that name is no clause.
    run("create table d.public.type (x int)").unwrap();
    run("use schema d.public").unwrap();
    assert_eq!(run("desc table type").unwrap().rows.len(), 1);
}
