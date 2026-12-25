//! `MERGE`, `UPDATE … FROM` and `DELETE … USING` through the service. What
//! Snowflake answers is replayed in `recorded.rs`; these are the cases beside
//! it (binds, describing, transactions, statements that change nothing).

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;

use snowmock_core::{SfError, SfType, Timestamp, Value, VirtualClock};
use snowmock_service::{Bind, Credentials, QueryOutcome, RequestedContext, Service, StatementKind};

struct Session {
    svc: Service,
    token: String,
}

/// A session in a new database.
fn session() -> Session {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let token = svc
        .login(
            &Credentials {
                account: None,
                user: Some("merge".into()),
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

    fn all(&self, statements: &[&str]) {
        for sql in statements {
            self.run(sql);
        }
    }

    fn error(&self, sql: &str) -> SfError {
        match self.svc.execute(&self.token, sql) {
            Err(e) => e.error,
            Ok(out) => panic!("{sql}: {:?}", out.rows),
        }
    }

    /// A result's rows as text, one string per row: `1|x|NULL`.
    fn rows(&self, sql: &str) -> Vec<String> {
        cells(&self.run(sql))
    }

    /// A MERGE's column names (without `number of rows `) and its counts.
    fn merge(&self, sql: &str) -> (Vec<String>, Vec<String>) {
        let out = self.run(sql);
        assert_eq!(out.kind, StatementKind::Merge, "{sql}");
        for column in &out.columns {
            let count = SfType::Number {
                precision: 19,
                scale: 0,
            };
            assert_eq!((column.ty, column.nullable), (count, false));
        }
        let names = out
            .columns
            .iter()
            .map(|c| c.name.strip_prefix("number of rows ").unwrap().to_string())
            .collect();
        (names, cells(&out))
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
                    Value::Boolean(b) => b.to_string(),
                    Value::Number { unscaled, scale: 0 } => unscaled.to_string(),
                    Value::Number { unscaled, scale } => format!("{unscaled}e-{scale}"),
                    other => format!("{other:?}"),
                })
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

fn counts(names: &[&str], row: &str) -> (Vec<String>, Vec<String>) {
    (
        names.iter().map(ToString::to_string).collect(),
        vec![row.to_string()],
    )
}

#[test]
fn the_result_has_one_count_for_each_kind_of_action_the_statement_names() {
    let s = session();
    s.all(&[
        "create table m1 (id int, v varchar)",
        "create table m1_src (id int, v varchar)",
        "insert into m1 values (1, 'a'), (2, 'b'), (3, 'c')",
        "insert into m1_src values (2, 'B'), (3, 'C'), (4, 'D'), (5, 'E')",
    ]);
    let on = "merge into m1 using m1_src s on m1.id = s.id";
    let insert = "when not matched then insert (id, v) values (s.id, s.v)";
    assert_eq!(
        s.merge(&format!("{on} {insert}")),
        counts(&["inserted"], "2")
    );
    assert_eq!(
        s.merge(&format!("{on} when matched then update set v = s.v")),
        counts(&["updated"], "4")
    );
    assert_eq!(
        s.merge(&format!("{on} when matched then delete")),
        counts(&["deleted"], "4")
    );
    assert_eq!(s.rows("select * from m1 order by id"), ["1|a"]);
    assert_eq!(
        s.merge(&format!(
            "{on} when matched then update set v = s.v {insert}"
        )),
        counts(&["inserted", "updated"], "4|0")
    );
    assert_eq!(
        s.merge(&format!("{on} when matched then delete {insert}")),
        counts(&["inserted", "deleted"], "0|4")
    );
    assert_eq!(
        s.merge(&format!(
            "{on} when matched and s.id = 2 then delete when matched then update set v = 'upd' {insert}"
        )),
        counts(&["inserted", "updated", "deleted"], "4|0|0")
    );
    assert_eq!(
        s.rows("select * from m1 order by id"),
        ["1|a", "2|B", "3|C", "4|D", "5|E"]
    );
    assert_eq!(
        s.merge(&format!(
            "{on} when matched and s.id = 3 then update set v = 'three' when matched and s.id = 4 then delete"
        )),
        counts(&["updated", "deleted"], "1|1")
    );
    assert_eq!(
        s.rows("select * from m1 order by id"),
        ["1|a", "2|B", "3|three", "5|E"]
    );
}

#[test]
fn the_first_clause_whose_condition_holds_takes_the_row() {
    let s = session();
    s.all(&[
        "create table m2 (id int, v varchar, n int)",
        "create table m2_src (id int, v varchar, n int)",
        "insert into m2 values (1, 'a', 1), (2, 'b', 2), (3, 'c', null), (4, 'd', 4)",
        "insert into m2_src values (1, 'A', 10), (2, 'B', null), (3, 'C', 30), (5, 'E', 50), (6, 'F', null), (7, 'G', 70)",
    ]);
    // A condition that is NULL (row 2) doesn't hold; row 5 is taken by no clause.
    assert_eq!(
        s.merge(
            "merge into m2 t using m2_src s on t.id = s.id \
             when matched and s.n > 5 then update set v = s.v, n = s.n \
             when matched and t.n > 100 then delete \
             when not matched and s.n > 60 then insert (id, v, n) values (s.id, s.v, s.n) \
             when not matched and s.n is null then insert (id, v) values (s.id, 'null n')"
        ),
        counts(&["inserted", "updated", "deleted"], "2|2|0")
    );
    assert_eq!(
        s.rows("select * from m2 order by id"),
        [
            "1|A|10",
            "2|b|2",
            "3|C|30",
            "4|d|4",
            "6|null n|NULL",
            "7|G|70"
        ]
    );
    // Every expression reads the rows as they were before the statement.
    assert_eq!(
        s.merge(
            "merge into m2 t using m2_src s on t.id = s.id \
             when matched and t.n = s.n then delete \
             when matched then update set n = -1, v = t.v || t.n"
        ),
        counts(&["updated", "deleted"], "2|3")
    );
    assert_eq!(
        s.rows("select * from m2 order by id"),
        ["2|b2|-1", "4|d|4", "6|NULL|-1"]
    );
}

#[test]
fn an_insert_gives_the_columns_it_leaves_out_their_default() {
    let s = session();
    s.all(&[
        "create table m4 (id int, v varchar default 'dflt', n int not null default 7)",
        "create table m4_src (id int, v varchar)",
        "insert into m4_src values (1, 'A'), (2, 'B'), (3, 'C'), (4, 'D')",
    ]);
    let on = "merge into m4 using m4_src s on m4.id = s.id when not matched";
    for (clause, n) in [
        ("and s.id = 1 then insert values (s.id, s.v, 1)", "1"),
        ("and s.id = 2 then insert (id) values (s.id)", "1"),
        (
            "and s.id = 3 then insert (id, v, n) values (s.id, default, default)",
            "1",
        ),
    ] {
        assert_eq!(s.merge(&format!("{on} {clause}")), counts(&["inserted"], n));
    }
    assert_eq!(
        s.rows("select * from m4 order by id"),
        ["1|A|1", "2|dflt|7", "3|dflt|7"]
    );
    for (clause, code) in [
        ("then insert values (s.id, s.v)", "002020"),
        ("then insert (id, v) values (s.id)", "002020"),
        ("then insert (id, n) values (s.id, null)", "100072"),
        // An INSERT reads the source only.
        ("then insert (id, v) values (s.id, m4.v)", "000904"),
        ("and m4.id is null then insert (id) values (s.id)", "000904"),
        ("then insert (id, n) values (s.id, n)", "000904"),
        ("then insert (id, nope) values (s.id, 1)", "000904"),
        ("then insert (id, id) values (s.id, 1)", "002025"),
    ] {
        assert_eq!(s.error(&format!("{on} {clause}")).code, code, "{clause}");
    }
    assert_eq!(s.rows("select count(*) from m4"), ["3"]);
    // A name that both sides have is the source's.
    assert_eq!(
        s.merge(&format!("{on} then insert (id, v) values (id, v || '!')")),
        counts(&["inserted"], "1")
    );
    assert_eq!(s.rows("select * from m4 where id = 4"), ["4|D!|7"]);
}

/// The numbers a statement hands out are recorded from Snowflake (2026-12-25):
/// each joined row takes one, whether or not the row is inserted. Which row
/// gets which isn't defined.
#[test]
fn sequences_and_identity_columns_number_the_rows() {
    let s = session();
    s.all(&[
        "create sequence sq start 100",
        "create table t (id int identity, k int, n int default sq.nextval)",
        "create table src (k int)",
        "insert into t (k) values (1), (2)",
        "insert into src values (1), (2), (3), (4)",
    ]);
    let on = "merge into t using src s on t.k = s.k";
    assert_eq!(
        s.merge(&format!(
            "{on} when matched then update set k = s.k when not matched then insert (k) values (s.k)"
        )),
        counts(&["inserted", "updated"], "2|2")
    );
    let numbered = "select count(distinct id), count(distinct n), count(id), count(n), \
                    min(iff(k > 2, id, null)) > 2, max(id) <= 6, max(n) <= 105 from t";
    assert_eq!(s.rows(numbered), ["4|4|4|4|true|true|true"]);
    s.run("insert into t (k) values (5)");
    assert_eq!(s.rows("select id, n from t where k = 5"), ["7|106"]);

    // A row of the target that joins none takes no value (recorded 2026-12-25).
    s.all(&[
        "create table alone (id int identity, k int, v int)",
        "create table four (k int)",
        "insert into alone (k) values (1), (2), (3)",
        "insert into four values (4)",
        "merge into alone t using four s on t.k = s.k when not matched then insert (k) values (s.k)",
        "insert into alone (k) values (5)",
    ]);
    assert_eq!(
        s.rows("select id, k from alone order by k"),
        ["1|1", "2|2", "3|3", "4|4", "5|5"]
    );
    // A condition is computed more than once, so it can't take values.
    let e = s.error(
        "merge into alone t using four s on t.k = s.k \
         when matched and sq.nextval < 1000 then update set v = 7",
    );
    assert_eq!(e.code, "SNOWMOCK-0001");
    // A column of that name is no sequence.
    s.all(&[
        "create table named (k int, nextval int)",
        "insert into named values (4, 1)",
        "merge into alone t using named s on t.k = s.k \
         when matched and s.nextval = 1 then update set v = 7",
    ]);
    assert_eq!(s.rows("select v from alone where k = 4"), ["7"]);
    s.run(
        "merge into alone t using named s on t.k = s.k \
         when matched and s.k in (select n.k from named n where n.nextval = 1) then update set v = 8",
    );
    assert_eq!(s.rows("select v from alone where k = 4"), ["8"]);
    // With a sequence of the alias's name, the sequence is what is read.
    s.run("create sequence s");
    let e = s.error(
        "merge into alone t using named s on t.k = s.k \
         when matched and s.nextval = 1 then update set v = 9",
    );
    assert_eq!(e.code, "SNOWMOCK-0001");

    // In a value of each clause, and in an UPDATE ... FROM.
    s.all(&[
        "insert into src values (6)",
        "merge into t using src s on t.k = s.k when matched then update set n = sq.nextval \
         when not matched then insert (k, n) values (s.k, sq.nextval)",
    ]);
    let fresh = "select count(*), count(distinct n), min(n) > 106 from t where k <> 5";
    assert_eq!(s.rows(fresh), ["5|5|true"]);
    s.all(&[
        "create or replace sequence sq start 1000",
        "update t set n = sq.nextval from src s where t.k = s.k",
    ]);
    let updated = "select count(*), count(distinct n), min(n) >= 1000 from t where k <> 5";
    assert_eq!(s.rows(updated), ["5|5|true"]);
    s.run("delete from t using src s where t.k = s.k and sq.nextval < 0");
    assert_eq!(s.rows("select count(*) from t"), ["6"]);

    // INSERT OVERWRITE and TRUNCATE go on counting.
    let highest = "select max(id) from t";
    let before: i64 = s.rows(highest)[0].parse().unwrap();
    s.run("insert overwrite into t (k) select k from src");
    let lowest = s.rows("select min(id) from t")[0].parse::<i64>().unwrap();
    assert!(lowest > before, "{lowest} after {before}");
    let before: i64 = s.rows(highest)[0].parse().unwrap();
    s.all(&["truncate table t", "insert into t (k) values (1)"]);
    assert_eq!(s.rows("select id from t"), [(before + 1).to_string()]);
}

#[test]
fn a_target_row_that_several_source_rows_change_fails_by_default() {
    let s = session();
    s.all(&[
        "create table m5 (id int, v varchar)",
        "create table m5_src (id int, v varchar)",
        "insert into m5 values (1, 'a'), (2, 'b')",
        "insert into m5_src values (1, 'X'), (1, 'Y'), (3, 'P'), (3, 'Q')",
    ]);
    let on = "merge into m5 using m5_src s on m5.id = s.id";
    let e = s.error(&format!("{on} when matched then update set v = s.v"));
    assert_eq!(
        (e.code.as_str(), e.sqlstate.as_str(), e.message.as_str()),
        (
            "100090",
            "42P18",
            "Duplicate row detected during DML action\nRow Values: [1, \"a\"]"
        )
    );
    // Also when every source row would write the same value.
    let same = format!("{on} when matched then update set v = 'same'");
    assert_eq!(s.error(&same).code, "100090");
    let both = format!(
        "{on} when matched and s.v = 'X' then update set v = 'upd' when matched and s.v = 'Y' then delete"
    );
    assert_eq!(s.error(&both).code, "100090");
    assert_eq!(s.rows("select * from m5 order by id"), ["1|a", "2|b"]);
    // One source row is left by the condition: nothing is ambiguous.
    assert_eq!(
        s.merge(&format!(
            "{on} when matched and s.v = 'X' then update set v = s.v"
        )),
        counts(&["updated"], "1")
    );
    // Source rows that find no target row are all inserted.
    assert_eq!(
        s.merge(&format!(
            "{on} when not matched then insert (id, v) values (s.id, s.v)"
        )),
        counts(&["inserted"], "2")
    );
    assert_eq!(
        s.rows("select * from m5 order by id, v"),
        ["1|X", "2|b", "3|P", "3|Q"]
    );
    // One source row for two target rows changes both.
    assert_eq!(
        s.merge(
            "merge into m5 using (select distinct id from m5_src) s on m5.id = s.id \
             when matched then update set v = 'dup target'"
        ),
        counts(&["updated"], "3")
    );
    // Deleted by two source rows is deleted once.
    assert_eq!(
        s.merge(&format!("{on} when matched and m5.id = 1 then delete")),
        counts(&["deleted"], "1")
    );
    // With the parameter off, one of the source rows is used.
    s.run("alter session set error_on_nondeterministic_merge = false");
    assert_eq!(s.merge(&same), counts(&["updated"], "2"));
    assert_eq!(
        s.rows("select * from m5 order by id, v"),
        ["2|b", "3|same", "3|same"]
    );
    s.run("alter session unset error_on_nondeterministic_merge");
    assert_eq!(s.error(&same).code, "100090");
}

#[test]
fn null_keys_match_only_with_a_null_safe_condition() {
    let s = session();
    s.all(&[
        "create table m7 (id int, v varchar)",
        "create table m7_src (id int, v varchar)",
        "insert into m7 values (null, 'target null'), (1, 'a')",
        "insert into m7_src values (null, 'source null'), (1, 'A')",
    ]);
    assert_eq!(
        s.merge(
            "merge into m7 t using m7_src s on t.id = s.id \
             when matched then update set v = s.v \
             when not matched then insert (id, v) values (s.id, s.v)"
        ),
        counts(&["inserted", "updated"], "1|1")
    );
    assert_eq!(
        s.rows("select * from m7 order by id, v"),
        ["1|A", "NULL|source null", "NULL|target null"]
    );
    assert_eq!(
        s.merge(
            "merge into m7 t using m7_src s on t.id is not distinct from s.id and t.v = s.v \
             when matched then delete"
        ),
        counts(&["deleted"], "2")
    );
    assert_eq!(s.rows("select * from m7"), ["NULL|target null"]);
}

#[test]
fn the_source_is_a_table_a_subquery_or_the_target_itself() {
    let s = session();
    s.all(&[
        "create table m8 (id int, v varchar)",
        "create table m8_empty (id int, v varchar)",
        "insert into m8 values (1, 'a'), (2, 'b')",
    ]);
    let upsert = "when matched then update set v = s.v when not matched then insert (id, v) values (s.id, s.v)";
    assert_eq!(
        s.merge(&format!(
            "merge into m8 using m8_empty s on m8.id = s.id {upsert}"
        )),
        counts(&["inserted", "updated"], "0|0")
    );
    assert_eq!(
        s.merge(
            "merge into m8 using (select 3 as id, 'c' as v) s on false \
             when not matched then insert (id, v) values (s.id, s.v)"
        ),
        counts(&["inserted"], "1")
    );
    assert_eq!(
        s.merge(
            "merge into m8 using (select 9 as id) s on true when matched then update set v = 'all'"
        ),
        counts(&["updated"], "3")
    );
    assert_eq!(
        s.merge(&format!(
            "merge into d.public.m8 using (select * from (values (1, 'one'), (4, 'four')) as x (id, v)) s \
             on m8.id = s.id {upsert}"
        )),
        counts(&["inserted", "updated"], "1|1")
    );
    assert_eq!(
        s.rows("select * from m8 order by id"),
        ["1|one", "2|all", "3|all", "4|four"]
    );
    // The source reads the table as it was before the statement.
    assert_eq!(
        s.merge("merge into m8 using m8 s on m8.id = s.id + 1 when matched then update set v = s.v || '+'"),
        counts(&["updated"], "3")
    );
    assert_eq!(
        s.rows("select * from m8 order by id"),
        ["1|one", "2|one+", "3|all+", "4|all+"]
    );
    assert_eq!(
        s.merge("merge into m8 t using m8 s on t.id = s.id when matched and s.id > 2 then delete"),
        counts(&["deleted"], "2")
    );
    // A subquery without an alias; its columns have no qualifier.
    assert_eq!(
        s.merge("merge into m8 using (select 1 as k) on m8.id = k when matched then update set v = 'k' || k"),
        counts(&["updated"], "1")
    );
    assert_eq!(s.rows("select * from m8 order by id"), ["1|k1", "2|one+"]);
    // A statement that changes nothing writes no version.
    assert_eq!(
        s.merge("merge into m8 using (select 7 as id) s on m8.id = s.id when matched then delete"),
        counts(&["deleted"], "0")
    );
}

#[test]
fn values_are_converted_and_checked_as_in_insert_and_update() {
    let s = session();
    s.all(&[
        "create table m9 (id int not null, n number(4,1), s varchar(3) not null)",
        "create table m9_src (id varchar, n varchar, s varchar)",
        "insert into m9 values (1, 1.0, 'a')",
        "insert into m9_src values ('1', '2.25', 'b'), ('2', '3.35', 'c')",
    ]);
    let on = "merge into m9 using m9_src s on m9.id = s.id";
    assert_eq!(
        s.merge(&format!(
            "{on} when matched then update set n = s.n, s = s.s \
             when not matched then insert (id, n, s) values (s.id, s.n, s.s)"
        )),
        counts(&["inserted", "updated"], "1|1")
    );
    assert_eq!(
        s.rows("select id, n::varchar, s from m9 order by id"),
        ["1|2.3|b", "2|3.4|c"]
    );
    for (sql, code) in [
        (
            format!("{on} when matched then update set s = 'long!'"),
            "100078",
        ),
        (
            format!("{on} when matched then update set n = 12345"),
            "100046",
        ),
        (
            format!("{on} when matched and s.id = '2' then update set s = null"),
            "100072",
        ),
        (
            "merge into m9 using (select 5 as id) s on m9.id = s.id \
             when not matched then insert (id, n) values (s.id, 1)"
                .to_string(),
            "100072",
        ),
    ] {
        assert_eq!(s.error(&sql).code, code, "{sql}");
    }
    assert_eq!(
        s.rows("select count(*) from m9 where s in ('b', 'c')"),
        ["2"]
    );
}

#[test]
fn names_that_do_not_resolve_fail_as_in_a_select() {
    let s = session();
    s.all(&[
        "create table m10 (id int, v varchar)",
        "create table m10_src (id int, v varchar)",
        "insert into m10 values (1, 'a')",
        "insert into m10_src values (1, 'A')",
    ]);
    let on = "merge into m10 using m10_src s on m10.id = s.id";
    for (sql, code) in [
        (
            "merge into nope using m10_src s on nope.id = s.id when matched then delete"
                .to_string(),
            "002003",
        ),
        (
            "merge into m10 using nope s on m10.id = s.id when matched then delete".to_string(),
            "002003",
        ),
        (
            "merge into m10 using m10_src s on id = s.id when matched then delete".to_string(),
            "002028",
        ),
        (format!("{on} when matched then update set v = v"), "002028"),
        (
            format!("{on} when matched then update set nope = 1"),
            "000904",
        ),
        (
            format!("{on} when matched then update set v = 'a', v = 'b'"),
            "002025",
        ),
        (
            "merge into m10 using m10_src s on m10.id = s.nope when matched then delete"
                .to_string(),
            "000904",
        ),
        (
            "merge into m10 using m10_src s when matched then delete".to_string(),
            "001003",
        ),
        (
            "merge m10 using m10_src s on m10.id = s.id when matched then delete".to_string(),
            "001003",
        ),
    ] {
        assert_eq!(s.error(&sql).code, code, "{sql}");
    }
    // The target's columns take its name or its alias as a qualifier.
    assert_eq!(
        s.merge(&format!("{on} when matched then update set m10.v = s.v")),
        counts(&["updated"], "1")
    );
    assert_eq!(
        s.merge("merge into m10 t using m10_src s on t.id = s.id when matched then update set t.v = s.v || '!'"),
        counts(&["updated"], "1")
    );
    assert_eq!(s.rows("select * from m10"), ["1|A!"]);
}

#[test]
fn binds_keep_their_positions_and_a_describe_changes_nothing() {
    let s = session();
    s.all(&[
        "create table t (id int, v varchar, added varchar default 'yes')",
        "insert into t (id, v) values (1, 'a'), (2, 'b')",
    ]);
    let sql = "merge into t using (select ? as id, ? as v) s on t.id = s.id \
               when matched and t.v <> ? then update set v = s.v || ? \
               when not matched then insert (id, v) values (s.id, ?)";
    let binds = |id: &str| {
        BTreeMap::from([
            (1, Bind::new("FIXED", Some(id))),
            (2, Bind::new("TEXT", Some("new"))),
            (3, Bind::new("TEXT", Some("zz"))),
            (4, Bind::new("TEXT", Some("!"))),
            (5, Bind::new("TEXT", Some("ins"))),
        ])
    };
    let described = s.svc.describe(&s.token, sql, &BTreeMap::new()).unwrap();
    assert_eq!(described.bind_count, 5);
    assert_eq!(
        described
            .columns
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>(),
        ["number of rows inserted", "number of rows updated"]
    );
    assert_eq!(described.rows, Vec::<Vec<Value>>::new());
    assert_eq!(
        s.rows("select * from t order by id"),
        ["1|a|yes", "2|b|yes"]
    );
    for (id, row) in [("1", "0|1"), ("3", "1|0")] {
        let out = s.svc.execute_with_binds(&s.token, sql, &binds(id)).unwrap();
        assert_eq!(cells(&out), [row]);
    }
    assert_eq!(
        s.rows("select * from t order by id"),
        ["1|new!|yes", "2|b|yes", "3|ins|yes"]
    );
    let missing = s
        .svc
        .execute_with_binds(&s.token, sql, &BTreeMap::new())
        .unwrap_err();
    assert_eq!(missing.error.code, "002049");
}

#[test]
fn the_shape_dbt_sends_for_an_incremental_model_works() {
    let s = session();
    s.all(&[
        "create schema analytics",
        "create table d.analytics.orders (id int, status varchar, amount number(10,2), updated_at timestamp_ntz)",
        "insert into d.analytics.orders values (1, 'new', 10, '2024-01-01'), (2, 'new', 20, '2024-01-01')",
        "create table d.analytics.orders__dbt_tmp (id int, status varchar, amount number(10,2), updated_at timestamp_ntz)",
        "insert into d.analytics.orders__dbt_tmp values (2, 'paid', 20, '2024-01-02'), (3, 'new', 30, '2024-01-02')",
    ]);
    let out = s.run(
        r#"merge into d.analytics.orders as DBT_INTERNAL_DEST
        using d.analytics.orders__dbt_tmp as DBT_INTERNAL_SOURCE
        on ((DBT_INTERNAL_SOURCE.id = DBT_INTERNAL_DEST.id))

    when matched then update set
        "ID" = DBT_INTERNAL_SOURCE."ID","STATUS" = DBT_INTERNAL_SOURCE."STATUS","AMOUNT" = DBT_INTERNAL_SOURCE."AMOUNT","UPDATED_AT" = DBT_INTERNAL_SOURCE."UPDATED_AT"

    when not matched then insert
        ("ID", "STATUS", "AMOUNT", "UPDATED_AT")
    values
        ("ID", "STATUS", "AMOUNT", "UPDATED_AT")
"#,
    );
    assert_eq!(cells(&out), ["1|1"]);
    assert_eq!(
        s.rows("select id, status, amount::int, updated_at::date::varchar from d.analytics.orders order by id"),
        ["1|new|10|2024-01-01", "2|paid|20|2024-01-02", "3|new|30|2024-01-02"]
    );
}

#[test]
fn what_the_note_says_about_the_edges_holds() {
    let s = session();
    s.all(&[
        "create table m11 (id int, v varchar, n int)",
        "create table m11_src (id int, v varchar)",
        "insert into m11 values (1, 'a', 1)",
        "insert into m11_src values (1, 'not a number'), (2, '22')",
    ]);
    let on = "merge into m11 using m11_src s on m11.id = s.id";
    // An INSERT's values are computed for the source rows without a target
    // row only: the matched row's text is no number.
    let insert = "then insert (id, n) values (s.id, s.v::int)";
    assert_eq!(
        s.merge(&format!("{on} when not matched {insert}")),
        counts(&["inserted"], "1")
    );
    // An UPDATE's values are computed for the rows its clause takes only.
    assert_eq!(
        s.merge(&format!(
            "{on} when matched and s.id > 1 then update set n = s.v::int + 1"
        )),
        counts(&["updated"], "1")
    );
    assert_eq!(
        s.rows("select * from m11 order by id"),
        ["1|a|1", "2|NULL|23"]
    );
    for (sql, code) in [
        (
            "merge into m11 using m11 on m11.id = m11.id when matched then delete",
            "002027",
        ),
        (
            "merge into m11 using m11_src s on 'abc' when matched then delete",
            "002034",
        ),
        (
            "merge into m11 using m11_src s on m11.id = s.id when not matched then insert (id) values (count(*))",
            "SNOWMOCK-0001",
        ),
        (
            "merge into m11 using table(flatten(1)) s on m11.id = s.id when matched then delete",
            // Recorded from Snowflake 2026-12-25.
            "001007",
        ),
        (
            "merge into m11 using m11_src s on m11.id = s.id when matched then update all by name",
            "002032",
        ),
    ] {
        assert_eq!(s.error(sql).code, code, "{sql}");
    }
    // The names the query uses can't be a column's.
    s.run("create table odd (id int, \"__SNOWMOCK_ROW\" int)");
    s.run("insert into odd values (1, 1)");
    s.error("merge into odd using m11_src s on odd.id = s.id when matched then update set id = 5");
    assert_eq!(s.rows("select * from odd"), ["1|1"]);
    // Columns added and dropped since the rows were written.
    s.all(&[
        "alter table m11 add column extra int default 5",
        "alter table m11 drop column v",
    ]);
    assert_eq!(
        s.merge(&format!(
            "{on} when matched then update set n = 0 when not matched then insert (id) values (s.id)"
        )),
        counts(&["inserted", "updated"], "0|2")
    );
    assert_eq!(s.rows("select * from m11 order by id"), ["1|0|5", "2|0|5"]);
    // The target's full name as a qualifier.
    assert_eq!(
        s.merge("merge into m11 using m11_src s on d.public.m11.id = s.id when matched and public.m11.id = 2 then delete"),
        counts(&["deleted"], "1")
    );
}

#[test]
fn empty_sides_and_a_merge_that_leaves_no_row() {
    let s = session();
    s.all(&[
        "create table t (id int, v varchar)",
        "create table src (id int, v varchar)",
        "insert into src values (1, 'a'), (2, 'b')",
    ]);
    let upsert = "when matched then update set v = s.v when not matched then insert (id, v) values (s.id, s.v)";
    // An empty target: every source row is new, whatever the condition.
    assert_eq!(
        s.merge(&format!("merge into t using src s on true {upsert}")),
        counts(&["inserted", "updated"], "2|0")
    );
    assert_eq!(s.rows("select * from t order by id"), ["1|a", "2|b"]);
    // Every row is deleted, and the table takes rows again.
    assert_eq!(
        s.merge("merge into t using t s on t.id = s.id when matched then delete"),
        counts(&["deleted"], "2")
    );
    assert_eq!(s.rows("select count(*) from t"), ["0"]);
    assert_eq!(
        s.merge(&format!("merge into t using src s on false {upsert}")),
        counts(&["inserted", "updated"], "2|0")
    );
    assert_eq!(
        s.merge(&format!(
            "merge into t using (select * from src where false) s on t.id = s.id {upsert}"
        )),
        counts(&["inserted", "updated"], "0|0")
    );
    assert_eq!(s.rows("select * from t order by id"), ["1|a", "2|b"]);
}

/// The names the query uses, as columns of the target or the source: the
/// statement fails or does what it says, and never reads the wrong column.
#[test]
fn columns_named_like_the_query_s_own_never_change_the_result() {
    for name in [
        "__SNOWMOCK_ROW",
        "__SNOWMOCK_SOURCE",
        "__SNOWMOCK_INSERT",
        "__SNOWMOCK_CLAUSE",
        "__SNOWMOCK_SET_0",
        "__SNOWMOCK_SET_1",
    ] {
        for odd_target in [true, false] {
            let s = session();
            let (target, source) = if odd_target { (name, "x") } else { ("x", name) };
            s.all(&[
                &format!("create table t (id int, \"{target}\" boolean)"),
                &format!("create table src (id int, \"{source}\" boolean)"),
                "insert into t values (1, false), (2, false)",
                "insert into src values (1, false), (3, false)",
            ]);
            let sql = "merge into t using src s on t.id = s.id \
                       when matched then update set id = s.id + 10 \
                       when not matched then insert (id) values (s.id)";
            match s.svc.execute(&s.token, sql) {
                Ok(out) => {
                    assert_eq!(cells(&out), ["1|1"], "{name} {odd_target}");
                    assert_eq!(
                        s.rows("select * from t order by id"),
                        ["2|false", "3|NULL", "11|false"],
                        "{name} {odd_target}"
                    );
                }
                Err(_) => assert_eq!(
                    s.rows("select * from t order by id"),
                    ["1|false", "2|false"],
                    "{name} {odd_target}"
                ),
            }
        }
    }
}

fn out(s: &Session, sql: &str, kind: StatementKind) -> (Vec<String>, Vec<String>) {
    let out = s.run(sql);
    assert_eq!(out.kind, kind, "{sql}");
    (
        out.columns.iter().map(|c| c.name.clone()).collect(),
        cells(&out),
    )
}

#[test]
fn update_from_gives_the_joined_rows_new_values() {
    let s = session();
    s.all(&[
        "create table t (id int, v varchar, n int)",
        "create table src (id int, v varchar, n int)",
        "insert into t values (1, 'a', 1), (2, 'b', 2), (3, 'c', 3)",
        "insert into src values (1, 'A', 10), (2, 'B', null), (4, 'D', 40)",
    ]);
    let names = [
        "number of rows updated",
        "number of multi-joined rows updated",
    ];
    let updated = |row: &str| (names.map(String::from).to_vec(), vec![row.to_string()]);
    // The WHERE is the join's condition and a filter on both sides at once.
    assert_eq!(
        out(
            &s,
            "update t set v = src.v, n = t.n + src.n from src where t.id = src.id and src.n > 5",
            StatementKind::Update
        ),
        updated("1|0")
    );
    assert_eq!(
        s.rows("select * from t order by id"),
        ["1|A|11", "2|b|2", "3|c|3"]
    );
    // An alias on each side, a subquery as the source, and a qualified target column.
    assert_eq!(
        out(
            &s,
            "update d.public.t x set x.v = y.v || '!' from (select id, v from src where id < 4) y where x.id = y.id",
            StatementKind::Update
        ),
        updated("2|0")
    );
    assert_eq!(
        s.rows("select * from t order by id"),
        ["1|A!|11", "2|B!|2", "3|c|3"]
    );
    // No WHERE: every target row joins every source row. One of them is used,
    // and each such target row counts as multi-joined.
    assert_eq!(
        out(&s, "update t set n = 0 from src", StatementKind::Update),
        updated("3|3")
    );
    assert_eq!(s.rows("select distinct n from t"), ["0"]);
    // With the parameter on, that is an error and nothing changes.
    s.run("alter session set error_on_nondeterministic_update = true");
    let e = s.error("update t set n = src.n from src where t.id >= src.id");
    assert_eq!((e.code.as_str(), e.sqlstate.as_str()), ("100090", "42P18"));
    assert_eq!(
        out(
            &s,
            "update t set n = 5 from src where t.id = src.id",
            StatementKind::Update
        ),
        updated("2|0")
    );
    s.run("alter session unset error_on_nondeterministic_update");
    assert_eq!(
        s.rows("select id, n from t order by id"),
        ["1|5", "2|5", "3|0"]
    );
    // Nothing joins: nothing is written.
    assert_eq!(
        out(
            &s,
            "update t set n = 1 from src where t.id = src.id + 100",
            StatementKind::Update
        ),
        updated("0|0")
    );
    // The table as its own source.
    assert_eq!(
        out(
            &s,
            "update t set v = o.v from t o where t.id = o.id + 1",
            StatementKind::Update
        ),
        updated("2|0")
    );
    assert_eq!(
        s.rows("select id, v from t order by id"),
        ["1|A!", "2|A!", "3|B!"]
    );
}

#[test]
fn an_update_from_that_fails_changes_nothing() {
    let s = session();
    s.all(&[
        "create table t (id int, v varchar, n int)",
        "create table src (id int, v varchar, n int)",
        "insert into t values (1, 'a', 1), (2, 'b', 2), (3, 'c', 3)",
        "insert into src values (1, 'A', 10), (2, 'B', null), (4, 'D', 40)",
    ]);
    for (sql, code) in [
        ("update t set v = id from src where t.id = src.id", "002028"),
        (
            "update t set nope = 1 from src where t.id = src.id",
            "000904",
        ),
        (
            "update t set v = src.nope from src where t.id = src.id",
            "000904",
        ),
        (
            "update t set v = 1 from nope where t.id = nope.id",
            "002003",
        ),
        (
            "update t set v = 'much too long for it'::varchar, n = 'x' from src where t.id = src.id",
            "100038",
        ),
        (
            "update t set v = 1 from src, src where t.id = src.id",
            "002027",
        ),
        ("update t set v = 1 from t where t.id = 1", "002027"),
        (
            "update t set n = sum(src.n) over () from src where t.id = src.id",
            "090026",
        ),
    ] {
        assert_eq!(s.error(sql).code, code, "{sql}");
    }
    assert_eq!(
        s.rows("select id, v from t order by id"),
        ["1|a", "2|b", "3|c"]
    );
}

#[test]
fn delete_using_takes_the_joined_rows() {
    let s = session();
    s.all(&[
        "create table t (id int, v varchar)",
        "create table src (id int, v varchar)",
        "insert into t values (1, 'a'), (2, 'b'), (3, 'c'), (4, 'd')",
        "insert into src values (1, 'x'), (1, 'y'), (3, 'c'), (9, 'z')",
    ]);
    let deleted = |row: &str| {
        (
            vec!["number of rows deleted".to_string()],
            vec![row.to_string()],
        )
    };
    // Row 1 joins two source rows and is deleted once.
    assert_eq!(
        out(
            &s,
            "delete from t using src where t.id = src.id and src.v <> 'c'",
            StatementKind::Delete
        ),
        deleted("1")
    );
    assert_eq!(s.rows("select id from t order by id"), ["2", "3", "4"]);
    assert_eq!(
        out(
            &s,
            "delete from t x using (select max(id) id from src where id < 9) y where x.id = y.id or x.v = 'd'",
            StatementKind::Delete
        ),
        deleted("2")
    );
    assert_eq!(
        out(
            &s,
            "delete from t using src where t.id = src.id",
            StatementKind::Delete
        ),
        deleted("0")
    );
    for (sql, code) in [
        ("delete from t using src where id = 2", "002028"),
        ("delete from t using nope where t.id = nope.id", "002003"),
        ("delete from t using t where t.id = 2", "002027"),
    ] {
        assert_eq!(s.error(sql).code, code, "{sql}");
    }
    // No WHERE and a source with rows: every row goes. An empty source deletes nothing.
    assert_eq!(
        out(
            &s,
            "delete from t using (select 1 where false) e",
            StatementKind::Delete
        ),
        deleted("0")
    );
    assert_eq!(
        out(&s, "delete from t using src", StatementKind::Delete),
        deleted("1")
    );
    assert_eq!(s.rows("select count(*) from t"), ["0"]);
}

#[test]
fn binds_of_an_update_from_and_a_delete_using_keep_their_positions() {
    let s = session();
    s.all(&[
        "create table t (id int, v varchar)",
        "insert into t values (1, 'a'), (2, 'b'), (3, 'c')",
    ]);
    let text = |v: &str| Bind::new("TEXT", Some(v));
    let fixed = |v: &str| Bind::new("FIXED", Some(v));
    let sql =
        "update t set v = ? || s.v from (select ? as id, ? as v) s where t.id = s.id and t.v <> ?";
    let binds = BTreeMap::from([
        (1, text("<")),
        (2, fixed("2")),
        (3, text("new")),
        (4, text("zz")),
    ]);
    assert_eq!(
        s.svc
            .describe(&s.token, sql, &BTreeMap::new())
            .unwrap()
            .bind_count,
        4
    );
    assert_eq!(
        cells(&s.svc.execute_with_binds(&s.token, sql, &binds).unwrap()),
        ["1|0"]
    );
    let sql = "delete from t using (select ? as id) s where t.id = s.id or t.v = ?";
    let binds = BTreeMap::from([(1, fixed("1")), (2, text("c"))]);
    assert_eq!(
        cells(&s.svc.execute_with_binds(&s.token, sql, &binds).unwrap()),
        ["2"]
    );
    assert_eq!(s.rows("select * from t"), ["2|<new"]);
}

#[test]
fn subqueries_in_the_conditions() {
    let s = session();
    s.all(&[
        "create table t (id int, v varchar)",
        "create table src (id int, v varchar)",
        "create table u (id int)",
        "insert into t values (1, 'a'), (2, 'b'), (3, 'c')",
        "insert into src values (1, 'A'), (2, 'B'), (3, 'C')",
        "insert into u values (2), (3)",
    ]);
    // In the condition that joins the two sides, also for the source rows
    // that it leaves without a target row.
    s.run("begin");
    for (sql, row) in [
        (
            "update t set v = s.v from src s where t.id = s.id and t.id in (select id from u)",
            "2|0",
        ),
        (
            "merge into t using src s on t.id = s.id and s.id > (select min(id) from u) \
             when matched then delete when not matched then insert values (s.id * 10, s.v)",
            "2|1",
        ),
        (
            "delete from t using src s where t.id = s.id and exists (select 1 from u where u.id = t.id)",
            "1",
        ),
    ] {
        assert_eq!(s.rows(sql), [row], "{sql}");
    }
    assert_eq!(
        s.rows("select * from t order by id"),
        ["1|a", "10|A", "20|B"]
    );
    s.run("rollback");
    // In a value, in a clause's condition and in the source.
    for (sql, row) in [
        (
            "update t set v = (select max(v) from src) from src s where t.id = s.id and s.id = 1",
            "1|0",
        ),
        (
            "merge into t using (select * from src where id in (select id from u)) s on t.id = s.id \
             when matched and s.id = (select max(id) from u) then delete \
             when matched then update set v = (select min(v) from src where id = s.id)",
            "1|1",
        ),
        (
            "delete from t using (select id from u where id < (select max(id) from u)) s where t.id = s.id",
            "1",
        ),
    ] {
        match s.svc.execute(&s.token, sql) {
            Ok(out) => assert_eq!(cells(&out), [row], "{sql}"),
            Err(e) => panic!("{sql}: {}", e.error),
        }
    }
    assert_eq!(s.rows("select * from t"), ["1|C"]);
}

#[test]
fn a_rollback_takes_a_merge_back_out() {
    let s = session();
    s.all(&[
        "create table t (id int, v varchar)",
        "insert into t values (1, 'a'), (2, 'b')",
        "begin",
    ]);
    assert_eq!(
        s.merge(
            "merge into t using (select 2 as id union all select 3) s on t.id = s.id \
             when matched then delete when not matched then insert (id, v) values (s.id, 'new')"
        ),
        counts(&["inserted", "deleted"], "1|1")
    );
    assert_eq!(s.rows("select * from t order by id"), ["1|a", "3|new"]);
    s.run("rollback");
    assert_eq!(s.rows("select * from t order by id"), ["1|a", "2|b"]);
}

#[test]
fn rows_of_several_partitions_keep_their_numbers() {
    let s = session();
    s.all(&[
        "create table t (id int, v varchar)",
        "create table src (id int, v varchar)",
    ]);
    // Each INSERT writes a partition, and the conditions prune some of them.
    for id in 1..=5 {
        s.run(&format!("insert into t values ({id}, 'a'), ({id}0, 'b')"));
    }
    s.run("insert into src values (30, 'S'), (4, 'S'), (77, 'S')");
    assert_eq!(s.rows("update t set v = 'x' where id = 4"), ["1|0"]);
    for id in [6, 7] {
        s.run(&format!("insert into t values ({id}, 'a')"));
    }
    assert_eq!(s.rows("delete from t where id between 2 and 3"), ["2"]);
    assert_eq!(
        s.rows("update t set v = s.v from src s where t.id = s.id and t.id > 20"),
        ["1|0"]
    );
    assert_eq!(
        s.merge(
            "merge into t using src s on t.id = s.id and t.id < 10 \
             when matched then update set v = 'm' \
             when not matched and s.id > 50 then insert values (s.id, s.v)"
        ),
        counts(&["inserted", "updated"], "1|1")
    );
    assert_eq!(
        s.rows("select * from t order by id"),
        [
            "1|a", "4|m", "5|a", "6|a", "7|a", "10|b", "20|b", "30|S", "40|b", "50|b", "77|S"
        ]
    );
}

#[test]
fn conditions_guard_the_conversions_after_them() {
    let s = session();
    s.all(&[
        "create table y (k varchar, s varchar)",
        "insert into y values ('d', '2024-01-02'), ('d', '2023-01-01'), ('x', 'no date')",
    ]);
    assert_eq!(
        s.rows("update y set s = s where k = 'd' and s::date >= '2024-01-01'"),
        ["1|0"]
    );
    assert_eq!(
        s.rows("delete from y where k = 'd' and s::date >= '2024-01-01'"),
        ["1"]
    );
    assert_eq!(s.rows("select count(*) from y"), ["2"]);
}

#[test]
fn a_table_can_be_named_in_several_ways() {
    let s = session();
    s.all(&["create table t (id int)", "insert into t values (1), (2)"]);
    assert_eq!(
        s.rows("select * from d.public.t where id = (select max(id) from t)"),
        ["2"]
    );
    assert_eq!(
        s.rows("select count(*) from t a, public.t b, d.public.t c"),
        ["8"]
    );
    assert_eq!(
        s.rows(
            "delete from d.public.t where id = (select max(id) from public.t) and d.public.t.id > 0"
        ),
        ["1"]
    );
    assert_eq!(
        s.rows(
            "select count(*) from information_schema.schemata a, d.information_schema.schemata b \
             where a.schema_name = 'PUBLIC' and b.schema_name = 'PUBLIC'"
        ),
        ["1"]
    );
    assert_eq!(s.rows("insert into t select id + 1 from d.public.t"), ["1"]);
    assert_eq!(s.rows("select * from t order by id"), ["1", "2"]);
}

#[test]
fn all_by_name_takes_binds_and_can_be_described() {
    let s = session();
    s.all(&[
        "create table t (id int, v varchar)",
        "insert into t values (1, 'a')",
    ]);
    let sql = "merge into t using (select ? as v, ? as id) s on t.id = s.id and s.id < ? \
               when matched then update all by name when not matched then insert all by name";
    let binds = BTreeMap::from([
        (1, Bind::new("TEXT", Some("z"))),
        (2, Bind::new("FIXED", Some("1"))),
        (3, Bind::new("FIXED", Some("5"))),
    ]);
    let described = s.svc.describe(&s.token, sql, &BTreeMap::new()).unwrap();
    assert_eq!(described.columns.len(), 2);
    let out = s.svc.execute_with_binds(&s.token, sql, &binds).unwrap();
    assert_eq!(cells(&out), ["0|1"]);
    assert_eq!(s.rows("select * from t"), ["1|z"]);
}

#[test]
fn semi_structured_columns_are_kept_and_changed() {
    let s = session();
    s.all(&[
        "create table t (id int, v variant, a array)",
        "insert into t select 1, parse_json('{\"k\":1}'), parse_json('[1]')::array",
        "insert into t select 2, parse_json('2'), null",
    ]);
    // Rows that a statement doesn't change keep their values.
    assert_eq!(s.rows("update t set id = 3 where id = 2"), ["1|0"]);
    assert_eq!(
        s.rows("select id, to_json(v), to_json(a) from t order by id"),
        ["1|{\"k\":1}|[1]", "3|2|NULL"]
    );
    assert_eq!(
        s.merge(
            "merge into t using (select 1 id, parse_json('[7]') j union all select 9, parse_json('8')) s \
             on t.id = s.id when matched then update set v = s.j \
             when not matched then insert (id, v) values (s.id, s.j)"
        ),
        counts(&["inserted", "updated"], "1|1")
    );
    assert_eq!(
        s.rows("update t set v = null, a = default where id = 3"),
        ["1|0"]
    );
    assert_eq!(
        s.rows("select id, to_json(v), to_json(a) from t order by id"),
        ["1|[7]|[1]", "3|NULL|NULL", "9|8|NULL"]
    );
}
