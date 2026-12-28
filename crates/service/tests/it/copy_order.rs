//! A `COPY` of a large file takes its rows in the order of the file: the
//! numbers of sequences and `AUTOINCREMENT` columns follow it, and the error is
//! the first bad row's, as on Snowflake (recorded 2026-12-28, #1190).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn a_large_file_is_loaded_in_its_order() {
    let now = Timestamp::from_micros(1_710_072_000_000_000);
    let svc = Service::new(Arc::new(VirtualClock::starting_at(now)));
    let user = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let token = svc
        .login(&user, &RequestedContext::default())
        .unwrap()
        .session_token;
    let run = |sql: &str| svc.execute(&token, sql);
    let ok = |sql: &str| run(sql).unwrap_or_else(|e| panic!("{sql}: {:?}", e.error));
    let unload = |name: &str, first: &str| {
        ok(&format!(
            "copy into @s/{name} from (select {first}, repeat('x', 40) \
             from (select seq4() + 1 as n from table(generator(rowcount => 30000))) order by n) \
             file_format = (type = csv compression = none) single = true \
             max_file_size = 100000000"
        ));
    };
    ok("create database d");
    ok("create stage s");
    ok("create sequence seq order");
    unload("ok.csv", "n::varchar");
    unload(
        "bad.csv",
        "iff(n in (100, 9000, 25000), 'bad' || n, n::varchar)",
    );
    for attempt in 0..3 {
        ok("create or replace sequence seq order");
        ok(
            "create or replace table t (k int, v varchar, a int autoincrement order, \
            s int default seq.nextval)",
        );
        ok("copy into t (k, v) from @s/ok.csv file_format = (type = csv)");
        let out = ok("select count_if(a <> k)::varchar, count_if(s <> k)::varchar from t");
        let none = Value::Text("0".into());
        assert_eq!(out.rows[0], vec![none.clone(), none], "attempt {attempt}");
        let failed = run("copy into t (k, v) from @s/bad.csv file_format = (type = csv)")
            .unwrap_err()
            .error;
        assert!(
            failed.message.contains("bad100'") && failed.message.contains("Row 100,"),
            "attempt {attempt}: {}",
            failed.message
        );
    }
    // A table without numbers names the first bad row too.
    ok("create table plain (k int, v varchar)");
    // Also where the engine computes the values, which it can do in parallel.
    let computed = "copy into plain from (select $1::int, upper($2) from @s/bad.csv) \
                    file_format = (type = csv)";
    let bare = "copy into plain from @s/bad.csv file_format = (type = csv)";
    for (attempt, sql) in [bare, computed].repeat(5).into_iter().enumerate() {
        let failed = run(sql).unwrap_err().error;
        assert!(
            failed.message.contains("bad100'") && failed.message.contains("Row 100,"),
            "attempt {attempt}: {}",
            failed.message
        );
    }
    ok("create table kept (k int, v varchar, a int autoincrement order)");
    ok(
        "copy into kept (k, v) from (select $1::int, upper($2) from @s/ok.csv) \
        file_format = (type = csv)",
    );
    let out = ok("select count_if(a <> k)::varchar from kept");
    assert_eq!(out.rows[0], vec![Value::Text("0".into())]);
}
