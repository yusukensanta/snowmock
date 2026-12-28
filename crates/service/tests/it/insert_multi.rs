//! What a recording can't hold of `INSERT ALL` and `INSERT FIRST`:
//! transactions, binds, defaults, describe requests and result columns. The
//! rest is replayed from `tests/recorded/insert_multi.txt`.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Bind, Credentials, QueryOutcome, RequestedContext, Service, StatementKind};

struct Session {
    svc: Service,
    token: String,
}

fn login(svc: &Service) -> String {
    svc.login(
        &Credentials {
            account: None,
            user: Some("multi".into()),
        },
        &RequestedContext::default(),
    )
    .unwrap()
    .session_token
}

fn session() -> Session {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let token = login(&svc);
    let session = Session { svc, token };
    session.run("create database d");
    session.run("create table a (id int, v varchar default 'da')");
    session.run("create table b (id int, v varchar)");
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

fn names(out: &QueryOutcome) -> Vec<&str> {
    out.columns.iter().map(|c| c.name.as_str()).collect()
}

const BOTH: &str = "select 'a', id, v from a union all select 'b', id, v from b order by 1, 2, 3";

#[test]
fn a_table_has_one_count_however_it_is_named() {
    let s = session();
    let out = s.run(
        "insert all into a (id) values (x) into d.public.a (id, v) values (x + 1, default) \
         into public.\"A\" values (x + 2, 'z') select 1 x",
    );
    assert_eq!(out.kind, StatementKind::MultiInsert);
    assert_eq!(names(&out), ["number of rows inserted"]);
    assert_eq!(cells(&out), ["3"]);
    assert_eq!(
        s.rows("select * from a order by id"),
        ["1|da", "2|da", "3|z"]
    );
    let out = s.run("insert all into b into a select 9, 'n'");
    assert_eq!(
        names(&out),
        [
            "number of rows inserted into B",
            "number of rows inserted into A"
        ]
    );
}

#[test]
fn defaults_identities_and_sequences_give_each_row_its_own_value() {
    let s = session();
    s.run("create sequence seq");
    s.run("create table c (id int autoincrement, n int default seq.nextval, w varchar)");
    s.run("insert all into c (w) values ('p') into c (id, n, w) values (default, default, 'q') select 1 union all select 2");
    assert_eq!(
        s.rows("select count(*), count(distinct id), count(distinct n), count(n) from c"),
        ["4|4|4|4"]
    );
    // A sequence in the query gives both tables one value.
    s.run("insert all into a (id) values (k) into b (id) values (k) select seq.nextval k from table(generator(rowcount => 3))");
    assert_eq!(
        s.rows("select count(*) from a join b on a.id = b.id"),
        ["3"]
    );
}

/// The rows of a source that is computed come in several batches, which
/// threads can finish in any order (#1252).
#[test]
fn numbers_follow_the_order_of_the_source() {
    let s = session();
    s.run("create table src as select seq4() + 1 as n from table(generator(rowcount => 100000))");
    s.run("create sequence seq order");
    for (table, column) in [
        ("t", "id int autoincrement order"),
        ("u", "id int default seq.nextval"),
    ] {
        s.run(&format!("create table {table} ({column}, k int)"));
        s.run(&format!(
            "insert all into {table} (k) values (k) select n::int as k from src"
        ));
        assert_eq!(
            s.rows(&format!("select count_if(id <> k) from {table}")),
            ["0"],
            "{table}"
        );
    }
}

/// Recorded on Snowflake 2026-12-28 (#701).
#[test]
fn tables_of_one_name_in_two_schemas_have_a_count_each() {
    let s = session();
    s.run("create table public.t (n int)");
    s.run("create schema other");
    s.run("create table other.t (n int)");
    let out = s.run("insert all into d.public.t into d.other.t select 1");
    assert_eq!(
        names(&out),
        [
            "number of rows inserted into T",
            "number of rows inserted into T"
        ]
    );
    assert_eq!(cells(&out), ["1|1"]);
}

/// A column that a clause leaves out takes a value of its sequence or identity
/// for each row of the query, taken by the clause or not (recorded 2026-12-28,
/// #701).
#[test]
fn a_left_out_default_uses_a_value_for_every_row() {
    let s = session();
    s.run("create sequence seq");
    s.run("create table q (a int, id int default seq.nextval)");
    s.run("create table r (a int, id int autoincrement)");
    for table in ["q", "r"] {
        for _ in 0..2 {
            s.run(&format!(
                "insert all when k = 2 then into {table} (a) values (k) \
                 select column1 k from values (1), (2), (3)"
            ));
        }
        let ids = s.rows(&format!("select a, id from {table} order by id"));
        assert_eq!(ids, ["2|2", "2|5"], "{table}");
    }
}

#[test]
fn a_rollback_takes_all_tables_back() {
    let s = session();
    s.run("insert into a values (0, 'old')");
    s.run("begin");
    s.run("insert all into a (id) values (1) into b (id) values (2) select 1");
    s.run("insert overwrite all into a (id) values (3) into b (id) values (4) select 1");
    assert_eq!(s.rows(BOTH), ["a|3|da", "b|4|NULL"]);
    s.run("rollback");
    assert_eq!(s.rows(BOTH), ["a|0|old"]);
}

#[test]
fn a_statement_that_fails_writes_no_table() {
    let s = session();
    s.run("create table n (id int not null)");
    s.run("insert into a values (0, 'old')");
    for sql in [
        "insert all into a (id) values (1) into n values (null) select 1",
        "insert overwrite all into a (id) values (1) into n values (null) select 1",
        "insert overwrite all into a (id) values (1) into missing values (1) select 1",
    ] {
        s.code(sql);
        assert_eq!(s.rows(BOTH), ["a|0|old"], "{sql}");
    }
}

#[test]
fn binds_are_numbered_in_the_order_of_the_text() {
    let s = session();
    let bind = |v: &str| Bind::new("TEXT", Some(v));
    let sql = "insert all when x = ? then into a (id, v) values (x, ?) \
               else into b (id, v) values (x, ?) select ? x";
    let binds: BTreeMap<usize, Bind> = ["1", "then", "else", "1"]
        .into_iter()
        .enumerate()
        .map(|(n, v)| (n + 1, bind(v)))
        .collect();
    let described = s.svc.describe(&s.token, sql, &BTreeMap::new()).unwrap();
    assert_eq!(described.columns[0].name, "number of rows inserted into A");
    assert_eq!(s.rows(BOTH), Vec::<String>::new());
    s.svc.execute_with_binds(&s.token, sql, &binds).unwrap();
    assert_eq!(s.rows(BOTH), ["a|1|then"]);
}

#[test]
fn another_session_s_rows_stay_beside_the_new_ones() {
    let s = session();
    let other = login(&s.svc);
    s.svc
        .execute(&other, "insert into d.public.a values (5, 'other')")
        .unwrap();
    s.run("insert all into a (id) values (id) into b select * from a");
    assert_eq!(s.rows(BOTH), ["a|5|da", "a|5|other", "b|5|other"]);
}

#[test]
fn the_query_can_be_any_query() {
    let s = session();
    s.run("insert into a values (1, 'x'), (2, 'y')");
    s.run("create view w as select id, v from a");
    s.run("create temporary table t (p int, q int)");
    // Two columns of one name go by their places.
    s.run("insert all into t into t (p, q) select id, id from w");
    s.run("insert all into t select * from (select id from a) l join (select id from b union all select 7) r");
    assert_eq!(
        s.rows("select p, q from t order by 1, 2"),
        ["1|1", "1|1", "1|7", "2|2", "2|2", "2|7"]
    );
    // A subquery of a value reads the target as it was.
    s.run("insert overwrite all into b values ((select count(*) from b), 'n') into a select * from a where id = 1");
    assert_eq!(s.rows(BOTH), ["a|1|x", "b|0|n"]);
    // A view's and a table's name, lower case, and a CTE named like a target.
    s.run("insert all into b with b as (select 3 id, 'c' v) select * from b");
    assert_eq!(s.rows("select count(*) from b"), ["2"]);
}

#[test]
fn autocommit_off_holds_the_statement_in_a_transaction() {
    let s = session();
    s.run("alter session set autocommit = false");
    s.run("insert all into a (id) values (1) into b (id) values (2) select 1");
    s.run("rollback");
    assert_eq!(s.rows(BOTH), Vec::<String>::new());
}

#[test]
fn a_dollar_column_in_a_subquery_is_the_subquery_s() {
    let s = session();
    s.run("create table o (m int, n int)");
    s.run("insert into o values (1, 2)");
    // The first column of `o`, not the query's (recorded 2026-12-26).
    s.run("insert all into a (id) values ((select max($1) from o)) select 100 as n");
    assert_eq!(s.rows("select id from a"), ["1"]);
}
