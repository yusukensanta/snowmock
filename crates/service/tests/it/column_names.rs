//! Names a written column list can't have: `"$1"` (#1335) and one name twice
//! (#1409), as recorded on Snowflake 2026-12-30.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn a_place_is_no_name_in_a_written_list() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let run = |sql: &str| svc.execute(&token, sql).map(|_| ()).map_err(|e| e.error);
    run("create database d").unwrap();
    run("create table t (x int, y text)").unwrap();
    for (sql, name) in [
        ("create table n (\"$1\" int)", "$1"),
        ("create table n (\"$01\" int)", "$01"),
        (
            "create temporary table n (a int, \"$2\" int, \"$3\" int)",
            "$2",
        ),
        ("create or alter table n (\"$1\" int)", "$1"),
        // Before anything is looked up.
        ("create table if not exists t (\"$1\" int)", "$1"),
        ("create table nowhere.n (\"$1\" int)", "$1"),
        ("alter table if exists nope add column \"$1\" int", "$1"),
        (
            "alter table t add column if not exists x int, \"$7\" int",
            "$7",
        ),
        ("create view v (\"$1\", b) as select 1", "$1"),
        (
            "create materialized view m (\"$1\") as select x from t",
            "$1",
        ),
        ("create table n (\"$1\") as select 1", "$1"),
        ("create table n (a, \"$2\" int) as select 1, 2", "$2"),
        // Also beside clauses that are kept or refused on their own.
        ("create table n (\"$1\" int) change_tracking = true", "$1"),
        ("create table n (\"$1\" int) cluster by (\"$1\")", "$1"),
        ("create or replace table n (\"$1\" int) copy grants", "$1"),
        (
            "create table n (\"$1\" int) data_retention_time_in_days = 1",
            "$1",
        ),
        (
            "create or replace view v (\"$1\") copy grants as select 1",
            "$1",
        ),
        (
            "create materialized view m (a, \"$2\") cluster by (a) as select x, y from t",
            "$2",
        ),
    ] {
        let error = run(sql).unwrap_err();
        assert_eq!(
            (error.code.as_str(), error.sqlstate.as_str()),
            ("002044", "42601"),
            "{sql}: {error}"
        );
        assert_eq!(
            error.message,
            format!("SQL compilation error:\nUnsupported column name '{name}'"),
            "{sql}"
        );
    }
    // Other names with `$`, a renamed column, and one that a query names.
    for sql in [
        "create table a (\"$A\" int, \"$1a\" int, \"A$1\" int, \"$\" int)",
        "alter table t rename column y to \"$6\"",
        "create table q as select 1 as \"$1\"",
        "create view w as select 1 as \"$1\"",
        "create table l like q",
        "insert into q (\"$1\") values (2)",
        "select \"$1\" from w",
    ] {
        run(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
}

#[test]
fn a_table_has_no_column_twice() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let run = |sql: &str| svc.execute(&token, sql).map(|_| ()).map_err(|e| e.error);
    run("create database d").unwrap();
    run("create table t (x int)").unwrap();
    for (sql, name) in [
        ("create table n (a int, a int)", "A"),
        ("create table n (a int, A text)", "A"),
        // The first name that repeats one before it.
        ("create table n (a int, b int, b int, a int)", "B"),
        ("create temporary table n (a int, a int)", "A"),
        (
            "create transient table n (a int, a int) cluster by (a)",
            "A",
        ),
        ("create or replace table t (a int, a int)", "A"),
        ("create or replace table t (a int, a int) copy grants", "A"),
        ("create table if not exists t (a int, a int)", "A"),
        ("create table n (a int, a int) change_tracking = true", "A"),
    ] {
        let error = run(sql).unwrap_err();
        assert_eq!(
            (error.code.as_str(), error.sqlstate.as_str()),
            ("002025", "42S21"),
            "{sql}: {error}"
        );
        assert_eq!(
            error.message,
            format!("SQL compilation error:\nduplicate column name '{name}'"),
            "{sql}"
        );
    }
    // What Snowflake reports before the names.
    for (sql, code) in [
        ("create table t (a int, a int)", "002002"),
        ("create table nowhere.n (a int, a int)", "002003"),
        (
            "create table if not exists nowhere.n (a int, a int)",
            "002003",
        ),
        (
            "create table n (a int, a int, primary key (nope))",
            "000904",
        ),
        (
            "create table n (a int default 1 autoincrement, a int)",
            "002092",
        ),
    ] {
        assert_eq!(run(sql).unwrap_err().code, code, "{sql}");
    }
    // The table that was to be replaced still stands, and names that differ
    // in case are two.
    run("select x from t").unwrap();
    run("select * from n").unwrap_err();
    run("create table n (\"a\" int, a int)").unwrap();
    // It leaves an open transaction open.
    run("begin").unwrap();
    run("insert into t values (1)").unwrap();
    run("create table m (a int, a int)").unwrap_err();
    run("create or replace table t (a int, a int)").unwrap_err();
    run("rollback").unwrap();
    let count = svc.execute(&token, "select count(*) from t").unwrap().rows;
    assert_eq!(
        count[0][0],
        Value::Number {
            unscaled: 0,
            scale: 0
        }
    );
}

#[test]
fn a_wildcard_over_several_sources_with_a_table_can_repeat_a_name() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let run = |sql: &str| svc.execute(&token, sql);
    run("create database d").unwrap();
    run("create table r as select 1 a, 2 b").unwrap();
    run("create table s as select 3 c").unwrap();
    // As recorded on Snowflake 2026-12-30: all the columns, then the item.
    for (sql, names, row) in [
        ("select *, a from r, s", "A B C A", [1, 2, 3, 1]),
        ("select *, a from r join s on true", "A B C A", [1, 2, 3, 1]),
        ("select *, a from r, (select 3 c)", "A B C A", [1, 2, 3, 1]),
        ("select *, c from s x, r y", "C A B C", [3, 1, 2, 3]),
        (
            "select *, a from d.public.r, s where c > 0",
            "A B C A",
            [1, 2, 3, 1],
        ),
    ] {
        let out = run(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        let found: Vec<&str> = out.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(found.join(" "), names, "{sql}");
        let row: Vec<Value> = row
            .iter()
            .map(|&n| Value::Number {
                unscaled: n,
                scale: 0,
            })
            .collect();
        assert_eq!(out.rows, vec![row], "{sql}");
    }
}

/// `HAVING` and `QUALIFY` by a name that two items have (#249), as recorded on
/// Snowflake 2026-12-30.
#[test]
fn a_repeated_alias_is_ambiguous_in_having_and_qualify() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let run = |sql: &str| svc.execute(&token, sql).map(|out| out.rows.len());
    run("create database d").unwrap();
    run("create table r as select 1 a, 2 b").unwrap();
    for sql in [
        "select a as q, b as q from r group by a, b having q = 1",
        "select a as q, a as q from r group by a having q = 1",
        "select sum(a) as q, sum(a) as q from r having q > 0",
        "select sum(a) as q, 2 as q from r having q > 0",
        "select 1 as a, 2 as a having a = 1",
        "select a as q, b as q from r qualify q = 1 and row_number() over (order by a) = 1",
    ] {
        let error = run(sql).unwrap_err().error;
        assert_eq!(
            (error.code.as_str(), error.sqlstate.as_str()),
            ("002028", "42601"),
            "{sql}: {error}"
        );
    }
    // Nothing that would be stored is made.
    for sql in [
        "create view v as select a as q, b as q from r group by a, b having q = 1",
        "create view v (x, y) as select a as q, b as q from r group by a, b having q = 1",
        "create view v as select a from (select 1 a, 2 a)",
        "create table c (x int, y int) as select a as q, b as q from r group by a, b having q = 1",
    ] {
        assert_eq!(run(sql).unwrap_err().error.code, "002028", "{sql}");
    }
    // A column of a table wins, names that differ in case are two, and a query
    // inside reads its own.
    for sql in [
        "select a as a, b as a from r group by 1, b having a = 1",
        "select a as a, b as a from r qualify a = 1 and row_number() over (order by b) = 1",
        "select a as q, b as \"q\" from r group by a, b having q = 1",
        // A column that only the right side of `BY NAME` has is one too.
        "select a as b, a as b from (select a from r union all by name select 2 as b) \
         group by a, b having b = 2",
        "select a as q, b as q from r group by a, b having exists (select 1 as q where q = 1)",
    ] {
        assert_eq!(run(sql).map_err(|e| e.error), Ok(1), "{sql}");
    }
}

#[test]
fn an_object_kept_as_written_has_no_column_twice() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let run = |sql: &str| svc.execute(&token, sql).map_err(|e| e.error);
    run("create database d").unwrap();
    run("create table base (x int, y int)").unwrap();
    let lag = "target_lag = '1 day' warehouse = w";
    // Recorded on Snowflake 2026-12-30.
    for (sql, name) in [
        (
            "create materialized view m (a, a) as select x, y from base".to_string(),
            "A",
        ),
        (
            "create materialized view m as select x, x from base".to_string(),
            "X",
        ),
        (
            "create materialized view m as select y as x, x from base".to_string(),
            "X",
        ),
        (
            format!("create dynamic table m {lag} as select x, x from base"),
            "X",
        ),
        (
            format!("create dynamic table m (a, a) {lag} as select x, y from base"),
            "A",
        ),
        (
            format!("create dynamic table m {lag} as select *, x, x from base"),
            "X",
        ),
        (
            "create hybrid table m (a int primary key, a int)".to_string(),
            "A",
        ),
        (
            "create or replace hybrid table m (a int primary key, \"A\" int)".to_string(),
            "A",
        ),
        // Also over the table of its name (recorded).
        (
            "create hybrid table if not exists base (a int primary key, a int)".to_string(),
            "A",
        ),
    ] {
        let error = run(&sql).unwrap_err();
        assert_eq!(
            (error.code.as_str(), error.sqlstate.as_str()),
            ("002025", "42S21"),
            "{sql}: {error}"
        );
        assert_eq!(
            error.message,
            format!("SQL compilation error:\nduplicate column name '{name}'"),
            "{sql}"
        );
    }
    // The schema and what stands come first.
    let error = run("create materialized view no.m as select x, x from base").unwrap_err();
    assert_eq!(error.code, "002003", "{error}");
    let error = run("create materialized view base as select x, x from base").unwrap_err();
    assert_eq!(error.code, "001998", "{error}");
    for sql in [
        // Names that differ, a list that renames a query's, and constraints.
        format!("create dynamic table ok (a, \"a\") {lag} as select x, y from base"),
        format!("create dynamic table ok2 (a, b) {lag} as select x, x from base"),
        "create hybrid table h (a int primary key, b int, unique (a), unique (b), \
         foreign key (a) references t(a), foreign key (b) references t(b), \
         index i (a), index j (b), check (a > 0), check (b > 0))"
            .to_string(),
        "create materialized view m as select x from base".to_string(),
        // Over one that stands, `IF NOT EXISTS` doesn't read the columns.
        "create materialized view if not exists m as select x, x from base".to_string(),
        format!("create dynamic table if not exists ok {lag} as select x, x from base"),
    ] {
        run(&sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let error = run("create materialized view m as select x, x from base").unwrap_err();
    assert_eq!(error.code, "002002", "{error}");
}

/// `$n` over repeated names changes no name that someone wrote (#743).
#[test]
fn names_with_a_control_character_stay_as_written() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for sql in [
        "select $1 from (select 1 \"x\u{1f}\", 2 \"x\u{1f}\") s",
        "select $1, $2 from (select 1 \"x\u{1f}\u{1f}\", 2 x) s",
        "select \"x\u{1f}\u{1f}\" from (select 1 \"x\u{1f}\u{1f}\", 2 x) s",
    ] {
        svc.execute(&token, sql)
            .unwrap_or_else(|e| panic!("{sql:?}: {e:?}"));
    }
}
