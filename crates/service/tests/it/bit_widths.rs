//! The bit functions of a computed constant keep the type that was planned
//! (#1412); the widths are those recorded from Snowflake 2026-12-30.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn a_table_of_computed_constants() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let run = |sql: &str| {
        svc.execute(&token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
    };
    run("create database d");
    run(
        "create table a as select bitand('1' || '', 3) c, bitand('1', 3) lit, \
         bitand('100' || '', 3) d, bitnot('5' || '') g, bitshiftleft('1' || '', 3) h, \
         bitor('1'::varchar, 2) e, getbit('5'::varchar, 0) b",
    );
    let types: Vec<Value> = (run("describe table a").rows.iter())
        .map(|row| row[1].clone())
        .collect();
    let expected = [13, 2, 13, 13, 38, 19, 13].map(|p| Value::text(format!("NUMBER({p},0)")));
    assert_eq!(types, expected);
    run(
        "create table g as select bitand(concat('1', ''), 3) c, bitand(1 + 1, 3) n, \
         bitand(abs(-100000), 3) m, bitor(1 + 1, 3) o, getbit(2 * 8, 4) p",
    );
    run("select * from g");
    // An argument that names a column which folding takes away.
    run("create table s (v varchar)");
    run("insert into s values ('7')");
    run("create table c as select bitand(coalesce('1', v), 3) a, \
         bitand(iff(true, '1', v), 3) b, getbit(case when 1 = 0 then v else '1' end, 0) c from s");
    run("update c set a = bitand(nvl('1', 'x'), 3)");
}
