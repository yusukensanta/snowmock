//! Context functions wherever an expression stands (#684), with the recorded
//! types and names of 2026-12-26.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{SfError, Timestamp, Value, VirtualClock};

use crate::{Credentials, QueryOutcome, RequestedContext, Service};

fn login(service: &Service, user: &str) -> String {
    let who = Credentials {
        account: None,
        user: Some(user.into()),
    };
    let requested = RequestedContext::default();
    service.login(&who, &requested).unwrap().session_token
}

fn session() -> (Service, String) {
    let clock = VirtualClock::starting_at(Timestamp::from_micros(0));
    let service = Service::new(Arc::new(clock));
    let token = login(&service, "alice");
    let s = (service, token);
    for sql in [
        "create database d",
        "use schema d.public",
        "create table c (u varchar, x varchar)",
    ] {
        run(&s, sql);
    }
    s
}

fn run((service, token): &(Service, String), sql: &str) -> QueryOutcome {
    service
        .execute(token, sql)
        .unwrap_or_else(|e| panic!("{sql}: {}", e.error))
}

/// The rows, values separated by `|` and rows by `,`.
fn rows(s: &(Service, String), sql: &str) -> String {
    let text = |v: &Value| match v {
        Value::Null => "NULL".into(),
        Value::Boolean(b) => b.to_string(),
        Value::Text(t) => t.clone(),
        Value::Number { unscaled, scale: 0 } => unscaled.to_string(),
        other => format!("{other:?}"),
    };
    let row = |r: &Vec<Value>| r.iter().map(text).collect::<Vec<_>>().join("|");
    run(s, sql)
        .rows
        .iter()
        .map(row)
        .collect::<Vec<_>>()
        .join(",")
}

fn names(s: &(Service, String), sql: &str) -> Vec<String> {
    run(s, sql).columns.iter().map(|c| c.name.clone()).collect()
}

#[test]
fn in_every_kind_of_statement() {
    let s = session();
    run(&s, "insert into c values (current_user(), 'x')");
    run(&s, "insert into c select current_user(), current_role()");
    assert_eq!(
        rows(&s, "select * from c order by x"),
        "ALICE|PUBLIC,ALICE|x"
    );
    assert_eq!(
        rows(&s, "select x from c where u = current_user() order by 1"),
        "PUBLIC,x"
    );
    assert_eq!(
        rows(&s, "select x from c where u = current_user and x = 'x'"),
        "x"
    );
    assert_eq!(rows(&s, "select upper(current_role()) || '_X'"), "PUBLIC_X");
    assert_eq!(
        rows(
            &s,
            "select case when current_role() = 'PUBLIC' then 1 else 2 end"
        ),
        "1"
    );
    assert_eq!(
        rows(
            &s,
            "with w as (select current_database() d) select * from w"
        ),
        "D"
    );
    run(
        &s,
        "create table cc as select current_user() u, current_warehouse() w",
    );
    assert_eq!(rows(&s, "select * from cc"), "ALICE|NULL");
    run(
        &s,
        "update c set x = current_role() where u = current_user()",
    );
    assert_eq!(rows(&s, "select distinct x from c"), "PUBLIC");
    run(&s, "delete from c where u <> current_user()");
    run(
        &s,
        "merge into c using (select current_user() u) n on c.u = n.u \
         when matched then update set x = current_schema() \
         when not matched then insert values (current_user(), 'new')",
    );
    assert_eq!(rows(&s, "select distinct x from c"), "PUBLIC");
    assert_eq!(
        rows(
            &s,
            "select current_role(), count(*) from c group by current_role() order by current_role()"
        ),
        "PUBLIC|2"
    );
    run(&s, "set who = (select lower(current_user()))");
    assert_eq!(rows(&s, "select $who"), "alice");
}

#[test]
fn a_view_and_a_default_read_the_session_that_runs() {
    let s = session();
    run(
        &s,
        "create view v as select u, current_role() r, current_user from c",
    );
    run(
        &s,
        "create table d (n int, who varchar default current_user())",
    );
    run(&s, "insert into c values ('a', 'b')");
    run(&s, "insert into d (n) values (1)");
    assert_eq!(rows(&s, "select * from v"), "a|PUBLIC|ALICE");
    let bob = login(&s.0, "bob");
    let other = (s.0, bob);
    run(&other, "use schema d.public");
    run(&other, "use role sysadmin");
    assert_eq!(rows(&other, "select * from v"), "a|SYSADMIN|BOB");
    run(&other, "insert into d (n) values (2)");
    run(&other, "insert into d values (3, default)");
    assert_eq!(
        rows(&other, "select * from d order by n"),
        "1|ALICE,2|BOB,3|BOB"
    );
}

/// Recorded: in a view, the database, schema and search path are the view's;
/// a default reads those of the session that writes.
#[test]
fn a_view_has_its_own_schema() {
    let s = session();
    run(&s, "create schema d.home");
    run(
        &s,
        "create view d.home.v as select current_database() db, current_schema() s, \
         current_schemas() p",
    );
    run(
        &s,
        "create table d.home.t (n int, s varchar default current_schema())",
    );
    run(&s, "create database other");
    assert_eq!(
        rows(&s, "select * from d.home.v"),
        r#"D|HOME|["D.HOME", "D.PUBLIC"]"#
    );
    assert_eq!(rows(&s, "select current_schema()"), "PUBLIC");
    run(&s, "insert into d.home.t (n) values (1)");
    assert_eq!(rows(&s, "select s from d.home.t"), "PUBLIC");
}

#[test]
fn names_types_and_what_is_left_alone() {
    let s = session();
    assert_eq!(
        names(
            &s,
            "select current_user(), current_user, upper(current_role()), \
             is_role_in_session('public'), current_role() as r from c"
        ),
        [
            "CURRENT_USER()",
            "CURRENT_USER",
            "UPPER(CURRENT_ROLE())",
            "IS_ROLE_IN_SESSION('PUBLIC')",
            "R"
        ]
    );
    run(&s, "create table q (\"CURRENT_USER\" varchar, t varchar)");
    run(&s, "insert into q values ('mine', 'current_user()')");
    assert_eq!(
        rows(
            &s,
            "select \"CURRENT_USER\", q.\"CURRENT_USER\", t, 'current_user()' from q"
        ),
        "mine|mine|current_user()|current_user()"
    );
    run(
        &s,
        "create table cc as select current_user() u, current_role() r",
    );
    run(
        &s,
        "insert into cc values ('a longer name than alice', 'x')",
    );
    let out = run(&s, "select current_role() from c");
    assert_eq!(
        format!("{:?}", out.columns[0].ty),
        "Varchar { length: 134217728 }"
    );
}

#[test]
fn roles_over_a_column() {
    let s = session();
    run(&s, "create role analyst");
    run(&s, "create role \"my role\"");
    run(&s, "grant role analyst to user alice");
    run(&s, "grant role \"my role\" to user alice");
    run(&s, "create table r (n int, name varchar)");
    run(
        &s,
        "insert into r values (1, 'analyst'), (2, 'ANALYST'), (3, '\"ANALYST\"'), \
         (4, '\"analyst\"'), (5, 'public'), (6, ' PUBLIC '), (7, null), (8, 'my role'), \
         (9, '\"my role\"'), (10, 'sysadmin')",
    );
    assert_eq!(
        rows(&s, "select is_role_in_session(name) from r order by n"),
        "true,true,true,false,true,false,NULL,false,true,false"
    );
    assert_eq!(
        rows(
            &s,
            "select n from r where is_role_in_session(name) order by n"
        ),
        "1,2,3,5,9"
    );
    assert_eq!(
        rows(&s, "select is_role_in_session(current_role())"),
        "true"
    );
}

#[test]
fn a_role_and_a_database_whose_names_need_quotes() {
    let s = session();
    run(&s, "create role \"DATA-ENG\"");
    run(&s, "use role \"DATA-ENG\"");
    assert_eq!(
        rows(
            &s,
            "select is_role_in_session('data-eng'), is_role_in_session(current_role())"
        ),
        "true|true"
    );
    run(&s, "create table r (name varchar)");
    run(&s, "insert into r values ('data-eng'), ('\"DATA-ENG\"')");
    assert_eq!(
        rows(&s, "select is_role_in_session(name) from r"),
        "true,true"
    );
    run(&s, "create database \"my_db\"");
    run(
        &s,
        "create view \"my_db\".public.v as select current_user() u, current_database() d",
    );
    assert_eq!(rows(&s, "select * from \"my_db\".public.v"), "ALICE|my_db");
}

#[test]
fn the_transaction_and_the_statement() {
    let s = session();
    run(&s, "begin");
    run(
        &s,
        "insert into c select current_transaction(), current_statement()",
    );
    assert_eq!(rows(&s, "select u = current_transaction() from c"), "true");
    assert_eq!(
        rows(&s, "select x from c"),
        "insert into c select current_transaction(), current_statement()"
    );
    run(&s, "commit");
    assert_eq!(rows(&s, "select u = last_transaction() from c"), "true");
}

#[test]
fn errors_stay_errors() {
    let (service, token) = session();
    for sql in [
        "select current_role from c",
        "select current_user(1) from c",
        "select is_role_in_session() from c",
    ] {
        let err: Result<_, SfError> = service.execute(&token, sql).map_err(|e| e.error);
        assert!(err.is_err(), "{sql}");
    }
}

/// Recorded on Snowflake 2026-12-30 (#729): only `CURRENT_USER` and the date
/// and time functions go without parentheses.
#[test]
fn a_bare_name_is_no_context_function() {
    let (service, token) = session();
    let run = |sql: &str| service.execute(&token, sql).map_err(|e| e.error.code);
    for name in [
        "current_version",
        "current_account",
        "current_role",
        "current_secondary_roles",
        "current_warehouse",
        "current_database",
        "current_schema",
        "current_session",
    ] {
        for sql in [
            format!("select {name}"),
            format!("select {name}, 1"),
            format!("select 1 where {name} = 'x'"),
            format!("set v = {name}"),
            format!("create table bare (b varchar default {name})"),
            format!("create table bare (b varchar default upper({name}))"),
            format!("create view bare_view as select {name} a"),
            format!(
                "create procedure bare(a varchar default {name}) returns varchar \
                 language sql as 'begin return a; end'"
            ),
            format!("begin return {name}; end"),
        ] {
            assert_eq!(run(&sql).err().as_deref(), Some("000904"), "{sql}");
        }
        // With parentheses, or quoted as a column of that name.
        assert!(run(&format!("select {name}()")).is_ok(), "{name}");
        let column = name.to_ascii_uppercase();
        let sql = format!("select {name} from (select 1 as \"{column}\")");
        assert!(run(&sql).is_ok(), "{sql}");
    }
    for (name, ty) in [
        ("current_user", "varchar"),
        ("current_date", "date"),
        ("current_timestamp", "timestamp_ltz"),
    ] {
        assert!(run(&format!("select {name}")).is_ok(), "{name}");
        let sql = format!("create table d_{name} (b {ty} default {name})");
        assert!(run(&sql).is_ok(), "{sql}");
    }
}
