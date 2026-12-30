//! `CREATE OR ALTER TABLE` over a table that exists (#1427), as recorded on
//! Snowflake 2026-12-30.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

fn session() -> impl Fn(&str) -> Result<Vec<String>, (String, String)> {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let run = move |sql: &str| {
        let out = svc
            .execute(&token, sql)
            .map_err(|e| (e.error.code, e.error.message))?;
        let text = |v: &Value| match v {
            Value::Null => "NULL".to_string(),
            Value::Text(s) => s.clone(),
            Value::Number { unscaled, .. } => unscaled.to_string(),
            other => format!("{other:?}"),
        };
        let row = |r: &Vec<Value>| r.iter().map(text).collect::<Vec<_>>().join("|");
        Ok(out.rows.iter().map(row).collect())
    };
    run("create database d").unwrap();
    run
}

#[test]
fn a_table_that_exists_gets_new_columns_and_loses_the_others() {
    let run = session();
    let rows = |sql: &str| run(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    let done = vec!["Statement executed successfully.".to_string()];
    rows("create or alter table t (a int, b varchar(10)) comment = 'c'");
    rows("insert into t values (1, 'x')");
    assert_eq!(
        rows("create or alter table t (a int, b varchar(10)) comment = 'c'"),
        done
    );
    assert_eq!(
        rows("create or alter table t (a int, b varchar(10), c date)"),
        done
    );
    assert_eq!(rows("select * from t"), ["1|x|NULL"]);
    // The comment that the statement doesn't write goes.
    assert_eq!(
        rows("select comment from d.information_schema.tables where table_name = 'T'"),
        ["NULL"]
    );
    rows("create or alter table t (a int, c date, f int default 5)");
    assert_eq!(rows("select * from t"), ["1|NULL|5"]);
    // Also every column of before.
    rows("create or alter table t (z int)");
    assert_eq!(rows("select * from t"), ["NULL"]);
    // Keys and identity columns that stay as they are.
    let k = "create or alter table k (id int primary key, n int autoincrement, u varchar unique";
    rows(&format!("{k})"));
    rows("insert into k (id) values (1)");
    assert_eq!(rows(&format!("{k})")), done);
    assert_eq!(rows(&format!("{k}, e int)")), done);
    assert_eq!(rows("select id, n, e from k"), ["1|1|NULL"]);
    // A key that refers to the table itself, and a named one.
    let s = "create or alter table s (id int, p int, constraint pk primary key (id), \
             foreign key (p) references s (id))";
    rows(s);
    assert_eq!(rows(s), done);
}

#[test]
fn what_it_cannot_alter_is_refused() {
    let run = session();
    let rows = |sql: &str| run(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    rows("create table t (a int, c date)");
    rows("insert into t values (1, null)");
    rows("create view v as select 1 a");
    rows("create table n (a int, constraint named primary key (a))");
    for (sql, code) in [
        ("create or alter table t (a int, d int, c date)", "000002"),
        ("create or alter table t (c date, a int)", "002008"),
        ("create or alter table t (c date, d int, a int)", "002008"),
        ("create or alter table t (a int, a int)", "002025"),
        (
            "create or alter transient table t (a int, c date)",
            "001521",
        ),
        (
            "create or alter table t (a int, c date, e int not null)",
            "002200",
        ),
        ("create or alter table v (a int)", "001998"),
        // Not altered here, so refused.
        (
            "create or alter table t (a varchar, c date)",
            "SNOWMOCK-0001",
        ),
        (
            "create or alter table t (a int not null, c date)",
            "SNOWMOCK-0001",
        ),
        (
            "create or alter table t (a int default 1, c date)",
            "SNOWMOCK-0001",
        ),
        (
            "create or alter table t (a int comment 'x', c date)",
            "SNOWMOCK-0001",
        ),
        (
            "create or alter table t (a int primary key, c date)",
            "SNOWMOCK-0001",
        ),
        // Another name, none, and a comment (Snowflake takes all three).
        (
            "create or alter table n (a int, constraint other primary key (a))",
            "SNOWMOCK-0001",
        ),
        (
            "create or alter table n (a int primary key)",
            "SNOWMOCK-0001",
        ),
        (
            "create or alter table n (a int, constraint named primary key (a) comment 'x')",
            "SNOWMOCK-0001",
        ),
    ] {
        let (found, message) = run(sql).unwrap_err();
        assert_eq!(found, code, "{sql}: {message}");
    }
    assert_eq!(rows("select a from t"), ["1"]);
    // A refused statement leaves the transaction open.
    rows("begin");
    rows("insert into t values (2, null)");
    run("create or alter table t (c date, a int)").unwrap_err();
    rows("rollback");
    assert_eq!(rows("select a from t"), ["1"]);
}
