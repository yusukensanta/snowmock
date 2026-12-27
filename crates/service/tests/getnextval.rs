//! `TABLE(GETNEXTVAL(seq))` (#561), as recorded on Snowflake 2026-12-26.
#![allow(clippy::unwrap_used, clippy::panic)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

struct Session {
    svc: Service,
    token: String,
}

impl Session {
    fn new() -> Self {
        let clock = VirtualClock::starting_at(Timestamp::from_micros(1_798_178_400_000_000));
        let svc = Service::new(Arc::new(clock));
        let user = Credentials {
            account: None,
            user: Some("tester".into()),
        };
        let login = svc.login(&user, &RequestedContext::default()).unwrap();
        let session = Self {
            token: login.session_token,
            svc,
        };
        for sql in [
            "create database db",
            "create sequence q",
            "create table l (x int)",
            "insert into l values (1), (2), (3)",
            "create table r (y int)",
            "insert into r values (10), (20)",
        ] {
            session.rows(sql);
        }
        session
    }

    /// The column names and the rows as texts.
    fn run(&self, sql: &str) -> (Vec<String>, Vec<Vec<String>>) {
        let out = self
            .svc
            .execute(&self.token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {:?}", e.error));
        let text = |v: &Value| match v {
            Value::Null => "-".to_string(),
            Value::Number { unscaled, .. } => unscaled.to_string(),
            Value::Text(t) => t.clone(),
            other => format!("{other:?}"),
        };
        let names = out.columns.iter().map(|c| c.name.clone()).collect();
        let rows = out.rows.iter();
        (names, rows.map(|r| r.iter().map(text).collect()).collect())
    }

    fn rows(&self, sql: &str) -> Vec<String> {
        self.run(sql).1.iter().map(|r| r.join(" ")).collect()
    }

    fn error(&self, sql: &str) -> (String, String) {
        let error = self.svc.execute(&self.token, sql).unwrap_err().error;
        (error.code, error.message)
    }

    /// The values in the last column, without those that are repeated.
    fn distinct(&self, sql: &str) -> usize {
        let mut values: Vec<String> = self
            .run(sql)
            .1
            .into_iter()
            .filter_map(|mut row| row.pop())
            .collect();
        values.sort();
        values.dedup();
        values.len()
    }
}

#[test]
fn the_function_alone_has_a_row() {
    let s = Session::new();
    let (names, rows) = s.run("select * from table(getnextval(q))");
    assert_eq!(names, ["COLUMN1", "NEXTVAL"]);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][0], "-");
    for sql in [
        "select s.* from table(getnextval(q)) s",
        "select s.nextval from table(getnextval(db.public.q)) as s",
    ] {
        assert_eq!(s.run(sql).0, ["NEXTVAL"], "{sql}");
    }
    let (names, _) = s.run("select * from table(getnextval(q)) s(a)");
    assert!(names.contains(&"A".to_string()), "{names:?}");
    assert_eq!(s.rows("select column1 from table(getnextval(q))"), ["-"]);
}

#[test]
fn each_row_before_it_has_a_value_of_its_own() {
    let s = Session::new();
    let sql = "select t.x, s.nextval, s.nextval + 0, s.nextval from l t, \
               table(getnextval(q)) s order by 1";
    let (_, rows) = s.run(sql);
    assert_eq!(rows.len(), 3);
    for row in &rows {
        assert!(row[1] == row[2] && row[1] == row[3], "{rows:?}");
    }
    assert_eq!(s.distinct(sql), 3);
    let (names, _) = s.run("select * from l, table(getnextval(q))");
    assert_eq!(names, ["X", "NEXTVAL"]);
    for (from, rows, values) in [
        ("l t, table(getnextval(q)) s", 3, 3),
        ("l t cross join table(getnextval(q)) s", 3, 3),
        ("l t left join table(getnextval(q)) s", 3, 3),
        ("l t join table(getnextval(q)) s on t.x > 1", 2, 2),
        ("l t, lateral getnextval(q) s", 3, 3),
        // What comes behind it shares the value.
        ("l t, table(getnextval(q)) s, r u", 6, 3),
        ("l t, r u, table(getnextval(q)) s", 6, 6),
        // It stands first: one value for all.
        ("table(getnextval(q)) s, l t", 3, 1),
        (
            "(select x from l where x > 1) t, table(getnextval(q)) s",
            2,
            2,
        ),
    ] {
        let sql = format!("select t.x, s.nextval from {from}");
        assert_eq!(s.run(&sql).1.len(), rows, "{from}");
        assert_eq!(s.distinct(&sql), values, "{from}");
    }
    let two = "select a.nextval, b.nextval from l, table(getnextval(q)) a, \
               table(getnextval(q)) b";
    let (_, rows) = s.run(two);
    let mut all: Vec<&String> = rows.iter().flatten().collect();
    all.sort();
    all.dedup();
    assert_eq!(all.len(), 6, "{rows:?}");
}

#[test]
fn a_value_is_the_same_wherever_it_is_read() {
    let s = Session::new();
    s.rows("create table a (x int, n int)");
    s.rows("insert into a select t.x, s.nextval from l t, table(getnextval(q)) s");
    s.rows("create table b as select s.nextval n, s.nextval m from l, table(getnextval(q)) s");
    assert_eq!(s.rows("select count(*) from b where n = m"), ["3"]);
    assert_eq!(s.rows("select count(distinct n) from a"), ["3"]);
    let filtered = "select n from (select s.nextval n, x from l, table(getnextval(q)) s) \
                    where n > 0 and x > 1";
    assert_eq!(s.distinct(filtered), 2);
    let grouped = "select s.nextval, count(*) from l, table(getnextval(q)) s group by 1";
    assert_eq!(s.run(grouped).1.len(), 3);
}

#[test]
fn what_it_refuses() {
    let s = Session::new();
    let (code, message) = s.error("select * from table(getnextval(nosuch))");
    assert_eq!(code, "000904");
    assert_eq!(
        message,
        "SQL compilation error: error line 1 at position 31\ninvalid identifier \
         'DB.PUBLIC.NOSUCH'"
    );
    let (code, message) = s.error("select seq4() from table(getnextval(q, 2))");
    assert_eq!(code, "000909");
    assert_eq!(
        message,
        "SQL compilation error: error line 1 at position 25\ninvalid number of arguments for \
         [GETNEXTVAL], expected 1, got 2"
    );
    for sql in [
        "select * from table(getnextval(1))",
        "select * from l left join table(getnextval(q)) s on l.x > 1",
        "select * from r, table(getnextval(q)) s right join l on true",
    ] {
        assert_eq!(s.error(sql).0, "SNOWMOCK-0001", "{sql}");
    }
}

/// The engine would give the function one value for several rows.
#[test]
fn what_would_share_a_value_is_refused() {
    let s = Session::new();
    let merge = "merge into l using table(getnextval(q)) s on l.x = 1 \
                 when matched then update set x = s.nextval \
                 when not matched then insert (x) values (1)";
    assert_eq!(s.error(merge).0, "SNOWMOCK-0001", "{merge}");
    // A `WITH` query is computed once, so both places have its values (#895).
    let twice = "with c as (select s.nextval n from l, table(getnextval(q)) s) \
                 select * from c a join c b on a.n = b.n";
    assert_eq!(s.rows(twice).len(), 3);
    // Two queries of one name that don't see each other keep their own rows.
    let siblings = "select x.k, y.k from \
                    (with c as (select 1 k, random() r) select a.k from c a, c b) x, \
                    (with c as (select 2 k, random() r) select a.k from c a, c b) y";
    assert_eq!(s.rows(siblings), ["1 2"]);
    let once = "with c as (select s.nextval n from l, table(getnextval(q)) s) select n from c";
    assert_eq!(s.distinct(once), 3);
}

/// Recorded 2026-12-25: the alias is the function, whatever it is called.
#[test]
fn the_alias_can_be_the_sequence_s_name() {
    let s = Session::new();
    let sql = "select q.nextval, q.nextval from l, table(getnextval(q)) q";
    let (_, rows) = s.run(sql);
    assert!(rows.iter().all(|row| row[0] == row[1]), "{rows:?}");
    assert_eq!(s.distinct(sql), 3);
}

#[test]
fn a_subquery_has_a_value_for_each_of_its_rows() {
    let s = Session::new();
    let numbered = "(select x, s.nextval n from l, table(getnextval(q)) s)";
    s.rows(&format!(
        "update l set x = m.n + 100 from {numbered} m where l.x = m.x"
    ));
    assert_eq!(s.distinct("select x from l where x > 100"), 3);
    let union = "select s.nextval from l, table(getnextval(q)) s \
                 union all select s.nextval from r, table(getnextval(q)) s";
    assert_eq!(s.distinct(union), 5);
    assert_eq!(s.distinct(&format!("select n from {numbered} m, r")), 3);
}

/// A comma and brackets join no differently (#636).
#[test]
fn a_join_behind_a_comma_or_in_brackets_has_a_value_for_each_row_before() {
    let s = Session::new();
    for (from, rows, values) in [
        ("l t, table(getnextval(q)) s join r u on u.y > 0", 6, 3),
        ("l t, table(getnextval(q)) s cross join r u", 6, 3),
        ("l t, (r u join table(getnextval(q)) s)", 6, 6),
        ("l t, r u join table(getnextval(q)) s", 6, 6),
        (
            "l t cross join (r u cross join table(getnextval(q)) s)",
            6,
            6,
        ),
        (
            "(l t join r u on u.y > 10) join table(getnextval(q)) s",
            3,
            3,
        ),
    ] {
        let sql = format!("select t.x, s.nextval from {from}");
        assert_eq!(s.run(&sql).1.len(), rows, "{from}");
        assert_eq!(s.distinct(&sql), values, "{from}");
    }
    // Not recorded, or with another meaning as one chain of joins.
    for from in [
        "l t, (table(getnextval(q)) s join r u)",
        "l t, r u right join table(getnextval(q)) s",
        "l t left join (r u join table(getnextval(q)) s) on t.x = u.y",
        "l t, (r u cross join table(getnextval(q)) s) a",
        "l t, r u natural join l v cross join table(getnextval(q)) s",
        "l t, r u join l v using (x) cross join table(getnextval(q)) s",
    ] {
        let sql = format!("select * from {from}");
        assert_eq!(s.error(&sql).0, "SNOWMOCK-0001", "{from}");
    }
}

/// As a source of `UPDATE` and `DELETE` (#636, recorded 2026-12-26).
#[test]
fn a_source_of_update_and_delete() {
    let s = Session::new();
    // It stands first: all rows share one value.
    s.rows("update l set x = s.nextval from table(getnextval(q)) s");
    assert_eq!(s.rows("select count(*), count(distinct x) from l"), ["3 1"]);
    // Behind a table each of its rows has its own.
    s.rows("update r set y = s.nextval from r u, table(getnextval(q)) s where u.y = r.y");
    assert_eq!(s.rows("select count(distinct y) from r"), ["2"]);
    // The values are those of the source rows: targets that join one share it.
    s.rows("update l set x = s.nextval from (select 1 one) u, table(getnextval(q)) s");
    assert_eq!(s.rows("select count(*), count(distinct x) from l"), ["3 1"]);
    s.rows("delete from l using table(getnextval(q)) s where s.nextval > 0");
    assert_eq!(s.rows("select count(*) from l"), ["0"]);
}

/// Every matched row has the one value, and one value is used (recorded 2026-12-27).
#[test]
fn it_is_a_source_of_a_merge_with_only_matched_clauses() {
    for (source, column) in [
        ("table(getnextval(q)) s", "s.nextval"),
        ("table(getnextval(q))", "getnextval.nextval"),
        ("table(getnextval(q)) s(v)", "s.v"),
    ] {
        let s = Session::new();
        let sql = format!(
            "merge into l using {source} on l.x < 3 \
             when matched then update set x = {column} * 100"
        );
        s.run(&sql);
        let rows = s.rows("select x from l order by x");
        assert_eq!(rows, ["3", "100", "100"], "{sql}");
        assert_eq!(s.rows("select q.nextval"), ["2"], "{sql}");
    }
}
