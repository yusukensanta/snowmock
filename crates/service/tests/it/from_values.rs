//! `FROM a, VALUES (…)` without parentheses around the rows, as recorded on
//! Snowflake on 2026-12-30 (#1460).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn values_behind_a_comma_is_a_table() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        1_798_600_000_000_000,
    ))));
    let token = svc
        .login(
            &Credentials {
                account: None,
                user: Some("values".into()),
            },
            &RequestedContext::default(),
        )
        .unwrap()
        .session_token;
    let rows = |sql: &str| -> Vec<String> {
        let out = svc
            .execute(&token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error.message));
        out.rows
            .iter()
            .map(|row| {
                let cells: Vec<String> = row
                    .iter()
                    .map(|cell| match cell {
                        Value::Text(text) => text.clone(),
                        Value::Number { unscaled, .. } => unscaled.to_string(),
                        other => format!("{other:?}"),
                    })
                    .collect();
                cells.join(" ")
            })
            .collect()
    };
    rows("create database d");
    rows("use schema d.public");
    rows("create table t(a int, s string) as select * from values (1,'x'),(3,'y')");
    for (sql, expected) in [
        (
            "select (s), column1 from t, values (1) order by 1",
            vec!["x 1", "y 1"],
        ),
        (
            "select * from t, values (10), (20) order by 1, 3",
            vec!["1 x 10", "1 x 20", "3 y 10", "3 y 20"],
        ),
        (
            "select * from t, values (10) as v(k), values (20) v2 order by 1",
            vec!["1 x 10 20", "3 y 10 20"],
        ),
        (
            "select * from t, values (10), (20) as v(k), lateral (select t.a + v.k as z) \
             order by 1, 3",
            vec!["1 x 10 11", "1 x 20 21", "3 y 10 13", "3 y 20 23"],
        ),
        (
            "select * from t, values (10), (20) join values (1) w on true order by 1, 3",
            vec!["1 x 10 1", "1 x 20 1", "3 y 10 1", "3 y 20 1"],
        ),
    ] {
        assert_eq!(rows(sql), expected, "{sql}");
    }
    // The items of a list are still named as they are written.
    let out = svc
        .execute(
            &token,
            "select a+1, (select max(column1) from t, values (1)) from t",
        )
        .unwrap();
    assert_eq!(out.columns[0].name, "A+1");
    rows("create view v as select (s), column1 from t, values (1)");
    assert_eq!(rows("select * from v order by 1"), ["x 1", "y 1"]);
    // Snowflake refuses a table behind rows without an alias.
    for sql in [
        "select * from t, values (10), t u",
        "select * from t, values (10), values (20)",
    ] {
        assert_eq!(svc.execute(&token, sql).unwrap_err().error.code, "001003");
    }
}

/// Recorded on Snowflake 2026-12-31 (#1566): a `VALUES` list takes no call that gives new
/// values, also one with a seed, and no `DEFAULT` that stands for one in an `INSERT`. A column
/// that the statement leaves out, `MERGE`, `UPDATE` and `INSERT ALL` take them.
#[test]
fn a_values_list_takes_no_call_that_gives_new_values() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        1_798_700_000_000_000,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("values".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let error = |sql: &str| match svc.execute(&token, sql) {
        Ok(_) => String::new(),
        Err(e) => format!("{} {}", e.error.code, e.error.message),
    };
    let ran = |sql: &str| assert_eq!(error(sql), "", "{sql}");
    ran("create database d");
    ran("use schema d.public");
    ran("create table t (a varchar default uuid_string(), b int, c int default random())");
    for (sql, call) in [
        ("select * from values (uuid_string())", "UUID_STRING()"),
        (
            "select * from values (uuid_string('fe971b24-9572-4005-b22f-351e9c09274d', 'x'))",
            "UUID_STRING('FE971B24-9572-4005-B22F-351E9C09274D', 'X')",
        ),
        ("select * from values (random(5))", "RANDOM(5)"),
        (
            "select * from values (uniform(1, 9, 3))",
            "UNIFORM(1, 9, 3)",
        ),
        ("select * from values (randstr(3, 1))", "RANDSTR(3, 1)"),
        ("select * from values (normal(0, 1, 2))", "NORMAL(0, 1, 2)"),
        ("select * from values (zipf(1, 9, 4))", "ZIPF(1, 9, 4)"),
        ("select * from values ((select random()))", "RANDOM()"),
        (
            "insert into t values (uuid_string(), 1, 2)",
            "UUID_STRING()",
        ),
        ("insert into t (b) values (1), (random())", "RANDOM()"),
        ("insert into t values (default, 1, 2)", "UUID_STRING()"),
        ("insert into t values ('x', 1, default)", "RANDOM()"),
    ] {
        let want =
            format!("002014 SQL compilation error:\nInvalid expression [{call}] in VALUES clause");
        assert_eq!(error(sql), want, "{sql}");
    }
    for sql in [
        "insert into t (b) values (1)",
        "merge into t using (select 7 b) s on t.b = s.b \
         when not matched then insert (a, b, c) values (uuid_string(), s.b, random())",
        "merge into t using (select 8 b) s on t.b = s.b \
         when not matched then insert values (default, s.b, default)",
        "insert all into t values (default, b, default) select 10 b",
        "update t set c = default, a = uuid_string()",
    ] {
        ran(sql);
    }
    // A view is made, and reading it fails.
    ran("create view v as select * from values (random())");
    assert!(error("select * from v").starts_with("002037 "));
}

/// Snowflake has no bare `VALUES` as the body of a `WITH` query; snowmock runs one, whose
/// columns a `*` beside another item must still find.
#[test]
fn a_star_over_a_bare_values_body_reads_the_engines_names() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        1_798_700_000_000_000,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("values".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for sql in [
        "with c as (values (1, 2)) select *, 5 column1 from c",
        "with c as (values (1, 2)), d as (values (3, 4)) select c.*, d.* from c, d",
        "select *, 5 column1 from (values (1, 2) union all values (3, 4))",
    ] {
        if let Err(e) = svc.execute(&token, sql) {
            panic!("{sql}: {}", e.error.message);
        }
    }
}
