//! `AT` and `BEFORE` in statements that `recorded_time_travel` doesn't have. None
//! of them may read the table of now in place of an old version.
//! What the versions are is in `old_versions`.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

struct Session(Service, String, VirtualClock);

impl Session {
    /// A table `T` that got its second row a moment ago, an hour after the first.
    /// `WAS` is what it was.
    fn new() -> Self {
        let clock = VirtualClock::starting_at(Timestamp::from_micros(1_798_761_600_000_000));
        let svc = Service::new(Arc::new(clock.clone()));
        let credentials = Credentials {
            account: None,
            user: Some("traveller".into()),
        };
        let login = svc.login(&credentials, &RequestedContext::default());
        let this = Self(svc, login.unwrap().session_token, clock);
        for sql in [
            "create database d",
            "create table t (id int, v variant)",
            "insert into t select 1, 1::variant",
            "create table u (id int, v variant)",
            "create view w as select id from t",
            "create stage s",
            "create table was as select * from t",
            "create view wwas as select id from was",
        ] {
            assert_eq!(this.code(sql), "ran", "{sql}");
        }
        this.2.advance_micros(3_600_000_000);
        assert_eq!(this.code("insert into t select 2, 2::variant"), "ran");
        this.2.advance_micros(1_000_000);
        this
    }

    fn code(&self, sql: &str) -> String {
        match self.0.execute(&self.1, sql) {
            Ok(_) => "ran".into(),
            Err(e) => e.error.code,
        }
    }

    fn answer(&self, sql: &str) -> Vec<Vec<Value>> {
        let out = self.0.execute(&self.1, sql);
        out.unwrap_or_else(|e| panic!("{sql}: {}", e.error)).rows
    }

    fn rows(&self, sql: &str) -> usize {
        self.answer(sql).len()
    }

    /// The answer of a statement of [`READS`], and what it left in `U`, `$X` and the
    /// stage.
    fn all_of(&self, sql: &str) -> Vec<Vec<Vec<Value>>> {
        for reset in [
            "truncate table u",
            "insert into u (id) values (1), (2)",
            "set x = 0",
            "remove @s",
        ] {
            assert_eq!(self.code(reset), "ran", "{reset}");
        }
        let mut all = vec![self.answer(sql)];
        // In any order.
        all[0].sort_by_key(|row| format!("{row:?}"));
        if sql.starts_with("copy") {
            // The unload tells the sizes of its files.
            all[0].clear();
        }
        for left in [
            "select * from u order by id",
            "select $x",
            "select $1 from @s order by 1",
        ] {
            all.push(self.answer(left));
        }
        all
    }
}

/// Statements that read `T`, with `?` for the clause behind it.
const READS: [&str; 24] = [
    "select * from t ?",
    "select count(*) from t ?",
    "select 1 from t ?",
    "select max(id) from t ? group by v",
    "select * from w ?",
    "select * from (select * from t ?) x",
    "select (select max(id) from t ?)",
    "select * from t x where exists (select 1 from t ? y where y.id = x.id)",
    "select * from t ? sample (100)",
    "select * from t ? x join t ? y using (id)",
    "select * from t ? x natural join t y",
    "select * from t ? x, lateral flatten(input => x.v, outer => true)",
    "select * from t ? pivot (max(v) for id in (any)) p",
    "select id from t ? start with id = 1 connect by prior id = id - 1",
    "with c as (select * from t ?) select * from c",
    "with recursive c as (select id from t ? union all select id + 1 from c where id < 3) select * from c",
    "select id from u union all select id from t ?",
    "set x = (select max(id) from t ?)",
    "insert into u select * from t ?",
    "insert all into u select * from t ?",
    "update u set id = 9 from t ? x where x.id = u.id",
    "delete from u using t ? x where x.id = u.id",
    "merge into u using t ? x on x.id = u.id when matched then update set id = 8",
    "copy into @s/x from (select * from t ?)",
];

#[test]
fn an_old_version_is_never_the_one_of_now() {
    let s = Session::new();
    for read in READS {
        let was = read
            .replace("from t ?", "from was t")
            .replace("using t ?", "using was t");
        let was = was
            .replace("join t ?", "join was t")
            .replace("w ?", "wwas w");
        // An alias of its own stands behind the clause.
        let was = was.replace("was t x", "was x").replace("was t y", "was y");
        let old = s.all_of(&read.replace('?', "at (offset => -60)"));
        assert_eq!(old, s.all_of(&was), "{read}\n{was}");
        assert_ne!(old, s.all_of(&read.replace('?', "")), "{read}");
        for (clause, code) in [
            ("before (offset => -7200)", "000707"),
            ("at (offset => 1)", "002038"),
            ("at (offset => 0)", "ran"),
        ] {
            s.answer("remove @s");
            let sql = read.replace('?', clause);
            assert_eq!(s.code(&sql), code, "{sql}");
        }
    }
    assert_eq!(
        s.code("create table made as select * from t at (offset => 1)"),
        "002038"
    );
    assert_eq!(s.code("select * from made"), "002003");
    s.answer("create table made as select * from t at (offset => -60)");
    assert_eq!(s.rows("select * from made"), 1);
}

#[test]
fn each_table_has_its_own_version() {
    let s = Session::new();
    for (sql, rows) in [
        (
            "select * from t at (offset => 0) x join t at (offset => -60) y on true",
            2,
        ),
        ("select * from t x join t at (offset => -60) y on true", 2),
        (
            "select * from t at (offset => -60) x join t at (offset => -61) y on true",
            1,
        ),
        (
            "select * from (select * from t at (offset => -60)) x join w at (offset => 0) y on true",
            2,
        ),
        (
            "select * from t minus select * from t at (offset => -60)",
            1,
        ),
    ] {
        assert_eq!(s.rows(sql), rows, "{sql}");
    }
}

#[test]
fn a_view_keeps_its_clause_and_one_behind_it_wins() {
    let s = Session::new();
    for sql in [
        "create view old as select * from t at (offset => -60)",
        "create view outer_old as select * from old",
        "create view bad as select * from t at (offset => 60)",
        "create view named as with t2 as (select * from t) select * from t2 at (offset => 60)",
    ] {
        assert_eq!(s.code(sql), "ran", "{sql}");
    }
    for (sql, code) in [
        ("select * from bad", "002038"),
        ("describe view old", "ran"),
        (
            "create view x as select none from t at (offset => 0)",
            "000904",
        ),
        (
            "create view x as select * from none at (offset => 0)",
            "002003",
        ),
        (
            "create view x as select * from t at (offset => none)",
            "000904",
        ),
    ] {
        assert_eq!(s.code(sql), code, "{sql}");
    }
    for (sql, rows) in [
        ("select * from old", 1),
        ("select * from outer_old", 1),
        ("select * from old at (offset => 0)", 2),
        ("select * from outer_old at (offset => 0)", 2),
        ("select * from bad before (offset => 0)", 2),
        ("select * from bad before (offset => -60)", 1),
        ("select * from named", 2),
        ("select * from named at (offset => 0)", 2),
        ("select * from named at (offset => -60)", 1),
    ] {
        assert_eq!(s.rows(sql), rows, "{sql}");
    }
}

/// Neither in its body nor in a view that the body reads.
#[test]
fn a_function_that_reads_an_old_version_fails() {
    let s = Session::new();
    for sql in [
        "create view old as select * from t at (offset => -60)",
        "create function f() returns int as 'select max(id) from old'",
        "create function g() returns int as 'select max(id) from t'",
    ] {
        assert_eq!(s.code(sql), "ran", "{sql}");
    }
    assert_eq!(s.rows("select 1 where g() = 2"), 1);
    assert_eq!(s.code("select f()"), "SNOWMOCK-0001");
    let sql = "create function h() returns int as 'select max(id) from t at (offset => -60)'";
    assert!(s.code(sql) == "SNOWMOCK-0001" || s.code("select h()") == "SNOWMOCK-0001");
}

/// The value is not that of a table or view that has the name of a `WITH`.
#[test]
fn a_value_that_reads_a_query_of_with_is_refused() {
    let s = Session::new();
    s.code("create view c as select 0 x");
    let sql = "with c as (select -60 x) select * from t at (offset => (select x from c))";
    assert_eq!(s.code(sql), "SNOWMOCK-0001");
}

#[test]
fn a_staged_location_has_no_versions() {
    let s = Session::new();
    for sql in [
        "select $1 from @s at (offset => 0)",
        "select $1 from @s at (timestamp => null)",
        "merge into u using @s at (offset => -60) x on u.id = x.$1 when matched then delete",
    ] {
        assert_eq!(s.code(sql), "SNOWMOCK-0001", "{sql}");
    }
}

/// A clause behind a view doesn't reach the tables that a function reads (recorded
/// 2027-01-02).
#[test]
fn a_function_in_a_view_reads_the_table_of_now() {
    let s = Session::new();
    for sql in [
        "create function f() returns int as 'select max(id) from t'",
        "create function g() returns table (id int) as 'select id from t'",
        "create view vf as select f() x",
        "create view vg as select * from table(g())",
    ] {
        assert_eq!(s.code(sql), "ran", "{sql}");
    }
    for sql in [
        "select * from vf at (offset => -86400)",
        "select * from vf at (offset => 5)",
        "select * from vg at (offset => 5)",
    ] {
        // One row, or the two of now.
        let now = if sql.contains("vg") { 2 } else { 1 };
        assert_eq!(s.rows(sql), now, "{sql}");
    }
}

#[test]
fn a_description_needs_no_binds() {
    let s = Session::new();
    for sql in [
        "select * from t at (offset => ?)",
        "insert all into u select * from t at (offset => ?)",
        "create table made as select * from t at (timestamp => ?)",
        "insert into u select * from t before (statement => ?)",
    ] {
        let out = s.0.describe(&s.1, sql, &BTreeMap::new());
        assert!(out.is_ok(), "{sql}: {}", out.unwrap_err().error);
    }
    let out =
        s.0.describe(&s.1, "select * from t at (offset => 5)", &BTreeMap::new());
    assert_eq!(out.err().unwrap().error.code, "002038");
}
