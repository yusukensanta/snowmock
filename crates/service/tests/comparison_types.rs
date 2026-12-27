//! Which types compare with which (#760). Recorded on Snowflake 2026-12-26 over
//! an empty table with a column of each type: `=`, `<`, `IN`, `BETWEEN`, a
//! join's `ON`, `CASE x WHEN`, `IN` of a subquery and `IS NOT DISTINCT FROM`
//! all accept and refuse the same pairs.

#![allow(clippy::unwrap_used)]

use std::fmt::Write as _;
use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

const COLUMNS: [&str; 13] = [
    "n", "f", "s", "b", "o", "d", "tm", "ntz", "ltz", "tz", "v", "ob", "a",
];

/// A row for each column on the left, a letter for each on the right: `.` is
/// accepted, `x` is `001038` and `t` is `001010`.
const RECORDED: [&str; 13] = [
    "...x.xxxxx.xx", // n
    "...x.xxxxx.xx", // f
    "...x.......xx", // s
    "xxx.xxxxxxxxx", // b
    "...x.xxxxx.xx", // o
    "xx.xx.x....xx", // d
    "xx.xxx.ttt.xx", // tm
    "xx.xx.t....xx", // ntz
    "xx.xx.t....xx", // ltz
    "xx.xx.t....xx", // tz
    "...x.........", // v
    "xxxxxxxxxx..x", // ob
    "xxxxxxxxxx.x.", // a
];

const FORMS: [&str; 8] = [
    "select {x} = {y} from t",
    "select {x} < {y} from t",
    "select {x} in ({y}, {y}) from t",
    "select {x} between {y} and {y} from t",
    "select 1 from t p join t q on p.{x} = q.{y}",
    "select case {x} when {y} then 1 end from t",
    "select {x} in (select {y} from t) from t",
    "select {x} is not distinct from {y} from t",
];

#[test]
fn what_snowflake_refuses_fails() {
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
        "create table t (n number(38,0), f float, s varchar, b binary, o boolean, d date, tm time, \
         ntz timestamp_ntz, ltz timestamp_ltz, tz timestamp_tz, v variant, ob object, a array)",
    ] {
        svc.execute(&token, sql).map_err(|e| e.error).unwrap();
    }
    let mut report = String::new();
    for form in FORMS {
        writeln!(report, "{form}").unwrap();
        for (x, recorded) in COLUMNS.iter().zip(RECORDED) {
            let got: String = COLUMNS
                .iter()
                .map(|y| {
                    let sql = form.replace("{x}", x).replace("{y}", y);
                    match svc.execute(&token, &sql) {
                        Ok(_) => '.',
                        Err(e) => match e.error.code.as_str() {
                            "001038" => 'x',
                            "001010" => 't',
                            code if code.starts_with("SNOWMOCK") => 'S',
                            _ => 'E',
                        },
                    }
                })
                .collect();
            // `S`: snowmock refuses it for now, with a code of its own.
            let as_recorded = got
                .chars()
                .zip(recorded.chars())
                .all(|(got, recorded)| got == recorded || got == 'S');
            if !as_recorded {
                writeln!(report, "{x:4}{got}  {recorded}").unwrap();
            }
        }
    }
    assert!(report.lines().count() == FORMS.len(), "{report}");
}

/// The statements of #760, which gave FALSE, and values written as constants.
#[test]
fn a_constant_is_of_its_type() {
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
        "create table t (n int, d date, ts timestamp_ntz, v variant)",
        "insert into t select 1, '2024-01-01', '2024-01-01', to_variant(1)",
    ] {
        svc.execute(&token, sql).map_err(|e| e.error).unwrap();
    }
    for condition in [
        "d = 1",
        "1 = d",
        "d <> 1.5",
        "d > true",
        "ts = 1",
        "d is not distinct from 1",
        "decode(d, 1, true, false)",
        "equal_null(d, 1)",
        "d in (1, 2)",
        "d not in (1)",
        "d between '2024-01-01' and 1",
        "case d when 1 then true end",
        "(n, d) in ((1, 2))",
        "n in (select d from t)",
        "d = (select 5)",
        "(select 1) = d",
        "d > (select 0)",
        "d between (select 1) and (select 2)",
        "d = (select n from t limit 1)",
        "d = any (select 1)",
        "d < all (select n from t)",
    ] {
        let out = svc.execute(&token, &format!("select * from t where {condition}"));
        let code = out.err().map(|e| e.error.code);
        assert_eq!(code.as_deref(), Some("001038"), "{condition}");
    }
    for condition in [
        "d = '2024-01-01'",
        "d = ts",
        "n = '1'",
        "v = 1",
        "d + 1 > d",
        "d - d = 0",
        "datediff(day, d, d) = 0",
        "dateadd(day, 1, d) > ts",
        "d > current_date - 10000",
        "d + interval '1 day' > ts",
        "date_part(year, d) = 2024",
        "(select max(d) from t) = d",
        "(select d from t limit 1) = ts",
        "n = (select count(*) from t)",
        "n = (select max(n) from t)",
        "d >= (select min(d) - 1 from t)",
        "d = any (select ts from t)",
        "coalesce(null, d) = d",
        "iff(n = 1, d, null) = d",
        "case when n = 1 then d end = d",
    ] {
        let out = svc.execute(&token, &format!("select * from t where {condition}"));
        let rows = out.map(|o| o.rows.len()).map_err(|e| e.error);
        assert!(rows.is_ok(), "{condition}: {rows:?}");
    }
}

/// `NVL` of two NULLs without a type has none either, as `COALESCE`: it was a
/// `BOOLEAN` (#1009; Snowflake's `SYSTEM$TYPEOF` is `NULL[LOB]` for both).
#[test]
fn nvl_of_two_nulls_has_no_type() {
    let service = snowmock_service::Service::new(std::sync::Arc::new(
        snowmock_core::VirtualClock::starting_at(snowmock_core::Timestamp::from_micros(0)),
    ));
    let credentials = snowmock_service::Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let context = snowmock_service::RequestedContext::default();
    let token = service.login(&credentials, &context).unwrap().session_token;
    let run = |sql: &str| {
        let out = service.execute(&token, sql);
        out.unwrap_or_else(|e| panic!("{sql}: {}", e.error))
    };
    let none = run("select coalesce(null, null)").columns[0].ty;
    for sql in [
        "select nvl(null, null)",
        "select ifnull(null, null)",
        "select nvl(a, b) from (select null a, null b)",
        "select nvl(nvl(null, null), ifnull(null, null))",
    ] {
        assert_eq!(run(sql).columns[0].ty, none, "{sql}");
    }
    // The arguments still count.
    let two = "(select * from values (1), (2))";
    assert_eq!(
        run(&format!("select nvl(max(null), null) from {two}"))
            .rows
            .len(),
        1
    );
    let several = format!("select nvl((select null from {two}), null)");
    assert!(service.execute(&token, &several).is_err());
    // As a boolean it took no other value.
    let out = run("select nvl(nvl(null, null), 'a'), ifnull(ifnull(null, null), 2)");
    assert_eq!(out.rows[0][0], snowmock_core::Value::text("a"));
}
