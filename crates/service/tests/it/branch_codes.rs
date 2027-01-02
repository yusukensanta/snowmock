//! Types that don't go together, in a conditional or beside an `ARRAY` or an `OBJECT`,
//! have Snowflake's codes (recorded 2027-01-01, #1716). What ran before still runs.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn types_that_do_not_go_together_have_snowflakes_codes() {
    let clock = Arc::new(VirtualClock::starting_at(Timestamp::from_micros(0)));
    let svc = Service::new(clock);
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let run = |sql: &str| svc.execute(&token, sql);
    run("create database d").unwrap();
    run(
        "create table t (n int, s varchar, b boolean, d date, tm time, ts timestamp_ntz, \
         bi binary, a array, o object, v variant)",
    )
    .unwrap();

    for (expr, code) in [
        ("iff(true, n, bi)", "001038"),
        ("case when true then bi else d end", "001038"),
        ("coalesce(n, bi)", "001038"),
        ("coalesce(d, tm)", "001038"),
        ("iff(true, tm, ts)", "001010"),
        ("coalesce(ts, tm)", "001010"),
        ("n in (o)", "001038"),
        ("s in (a)", "001038"),
        ("decode(n, o, 1, 0)", "001038"),
        ("a = o", "001038"),
    ] {
        let error = run(&format!("select {expr} from t")).unwrap_err().error;
        assert_eq!(error.code, code, "{expr}: {}", error.message);
        if code == "001010" {
            assert_eq!(error.sqlstate, "42846", "{expr}");
        }
    }
    for expr in [
        "v in (o)",
        "a in (a)",
        "o = v",
        "decode(a, null, 1, 0)",
        "coalesce(n, v)",
        "iff(true, d, ts)",
    ] {
        run(&format!("select {expr} from t")).unwrap_or_else(|e| panic!("{expr}: {}", e.error));
    }
}

/// The texts of those errors, as the account writes them (recorded 2027-01-02).
#[test]
fn the_texts_name_the_parameter_and_both_types() {
    let clock = Arc::new(VirtualClock::starting_at(Timestamp::from_micros(0)));
    let svc = Service::new(clock);
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;

    for (sql, text) in [
        (
            "select 1 in (object_construct('a', 1))",
            "Can not convert parameter 'OBJECT_CONSTRUCT('a', 1)' of type [OBJECT] into expected \
             type [NUMBER(1,0)]",
        ),
        (
            "select coalesce(current_time, '2024-01-01'::timestamp_ntz)",
            "incompatible types: [TIME(9)] and [TIMESTAMP_NTZ(9)]",
        ),
        ("select - true", "function 'NEGATE': (BOOLEAN)"),
        ("select - current_date", "function 'NEGATE': (DATE)"),
    ] {
        let message = svc.execute(&token, sql).unwrap_err().error.message;
        assert!(message.ends_with(text), "{sql}: {message}");
    }
}

/// A minus that is left out of the statement's plan fails nothing (#1716).
#[test]
fn a_minus_that_is_never_evaluated_fails_nothing() {
    let clock = Arc::new(VirtualClock::starting_at(Timestamp::from_micros(0)));
    let svc = Service::new(clock);
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;

    svc.execute(&token, "create database d").unwrap();
    for sql in [
        "with q as (select -true) select 1",
        "with q as (select -current_date) select 2",
        "explain select -true",
        "create view d.public.w as select -true as x",
    ] {
        svc.execute(&token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error));
    }
    let error = svc
        .execute(&token, "select -true, nocol")
        .unwrap_err()
        .error;
    assert_eq!(error.code, "000904", "{}", error.message);
    // A statement that fails for something else keeps that error.
    let sql = "select -x from (select true x union all select 2)";
    let error = svc.execute(&token, sql).unwrap_err().error;
    assert_eq!(error.code, "SNOWMOCK-0001", "{}", error.message);
}

/// `LIKE`, `BETWEEN` and `COLLATE` of values they don't take, and `LIKE` of a date,
/// as the account answers (recorded 2027-01-02, #1716).
#[test]
fn like_between_and_collate_have_snowflakes_answers() {
    let clock = Arc::new(VirtualClock::starting_at(Timestamp::from_micros(0)));
    let svc = Service::new(clock);
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;

    for (expr, code) in [
        ("array_construct(1) like '%1%'", "001044"),
        ("'x' like array_construct(1)", "001044"),
        ("object_construct('a', 1) between 0 and 10", "001038"),
        ("1 between object_construct('a', 1) and 2", "001038"),
        ("1 collate 'en-ci'", "001045"),
        ("current_date collate 'en-ci'", "001045"),
        // A string has no collations here yet.
        ("'a' collate 'en-ci'", "SNOWMOCK-0001"),
    ] {
        let sql = format!("select {expr}");
        let error = svc.execute(&token, &sql).unwrap_err().error;
        assert_eq!(error.code, code, "{expr}: {}", error.message);
    }
    let sql = "select '2024-02-29'::date like '%-29', '13:45:06.789'::time like '13:45:06', \
               '2024-02-29'::date not like '2024%'";
    let rows = svc.execute(&token, sql).unwrap().rows;
    let expected = [true, true, false].map(snowmock_core::Value::Boolean);
    assert_eq!(rows, [expected]);
}
