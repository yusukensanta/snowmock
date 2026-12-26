//! `INSERT OVERWRITE` through the service, with the statements of
//! `scripts/record/cases/round1/14_insert.sql`, and two points of issue #406.
//! Not recorded from Snowflake yet; see `docs/internals/micro-partitions.md`.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Bind, Credentials, QueryOutcome, RequestedContext, Service, StatementKind};

struct Session {
    svc: Service,
    token: String,
}

fn session() -> Session {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let token = svc
        .login(
            &Credentials {
                account: None,
                user: Some("overwrite".into()),
            },
            &RequestedContext::default(),
        )
        .unwrap()
        .session_token;
    let session = Session { svc, token };
    session.run("create database d");
    session
}

impl Session {
    fn run(&self, sql: &str) -> QueryOutcome {
        self.svc
            .execute(&self.token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error))
    }

    fn code(&self, sql: &str) -> String {
        match self.svc.execute(&self.token, sql) {
            Err(e) => e.error.code,
            Ok(out) => panic!("{sql}: {:?}", out.rows),
        }
    }

    fn rows(&self, sql: &str) -> Vec<String> {
        cells(&self.run(sql))
    }
}

fn cells(out: &QueryOutcome) -> Vec<String> {
    out.rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|v| match v {
                    Value::Null => "NULL".to_string(),
                    Value::Text(t) => t.clone(),
                    Value::Number { unscaled, scale: 0 } => unscaled.to_string(),
                    other => format!("{other:?}"),
                })
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

#[test]
fn the_new_rows_replace_the_table_s() {
    let s = session();
    s.run("create table i2 (id int, v varchar default 'dflt')");
    s.run("insert into i2 values (1, 'a'), (2, 'b'), (3, 'c')");
    let out = s.run("insert overwrite into i2 values (10, 'x')");
    assert_eq!(out.kind, StatementKind::Insert);
    assert_eq!(out.columns[0].name, "number of rows inserted");
    // The count is of the inserted rows only.
    assert_eq!(cells(&out), ["1"]);
    assert_eq!(s.rows("select * from i2"), ["10|x"]);
    assert_eq!(
        s.rows("insert overwrite into d.public.i2 select 20, 'y' union all select 21, 'z'"),
        ["2"]
    );
    assert_eq!(s.rows("select * from i2 order by id"), ["20|y", "21|z"]);
    assert_eq!(s.rows("insert overwrite into i2 (id) values (30)"), ["1"]);
    assert_eq!(s.rows("select * from i2"), ["30|dflt"]);
    // The source reads the table as it was.
    s.run("insert into i2 values (1, 'a'), (2, 'b')");
    assert_eq!(
        s.rows("insert overwrite into i2 select id * 10, v from i2 where id < 30"),
        ["2"]
    );
    assert_eq!(s.rows("select * from i2 order by id"), ["10|a", "20|b"]);
    // An empty source leaves the table empty, and it takes rows again.
    assert_eq!(
        s.rows("insert overwrite into i2 select * from i2 where false"),
        ["0"]
    );
    assert_eq!(s.rows("select count(*) from i2"), ["0"]);
    s.run("insert into i2 (id) values (1)");
    assert_eq!(s.rows("select * from i2"), ["1|dflt"]);
    // A bind, and a describe that changes nothing.
    let sql = "insert overwrite into i2 values (?, ?)";
    let described = s.svc.describe(&s.token, sql, &BTreeMap::new()).unwrap();
    assert_eq!(described.columns[0].name, "number of rows inserted");
    assert_eq!(s.rows("select * from i2"), ["1|dflt"]);
    let binds = BTreeMap::from([
        (1, Bind::new("FIXED", Some("7"))),
        (2, Bind::new("TEXT", Some("seven"))),
    ]);
    s.svc.execute_with_binds(&s.token, sql, &binds).unwrap();
    assert_eq!(s.rows("select * from i2"), ["7|seven"]);
    // Array binds are one statement: every bound row is kept.
    assert!(described.array_bind_supported);
    let array = |ty: &str, values: &[&str]| {
        Bind::array(ty, values.iter().map(|v| Some((*v).to_string())).collect())
    };
    let binds = BTreeMap::from([
        (1, array("FIXED", &["8", "9"])),
        (2, array("TEXT", &["eight", "nine"])),
    ]);
    let out = s.svc.execute_with_binds(&s.token, sql, &binds).unwrap();
    assert_eq!(cells(&out), ["2"]);
    assert_eq!(
        s.rows("select * from i2 order by id"),
        ["8|eight", "9|nine"]
    );
}

#[test]
fn a_failed_overwrite_keeps_the_old_rows() {
    let s = session();
    s.run("create table i4 (id int not null, v varchar(2))");
    s.run("insert into i4 values (1, 'a'), (2, 'b')");
    for (sql, code) in [
        ("insert overwrite into i4 values (3, 'toolong')", "100078"),
        ("insert overwrite into i4 values (null, 'c')", "100072"),
        ("insert overwrite into i4 select 'abc', 'c'", "100038"),
        (
            "insert overwrite into i4 values (1, 'a', 'extra')",
            "002020",
        ),
        ("insert overwrite into i4 (nope) values (1)", "000904"),
        ("insert overwrite into nope values (1)", "002003"),
        ("insert overwrite i4 values (1, 'a')", "001003"),
        ("insert overwrite table i4 values (1, 'a')", "001003"),
    ] {
        assert_eq!(s.code(sql), code, "{sql}");
    }
    assert_eq!(s.rows("select * from i4 order by id"), ["1|a", "2|b"]);
}

/// Issue #406, points 3 and 5.
#[test]
fn an_update_that_fails_changes_nothing() {
    let s = session();
    s.run("create table t (id int, n int)");
    s.run("insert into t values (1, 10), (2, 20)");
    assert_eq!(s.code("update t set n = sum(n) over ()"), "090026");
    assert_eq!(
        s.code("update t set n = 0 where rank() over (order by n) = 1"),
        "090026"
    );
    assert_eq!(
        s.code("delete from t where rank() over (order by n) = 1"),
        "002063"
    );
    assert_eq!(s.rows("select * from t order by id"), ["1|10", "2|20"]);
    // Inside a subquery it is the subquery's, and works.
    s.run("insert into t values (3, 20)");
    assert_eq!(
        s.rows("delete from t where id in (select id from t qualify row_number() over (partition by n order by id) > 1)"),
        ["1"]
    );
    assert_eq!(
        s.rows("update t set n = (select max(x) from (select sum(n) over () as x from t))"),
        ["2|0"]
    );
    assert_eq!(s.rows("select * from t order by id"), ["1|30", "2|30"]);
    // A column with a name the rewrite uses: the statement fails, and never
    // writes a NULL.
    for name in ["__SNOWMOCK_MATCHED", "__SNOWMOCK_SET_0"] {
        s.run(&format!(
            "create or replace table odd (id int, \"{name}\" int)"
        ));
        s.run("insert into odd values (1, 5), (2, 6)");
        for sql in [
            format!("update odd set \"{name}\" = 9 where id = 1"),
            "update odd set id = 9 where id = 1".to_string(),
            "delete from odd where id = 1".to_string(),
        ] {
            if s.svc.execute(&s.token, &sql).is_err() {
                assert_eq!(
                    s.rows("select * from odd order by id"),
                    ["1|5", "2|6"],
                    "{sql}"
                );
            } else {
                let rows = s.rows("select * from odd order by id");
                assert!(
                    rows.iter().all(|row| !row.contains("NULL")),
                    "{sql}: {rows:?}"
                );
                s.run(&format!(
                    "create or replace table odd (id int, \"{name}\" int)"
                ));
                s.run("insert into odd values (1, 5), (2, 6)");
            }
        }
    }
}

#[test]
fn a_rollback_brings_the_overwritten_rows_back() {
    let s = session();
    s.run("create table t (id int, n int)");
    s.run("insert into t values (1, 10), (2, 20)");
    s.run("begin");
    s.run("insert overwrite into t values (9, 90)");
    assert_eq!(s.rows("select * from t"), ["9|90"]);
    s.run("rollback");
    assert_eq!(s.rows("select * from t order by id"), ["1|10", "2|20"]);
    s.run("begin");
    s.run("insert overwrite into t select id + 1, n from t");
    s.run("commit");
    assert_eq!(s.rows("select * from t order by id"), ["2|10", "3|20"]);
}

/// Every order of the statements keeps every row, so none may be missing.
#[test]
fn an_overwrite_from_the_table_itself_keeps_what_others_write_meanwhile() {
    let s = session();
    s.run("create table busy (id int)");
    s.run("insert into busy values (0)");
    // A session runs one statement at a time.
    let credentials = Credentials {
        account: None,
        user: Some("other".into()),
    };
    let other = s
        .svc
        .login(&credentials, &RequestedContext::default())
        .unwrap()
        .session_token;
    let done = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while !done.load(std::sync::atomic::Ordering::Relaxed) {
                // It gives up when the table changes again and again.
                let _ = s.svc.execute(
                    &other,
                    "insert overwrite into d.public.busy select id from d.public.busy",
                );
            }
        });
        for id in 1..=60 {
            s.run(&format!("insert into d.public.busy values ({id})"));
        }
        done.store(true, std::sync::atomic::Ordering::Relaxed);
    });
    assert_eq!(
        s.rows("select count(*), count(distinct id) from busy"),
        ["61|61"]
    );
}

#[test]
fn a_values_list_of_mixed_types_reports_the_value_that_does_not_fit() {
    let s = session();
    s.run("create table w (v variant, x varchar(2), n int not null)");
    // Recorded from Snowflake 2026-12-25: a string beside a number has to be one,
    // for a VARIANT column too, and fails before the other columns' values.
    for (values, code) in [
        ("(1, 'toolong', 1), ('b', 'b', 2)", "100038"),
        ("(1, 'a', null), ('b', 'b', 2)", "100038"),
        ("(1, 'a', 'x'), ('b', 'b', 2)", "100038"),
        ("(1, 'toolong', 1), (2, 'b', 2)", "100078"),
        ("(1, 'a', null), (2, 'b', 2)", "100072"),
    ] {
        assert_eq!(
            s.code(&format!("insert into w values {values}")),
            code,
            "{values}"
        );
    }
    s.run("insert into w values (1, 'a', 5), ('2', 'b', 2)");
    assert_eq!(s.rows("select count(*) from w"), ["2"]);
}

#[test]
fn truncate_looks_for_the_schema_and_then_for_the_table() {
    let s = session();
    s.run("truncate table if exists information_schema.nope");
    s.run("truncate table if exists nope");
    assert_eq!(s.code("truncate table nope"), "002003");
    for table in ["nowhere.nope", "nodb.public.x", "nodb.information_schema.x"] {
        let sql = format!("truncate table if exists {table}");
        assert_eq!(s.code(&sql), "002003", "{sql}");
    }
}

#[test]
fn a_values_list_reports_a_type_that_the_column_does_not_take() {
    let s = session();
    s.run("create table t (a timestamp_ntz, b varchar(2))");
    for (insert, code) in [
        ("(a) values ('12:00:00'::time)", "001010"),
        ("(a) select '12:00:00'::time", "001010"),
        ("(b) values (x'aabbcc')", "002023"),
        ("(b) values (x'616263')", "002023"),
        ("(b) select x'616263'", "002023"),
        ("(b) values ('abc')", "100078"),
    ] {
        assert_eq!(s.code(&format!("insert into t {insert}")), code, "{insert}");
    }
}
