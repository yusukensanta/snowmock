//! The keyword `DEFAULT` as a value. The results and codes are recorded on
//! Snowflake (2026-12-25).
#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

struct Session(Service, String);

impl Session {
    fn new() -> Self {
        let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
            0,
        ))));
        let user = Credentials {
            account: None,
            user: Some("alice".into()),
        };
        let token = svc
            .login(&user, &RequestedContext::default())
            .unwrap()
            .session_token;
        let session = Self(svc, token);
        session.run("create database d");
        session
    }

    /// The rows of a statement, each as its values in short, separated by `|`.
    fn run(&self, sql: &str) -> Vec<String> {
        let out = self.0.execute(&self.1, sql);
        out.unwrap_or_else(|e| panic!("{sql}: {}", e.error))
            .rows
            .iter()
            .map(|row| row.iter().map(short).collect::<Vec<_>>().join("|"))
            .collect()
    }

    fn code(&self, sql: &str) -> String {
        self.0
            .execute(&self.1, sql)
            .map(|_| ())
            .unwrap_err()
            .error
            .code
    }
}

fn short(value: &Value) -> String {
    match value {
        Value::Null => "-".into(),
        Value::Text(t) => t.clone(),
        Value::Number { unscaled, scale: 0 } => unscaled.to_string(),
        Value::Float(f) => f.to_string(),
        other => format!("{other:?}"),
    }
}

#[test]
fn a_value_in_an_insert() {
    let s = Session::new();
    s.run("create sequence ids start 100 order");
    s.run(
        "create table t (id int default ids.nextval, n int identity(5, 5), \
         name varchar default 'nobody', f float default 1.5, note varchar, v variant)",
    );
    s.run("insert into t values (default, DEFAULT, default, default, default, default)");
    s.run("insert into t (name, id, note) values (default, 7, 'a'), ('x', default, default)");
    s.run("insert into t (note) values ('b')");
    assert_eq!(
        s.run("select id, n, name, f, note, v from t order by n"),
        [
            "100|5|nobody|1.5|-|-",
            "7|10|nobody|1.5|a|-",
            "101|15|x|1.5|-|-",
            "102|20|nobody|1.5|b|-",
        ]
    );
    // In brackets too, with a sequence, and as the only rows.
    s.run("insert overwrite into t (id, note) values ((default), 'c'), (((default)), 'd')");
    assert_eq!(
        s.run("select id, n, note from t order by n"),
        ["103|25|c", "104|30|d"]
    );
    s.run("create table strict (a int not null, b int)");
    assert_eq!(s.code("insert into strict values (default, 1)"), "100072");
    s.run("insert overwrite into strict values (3, default)");
    assert_eq!(s.run("select * from strict"), ["3|-"]);
}

#[test]
fn a_new_value_in_an_update_and_a_merge() {
    let s = Session::new();
    s.run("create table t (id int, \"n 1\" int default 7, name varchar default 'nobody')");
    s.run("insert into t values (1, 1, 'a'), (2, 2, 'b'), (3, 3, 'c')");
    s.run("update t set \"n 1\" = default, id = id + 10 where id = 1");
    s.run("update t set name = default from (select 2 k) s where t.id = s.k");
    s.run(
        "merge into t using (select 3 k union all select 4) s on t.id = s.k \
         when matched then update set name = 'm', \"n 1\" = default \
         when not matched then insert values (s.k, default, 'new')",
    );
    assert_eq!(
        s.run("select * from t order by id"),
        ["2|2|nobody", "3|7|m", "4|7|new", "11|7|a"]
    );
    s.run("update t set id = (default) where id = 11");
    assert_eq!(s.run("select count(*) from t where id is null"), ["1"]);
}

#[test]
fn a_sequence_in_every_way_to_write_rows() {
    let s = Session::new();
    s.run("create sequence ids start 100 order");
    s.run("create table t (k int, id int default ids.nextval, n int identity(1, 1))");
    let rows = || s.run("select k, id, n from t order by k");
    s.run("insert into t (k) select 1");
    s.run("insert into t (k, id) select 2, ids.nextval");
    assert_eq!(rows(), ["1|100|1", "2|101|2"]);
    s.run("update t set id = default where k = 1");
    s.run("update t set id = ids.nextval from (select 2 k) s where t.k = s.k");
    assert_eq!(rows(), ["1|102|1", "2|103|2"]);
    s.run(
        "merge into t using (select 3 k) s on t.k = s.k \
         when not matched then insert (k) values (s.k)",
    );
    s.run(
        "merge into t using (select 3 k) s on t.k = s.k \
         when matched then update set id = ids.nextval",
    );
    s.run(
        "merge into t using (select 4 k) s on t.k = s.k \
         when not matched then insert (k, id, n) values (s.k, default, default)",
    );
    assert_eq!(rows(), ["1|102|1", "2|103|2", "3|105|3", "4|106|4"]);
    s.run("merge into t using (select 5 k, 7 id, 9 n) s on t.k = s.k when not matched then insert all by name");
    s.run("insert overwrite into t (k) select k from t where k > 3");
    assert_eq!(rows(), ["4|107|5", "5|108|6"]);
}

#[test]
fn anywhere_else_it_is_no_keyword() {
    let s = Session::new();
    s.run("create table t (a int default 1, b int)");
    for sql in [
        "insert into t values (1 + default, 1)",
        "insert into t select default, 1",
        "select default",
        "update t set a = default + 1",
    ] {
        assert_eq!(s.code(sql), "000904", "{sql}");
    }
}
