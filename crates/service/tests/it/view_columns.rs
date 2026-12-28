//! A view whose table changed under it (issue #625), as recorded on Snowflake,
//! 2026-12-27.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_catalog::{MetadataStore, SqliteStore};
use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};
use snowmock_storage::PartitionStore;

struct Session {
    svc: Service,
    token: String,
}

impl Session {
    fn new() -> Self {
        let clock = VirtualClock::starting_at(Timestamp::from_micros(1_798_200_000_000_000));
        Self::of(Service::new(Arc::new(clock)))
    }

    /// A session of `svc` in the schema `d.public`.
    fn of(svc: Service) -> Self {
        let credentials = Credentials {
            account: None,
            user: Some("tester".into()),
        };
        let token = svc
            .login(&credentials, &RequestedContext::default())
            .unwrap()
            .session_token;
        let this = Self { svc, token };
        this.run("create database d");
        this.run("use schema d.public");
        this
    }

    fn run(&self, sql: &str) {
        self.svc
            .execute(&self.token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error));
    }

    fn outcome(&self, sql: &str) -> String {
        match self.svc.execute(&self.token, sql) {
            Ok(out) => out
                .columns
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>()
                .join(","),
            Err(e) => format!("{} {} {}", e.error.code, e.error.sqlstate, e.error.message),
        }
    }

    /// The outcome of reading each view after `change` to a table `t(a, b)`.
    fn after(&self, change: &str, view: &str) -> String {
        self.run("create or replace table t (a int, b varchar(5))");
        self.run(&format!("create or replace view v {view}"));
        self.run(change);
        self.outcome("select * from v")
    }
}

const STAR: &str = "as select * from t";
const NAMED: &str = "(p, q) as select * from t";
const MIXED: &str = "as select *, 1 one from t";

fn mismatch(view: &str) -> String {
    format!(
        "002334 42601 SQL compilation error: View columns mismatch with view definition for view '{view}', please re-create the view"
    )
}

fn count(declared: usize, now: usize) -> String {
    format!(
        "002057 42601 SQL compilation error:\nView definition for 'D.PUBLIC.V' declared {declared} column(s), but view query produces {now} column(s)."
    )
}

#[test]
fn another_number_of_columns_is_002057() {
    let s = Session::new();
    let add = "alter table t add column c int";
    let drop = "alter table t drop column b";
    for view in [STAR, NAMED] {
        assert_eq!(s.after(add, view), count(2, 3), "{view}");
        assert_eq!(s.after(drop, view), count(2, 1), "{view}");
    }
    assert_eq!(s.after(add, MIXED), count(3, 4));
    assert_eq!(s.after(add, "as select a, b from t"), "A,B");
    assert_eq!(s.outcome("describe view v").split(',').next(), Some("name"));
}

#[test]
fn other_names_under_a_lone_star_are_002334() {
    let s = Session::new();
    let rename = "alter table t rename column b to z";
    let swap = "create or replace table t (b varchar(5), a int)";
    for view in [
        STAR,
        "as select t.* from t",
        "as select distinct * from t",
        "as with x as (select * from t) select * from x",
        "as select * from (select * from t)",
    ] {
        assert_eq!(s.after(rename, view), mismatch("V"), "{view}");
        assert_eq!(s.after(swap, view), mismatch("V"), "{view}");
    }
    assert_eq!(s.after(rename, NAMED), "P,Q");
    assert_eq!(s.after(rename, MIXED), "A,Z,ONE");
    assert_eq!(s.after(rename, "as select * from t order by 1"), "A,Z");
    // Other types are followed.
    let types = "create or replace table t (a date, b boolean)";
    assert_eq!(s.after(types, STAR), "A,B");
}

#[test]
fn a_view_of_a_view_names_the_broken_one() {
    let s = Session::new();
    s.run("create table t (a int)");
    s.run("create view v as select * from t");
    s.run("create view w as select * from v");
    s.run("alter table t add column b int");
    for sql in [
        "select * from w",
        "select a from v",
        "select count(*) from v",
        "create table copy as select * from v",
    ] {
        assert_eq!(s.outcome(sql), count(1, 2), "{sql}");
    }
    // Neither can a view be made over it.
    for sql in [
        "create view x as select a from v",
        "create view y (c) as select * from v",
    ] {
        assert_eq!(s.outcome(sql), count(1, 2), "{sql}");
    }
    s.run("alter table t drop column b");
    s.run("select * from w");
}

/// A view that an earlier version made has no columns kept with it, and is read
/// as before.
#[test]
fn a_view_without_kept_columns_is_not_refused() {
    let dir = std::env::temp_dir().join(format!("snowmock-views-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let catalog = Arc::new(SqliteStore::open(&dir.join("metadata.sqlite3")).unwrap());
    let clock = VirtualClock::starting_at(Timestamp::from_micros(1_798_200_000_000_000));
    let files = PartitionStore::local(&dir).unwrap();
    let s = Session::of(Service::with_storage(
        Arc::new(clock),
        catalog.clone(),
        files,
    ));
    for sql in ["create table t (a int)", "create view v as select * from t"] {
        s.run(sql);
    }
    let found = catalog.objects("VIEW", Some("D"), Some("PUBLIC")).unwrap();
    let mut view = found.into_iter().next().unwrap();
    assert!(view.properties.remove("snowmock.columns").is_some());
    let key = view.key.clone();
    catalog.update_object(&key, view).unwrap();
    s.run("alter table t add column b int");
    assert_eq!(s.outcome("select * from v"), "A,B");
    let _ = std::fs::remove_dir_all(&dir);
}

/// What is remembered of a view is only as good as what it reads.
#[test]
fn a_view_read_before_is_checked_again_after_a_change() {
    let s = Session::new();
    s.run("create table t (a int)");
    s.run("create view inner_v as select * from t");
    s.run("create view v as select * from inner_v");
    for _ in 0..2 {
        s.run("select * from v");
    }
    s.run("alter table t add column b int");
    assert_eq!(
        s.outcome("select * from v").split(' ').next(),
        Some("002057")
    );
    s.run("alter table t drop column b");
    s.run("select * from v");
    s.run("alter table t rename column a to z");
    assert_eq!(
        s.outcome("select * from v").split(' ').next(),
        Some("002334")
    );
    // A new definition under it: two columns where one was.
    s.run("create or replace view inner_v as select z, z as y from t");
    assert_eq!(
        s.outcome("select * from v").split(' ').next(),
        Some("002057")
    );
}

/// Views that read the same views are each looked at once.
#[test]
fn many_ways_to_one_view_are_walked_once() {
    let s = Session::new();
    s.run("create table t (a int)");
    s.run("create view a0 as select a from t");
    s.run("create view b0 as select a from t");
    for n in 1..=8 {
        let m = n - 1;
        for side in ["a", "b"] {
            s.run(&format!(
                "create view {side}{n} as select a{m}.a from a{m}, b{m}"
            ));
        }
    }
    s.run("select * from a8");
}

/// Recorded 2026-12-28: a recursive view is read as `WITH RECURSIVE` of its
/// name, with or without a column list, and whether or not its query reads it.
#[test]
fn a_recursive_view_is_read() {
    let s = Session::new();
    for (name, view) in [
        (
            "r1",
            "r1 (n) as (select 1 union all select n + 1 from r1 where n < 3)",
        ),
        (
            "r2",
            "r2 as (select 1 as n union all select n + 1 from r2 where n < 3)",
        ),
        (
            "r3",
            "r3 (n) as select 1 union all select n + 1 from r3 where n < 3",
        ),
        (
            r#""r""4""#,
            r#""r""4" (n) as select 1 union all select n + 1 from "r""4" where n < 3"#,
        ),
        ("r5", "r5 (n) as select 3 -- not recursive"),
    ] {
        s.run(&format!("create or replace recursive view {view}"));
        let out = s
            .svc
            .execute(&s.token, &format!("select max(n), count(*) from {name}"))
            .unwrap_or_else(|e| panic!("{name}: {}", e.error));
        let rows = if name == "r5" { 1 } else { 3 };
        let number = |unscaled| Value::Number { unscaled, scale: 0 };
        assert_eq!(out.rows[0], [number(3), number(rows)], "{name}");
    }
    // The columns are known from its creation, as for another view.
    assert_eq!(s.outcome("select * from r1"), "N");
    let shown = s
        .svc
        .execute(
            &s.token,
            "select column_name from information_schema.columns where table_name = 'R1'",
        )
        .unwrap();
    assert_eq!(shown.rows, [[Value::Text("N".into())]]);
    // Another view over it, and an unknown column in one.
    s.run("create view over_it as select n * 2 m from r1");
    assert_eq!(s.outcome("select * from over_it"), "M");
    let unknown = s.outcome("create recursive view bad (n) as select nope");
    assert!(unknown.starts_with("000904 42000"), "{unknown}");
}

#[test]
fn what_a_recursive_view_refuses() {
    let s = Session::new();
    // A clause after the parentheses isn't lost with them.
    s.run("create recursive view f (n) as (select 1 union all select n + 1 from f where n < 9) fetch first 2 rows only");
    let fetch = s.outcome("select * from f");
    assert!(fetch.starts_with("SNOWMOCK-0001"), "{fetch}");
    // Recorded 2026-12-28.
    assert_eq!(
        s.outcome(
            "create recursive view c (a, b) as select 1 union all select a + 1 from c where a < 3"
        ),
        "001087 42601 SQL compilation error:\nMismatch between number of columns produced by 'C_RECURSIVE_CTE' and the number of aliases specified."
    );
    // Refused at CREATE, as the same `WITH RECURSIVE` is.
    let first = s.outcome(
        "create recursive view o (n) as select n + 1 from o where n < 3 union all select 1",
    );
    assert!(first.starts_with("001100 42601"), "{first}");
}
