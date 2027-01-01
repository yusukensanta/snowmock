//! `at` and `before` as names: an alias of a table (recorded 2027-01-01,
//! `tests/recorded_time_travel/syntax.txt`) and a column, whose text stays.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn a_column_named_at_keeps_its_header() {
    let clock = VirtualClock::starting_at(Timestamp::from_micros(0));
    let svc = Service::new(Arc::new(clock));
    let credentials = Credentials {
        account: None,
        user: Some("names".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let header = |sql: &str| {
        let out = svc.execute(&token, sql);
        let out = out.unwrap_or_else(|e| panic!("{sql}: {}", e.error));
        let names: Vec<String> = out.columns.iter().map(|c| c.name.clone()).collect();
        names.join("|")
    };
    for sql in [
        "create database d",
        "create table t (at int, before int, zed int)",
        "insert into t (at, before) values (1, 2)",
        "create table at (at int)",
        "create table before (before int)",
        "create table zed (zed int)",
        "create table d2 (at date)",
    ] {
        header(sql);
    }
    assert_eq!(header("select at, before from t"), "AT|BEFORE");
    assert_eq!(header("select at + 1, before from t"), "AT + 1|BEFORE");
    assert_eq!(
        header("select case when at > 0 then at else before end from t where at = 1 order by at"),
        "CASE WHEN AT > 0 THEN AT ELSE BEFORE END"
    );
    assert_eq!(
        header("select at.at + 1, at.before from t at"),
        "AT.AT + 1|BEFORE"
    );
    assert_eq!(header("select before.at before from t before"), "BEFORE");
    // The text of a name stays in every place, as with any other name.
    for sql in [
        "select all {} + 1 from t",
        "select count(all {}) from t",
        "select {} is distinct from 1 from t",
        "select 1 is distinct from {} from t",
        "select 'a' rlike {}::varchar from t",
        "select (select max({}) from {})",
        "select exists(select 1 from {} where {} = 2)",
        "select (select at {} from t)",
        "select (select {}.at from t {})",
        "select (select {}.at from t {}) + 1, 2 + 3",
        "select {}.at + 1 from t {} union all select 1.5",
        "select * from (select {}.at from t {} union select '5') {}",
        "select count(distinct {}.at, {}.before) from t {}",
        "with recursive r as (select {}.at n from t {} union all select r.n + 1.5 from r join t {} \
         on r.n < 3) select * from r {}",
    ] {
        for name in ["at", "before"] {
            let other = header(&sql.replace("{}", "zed"));
            let other = other.replace("ZED", &name.to_uppercase());
            assert_eq!(header(&sql.replace("{}", name)), other, "{sql}");
        }
    }
    header("create table k (i int default (select max(at.at) from t at))");
    header("create view v (x) as select at.at from t at");
    assert_eq!(header("select * from v before"), "X");
    header("create view w as select before.at, before.zed + 1 as more from t before");
    assert_eq!(header("select * from w at"), "AT|MORE");
    let read = "select \"EXTRACT(YEAR FROM AT)\" from (select extract(year from at) from d2)";
    header(read);
}
