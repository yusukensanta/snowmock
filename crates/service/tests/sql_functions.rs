//! Calls of functions written in SQL: what isn't in the recordings of
//! `recorded_functions.rs`. The names of a body and of the statement around it stay
//! apart, calls work wherever an expression can be, and what snowmock can't do is
//! an error.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;

use snowmock_core::{SfError, Timestamp, Value, VirtualClock};
use snowmock_service::{Bind, Credentials, RequestedContext, Service};

struct Session(Service, String);

impl Session {
    fn new(setup: &[&str]) -> Self {
        let clock = Arc::new(VirtualClock::starting_at(Timestamp::from_micros(0)));
        let svc = Service::new(clock);
        let credentials = Credentials {
            account: None,
            user: Some("tester".into()),
        };
        let login = svc.login(&credentials, &RequestedContext::default());
        let session = Self(svc, login.unwrap().session_token);
        for sql in [
            "create database d",
            "create table t (a int, b int, c varchar)",
            "insert into t values (1, 10, 'x'), (2, 20, 'y'), (3, 30, null)",
            "create table u (a int, b int)",
            "insert into u values (1, 100), (2, 200), (2, 201)",
            "create function mx(k int) returns int as 'select max(b) from u where a = k'",
            "create function twice(k int) returns int as 'k + k'",
        ]
        .iter()
        .chain(setup)
        {
            session.rows(sql);
        }
        session
    }

    fn rows(&self, sql: &str) -> Vec<String> {
        let out = self.0.execute(&self.1, sql);
        let out = out.unwrap_or_else(|e| panic!("{sql}: {}", e.error));
        let cell = |value: &Value| match value {
            Value::Null => "-".to_string(),
            Value::Text(text) => text.clone(),
            Value::Boolean(b) => b.to_string(),
            Value::Number { unscaled, scale: 0 } => unscaled.to_string(),
            other => format!("{other:?}"),
        };
        let rows = out.rows.iter();
        rows.map(|row| row.iter().map(cell).collect::<Vec<_>>().join("|"))
            .collect()
    }

    fn fails(&self, sql: &str) -> SfError {
        match self.0.execute(&self.1, sql) {
            Ok(_) => panic!("{sql}: works"),
            Err(e) => e.error,
        }
    }

    fn check(&self, cases: &[(&str, &[&str])]) {
        for (sql, rows) in cases {
            assert_eq!(self.rows(sql), *rows, "{sql}");
        }
    }
}

#[test]
fn names_of_an_argument_are_not_those_of_the_body() {
    let s = Session::new(&[
        "create function cte(n int) returns int as 'with u as (select n as a, 5 as b) select max(b) + max(a) from u'",
        "create function star(n int) returns int as 'select max(b) from (select * from t where a = n)'",
        "create function both(n int) returns int as 'select sum(x) from (select a as x from t where a > n union all select b from u where a > n)'",
        "create function inside(n int) returns boolean as 'n in (select a from u)'",
    ]);
    s.check(&[
        (
            "select a, mx(a) from t order by a",
            &["1|100", "2|201", "3|-"],
        ),
        (
            "select u.a, u.b, mx(u.a) from u order by 1, 2",
            &["1|100|100", "2|200|201", "2|201|201"],
        ),
        (
            "select a, mx(b / 10) from t order by a",
            &["1|100", "2|201", "3|-"],
        ),
        (
            "select x.a, mx(a) from t x order by 1",
            &["1|100", "2|201", "3|-"],
        ),
        (
            "select cte(1), cte(2), (select max(b) from u)",
            &["6|7|201"],
        ),
        (
            "with u as (select 77 as b) select cte(1), mx(1), u.b from u",
            &["6|100|77"],
        ),
        (
            "select star(1), star(2), both(1), both(0)",
            &["10|20|406|507"],
        ),
        (
            "select a, inside(a) from t order by a",
            &["1|true", "2|true", "3|false"],
        ),
    ]);
}

/// A table of the body that lost a column doesn't take that of the statement.
#[test]
fn a_missing_name_of_a_body_is_not_looked_for_outside() {
    let s = Session::new(&["alter table u drop column b"]);
    assert_eq!(s.fails("select a, b, mx(1) from t").code, "000904");
    assert_eq!(s.fails("select a, b, mx(a) from t").code, "000904");
}

#[test]
fn a_body_reads_its_own_schema_also_through_a_view() {
    let s = Session::new(&[
        "create view v as select a as z, mx(a) m from t",
        "create function of_view(x int) returns int as 'select max(m) from v where z = x'",
        "create schema s2",
        "create table u (a int, b int)",
        "insert into u values (1, -1)",
        "create function mx(k int) returns int as 'select max(b) from u where a = k'",
    ]);
    s.check(&[
        ("select public.mx(1), s2.mx(1), mx(1)", &["100|-1|-1"]),
        (
            "select z, m, mx(z) from public.v order by z",
            &["1|100|-1", "2|201|-", "3|-|-"],
        ),
        ("select d.public.of_view(2)", &["201"]),
    ]);
}

#[test]
fn calls_work_in_every_clause_and_statement() {
    let s = Session::new(&[]);
    s.check(&[
        ("select twice(twice(twice(a))) from t order by 1", &["8", "16", "24"]),
        ("select a from t group by a having twice(a) > 2 order by 1", &["2", "3"]),
        ("select c, twice(sum(a)) from t group by c order by c", &["x|2", "y|4", "-|6"]),
        ("select a, (select max(twice(b)) from u where u.a = t.a) from t order by a", &["1|200", "2|402", "3|-"]),
        ("with q as (select twice(a) z from t) select twice(z) from q order by z", &["4", "8", "12"]),
        ("select a from t qualify row_number() over (partition by c order by twice(a)) = 1 order by a", &["1", "2", "3"]),
        ("select distinct twice(1) from t", &["2"]),
        ("select t.a from t join u on twice(t.a) = twice(u.a) order by 1", &["1", "2", "2"]),
        ("select * from (values (twice(1)), (twice(2))) order by 1", &["2", "4"]),
        ("update t set b = twice(b) where twice(a) = 4", &["1|0"]),
        ("delete from t where mx(a) is null", &["1"]),
        ("merge into t using u on t.a = u.a and u.b = 100 when matched then update set b = twice(u.b) \
          when not matched then insert (a, b) values (twice(u.a), 7)", &["2|1"]),
        ("insert into t (a, b) values (twice(4), 1)", &["1"]),
        ("select a, b from t order by a, b", &["1|200", "2|40", "4|7", "4|7", "8|1"]),
    ]);
}

#[test]
fn binds_and_variables_are_arguments() {
    let s = Session::new(&["set v = 4"]);
    s.check(&[("select twice($v)", &["8"])]);
    let binds = BTreeMap::from([(1, Bind::new("FIXED", Some("21")))]);
    let out =
        s.0.execute_with_binds(&s.1, "select twice(?) from t limit 1", &binds)
            .unwrap();
    assert_eq!(
        out.rows,
        [[Value::Number {
            unscaled: 42,
            scale: 0
        }]]
    );
    let described =
        s.0.describe(&s.1, "select twice(?), mx(?)", &BTreeMap::new());
    assert_eq!(described.unwrap().columns.len(), 2);
}

/// A name in `TRUNC` is a date part unless the body has such a column or parameter.
#[test]
fn a_name_in_trunc_is_what_the_body_has() {
    let s = Session::new(&[
        "create table n (x number(10,4), d int, w date)",
        "insert into n values (1.2345, 2, '2024-05-17')",
        "create function places() returns number(10,4) as 'select max(trunc(x, d)) from n'",
        "create function month_of(w date) returns date as 'trunc(w, month)'",
        "create function months() returns date as 'select max(trunc(w, month)) from n'",
        "create function next(w date, n int) returns date as 'dateadd(day, n, w)'",
    ]);
    s.check(&[
        ("select places() = 1.23", &["true"]),
        (
            "select month_of('2024-05-17')::varchar, months()::varchar",
            &["2024-05-01|2024-05-01"],
        ),
        ("select next('2024-01-01', 3)::varchar", &["2024-01-04"]),
    ]);
}

/// The type of what a call computes isn't the declared one, wherever another call
/// reads it.
#[test]
fn an_argument_has_the_type_that_another_call_gives() {
    let s = Session::new(&[
        "create function third(a int) returns int as 'a / 3'",
        "create function one(a number(4,1)) returns number(4,1) as 'a'",
        "create function same(a int) returns int as 'a'",
        "create function same(a varchar) returns varchar as 'a'",
        "create function kind(a number) returns varchar as '\\'number\\''",
        "create function kind(a varchar) returns varchar as '\\'varchar\\''",
        "create view v as select third(a) z from t",
        "create function inner_one(k int) returns varchar as 'select one(z)::varchar from (select third(k) z)'",
    ]);
    s.check(&[
        ("select one(z)::varchar from (select third(1) z)", &["0.333333"]),
        ("with q as (select third(a) z from t) select one(z)::varchar from q order by 1", &["0.333333", "0.666667", "1.000000"]),
        ("select one(z)::varchar from (select max(third(a)) z from t)", &["1.000000"]),
        ("select one(z + 1)::varchar from (select third(1) + 1 z)", &["2.333333"]),
        ("select kind(z) from (select same('x') z)", &["varchar"]),
        ("select kind(same('x')), kind(same(1))", &["varchar|number"]),
        ("select one(z)::varchar from v order by 1", &["0.333333", "0.666667", "1.000000"]),
        ("select inner_one(1)", &["0.333333"]),
        ("select third(1) as z, one(z)::varchar", &["Number { unscaled: 333333, scale: 6 }|0.333333"]),
        ("select kind(z) from (select a, same(c) z from t) where a = 1", &["varchar"]),
        ("select a from (select a, third(a) z from t) order by one(z) desc, a", &["3", "2", "1"]),
        ("select third(a)::varchar z, count(*) from t group by third(a) having one(third(a)) < 0.34", &["0.333333|1"]),
        ("with recursive r as (select third(1) z, 1 n union all select z, n + 1 from r where n < 2) select max(one(z))::varchar from r", &["0.333333"]),
    ]);
}

/// Recorded: the clauses after the SELECT list can name its items.
#[test]
fn an_alias_has_the_type_of_the_call_behind_it() {
    let s = Session::new(&[
        "create function tiny(a int) returns int as 'a / 1000'",
        "create function two(x number(10,2)) returns number(10,2) as 'x'",
    ]);
    s.check(&[
        ("select a from (select a, tiny(4 - a) z from t order by two(z) limit 1)", &["3"]),
        ("select z::varchar from (select tiny(4 - a) z from t union all select tiny(9) order by two(z) limit 1)", &["0.001000"]),
        ("select count(*) from (select tiny(4 - a) z, count(*) from t group by z having two(z) > 0)", &["3"]),
        ("select a from (select a, tiny(4 - a) z from t qualify row_number() over (order by two(z)) = 1)", &["3"]),
        ("select count(*) from (select tiny(a) z, count(*) from t group by z qualify row_number() over (partition by two(z) order by 1) = 1)", &["3"]),
        ("select count(*) from (select two(z), count(*) from (select tiny(a) z from t) group by two(z))", &["3"]),
        ("select tiny(4) as y, two(y)::varchar", &["Number { unscaled: 4000, scale: 6 }|0.004000"]),
    ]);
}

/// The engine would count a value once for each row that the condition keeps.
#[test]
fn a_distinct_in_a_body_with_columns_is_refused() {
    let s = Session::new(&[
        "create function kinds(n int) returns int as 'select count(*) from (select distinct 1 as z from u where b > n)'",
    ]);
    s.check(&[("select kinds(1), kinds(500)", &["1|0"])]);
    assert_eq!(s.fails("select a, kinds(a) from t").code, "SNOWMOCK-0001");
}

/// Each of these is one that Snowflake has or takes: only the call fails.
#[test]
fn a_function_that_only_snowmock_lacks_is_created() {
    let s = Session::new(&[
        "create function f1() returns varchar as 'current_user()'",
        "create function f2(a variant) returns varchar as 'system$typeof(a)'",
        "create function f3() returns varchar as 'snowflake.cortex.complete(\\'m\\', \\'p\\')'",
        "create function f4() returns varchar as 'select max(table_name) from snowflake.account_usage.tables'",
        "create function f5(a int) returns int as 'declare b int; begin b := a; return b; end'",
        "create function f6(a varchar) returns varchar as 'ai_complete(\\'m\\', a)'",
    ]);
    assert_eq!(s.fails("select f5(1)").code, "SNOWMOCK-0001");
    assert_eq!(
        s.fails("create function f7() returns int as 'nosuch.x.f(1)'")
            .code,
        "002141"
    );
}

#[test]
fn what_cannot_be_told_is_refused() {
    let s = Session::new(&[
        "create function two(a number, b number) returns varchar as '\\'n\\''",
        "create function two(a varchar, b varchar) returns varchar as '\\'v\\''",
        "create function py(a int) returns int language python runtime_version = '3.12' handler = 'f' as 'def f(a): return a'",
        "create function wide(a int) returns int as 'twice(twice(twice(twice(twice(twice(twice(twice(a))))))))'",
        "create sequence sq",
    ]);
    for sql in [
        "select two(1, 'x')",
        "select py(1)",
        "select wide(wide(1))",
        "select twice(random()) from t",
        "select twice(sq.nextval)",
        "select twice(distinct 1)",
    ] {
        assert_eq!(s.fails(sql).code, "SNOWMOCK-0001", "{sql}");
    }
    for body in ["1), (2", "1) from t where (1 = 1", "a +", ""] {
        let sql = format!("create function wrong(a int) returns int as '{body}'");
        assert_eq!(s.fails(&sql).code, "090203", "{body}");
    }
}

/// A function that only snowmock can't run is created, and its call fails.
#[test]
fn a_body_that_snowmock_lacks_fails_when_it_is_called() {
    let s = Session::new(&[
        "create sequence sq",
        "create function next() returns int as 'sq.nextval'",
    ]);
    assert_eq!(s.fails("select next()").code, "SNOWMOCK-0001");
}

/// The conditions and values of an `INSERT ALL` read rows that are no table of the
/// catalog (recorded 2026-12-26).
#[test]
fn an_insert_all_calls_functions() {
    let s = Session::new(&[
        "create table src(id int, amt number(10,2), nm varchar)",
        "insert into src values (1, 10.55, 'a'), (2, 20.45, 'b'), (3, null, null)",
        "create table o1(id int, v varchar)",
        "create table o2(id int, v number(10,2))",
        "create function gross(a number(10,2), r number(4,3) default 0.1) returns number(12,2) as 'round(a * (1 + r), 1)'",
        "insert all when gross(amt) > 20 then into o1 values (id, nm) \
         else into o2 values (id, gross(amt)) select * from src",
    ]);
    s.check(&[
        ("select * from o1", &["2|b"]),
        (
            "select id, v::varchar from o2 order by id",
            &["1|11.60", "3|-"],
        ),
    ]);
}

#[test]
fn a_body_names_the_part_of_a_time_slice() {
    let s = Session::new(&[
        "create function slot(x timestamp_ntz) returns timestamp_ntz as 'time_slice(x, 15, minute)'",
        "create function quarter_end(x date) returns date as 'last_day(x, quarter)'",
    ]);
    s.check(&[
        (
            "select slot('2024-05-06 07:44:59')::varchar",
            &["2024-05-06 07:30:00.000"],
        ),
        ("select quarter_end('2024-05-06')::varchar", &["2024-06-30"]),
    ]);
}

/// In a body the database and the schema are the function's, and the search path is
/// the caller's (recorded 2026-12-26).
#[test]
fn a_body_calls_context_functions() {
    let s = Session::new(&[
        "create schema home",
        "create function home.place() returns varchar as 'current_schema()'",
        "create function home.path() returns varchar as 'current_schemas()'",
        "create function home.who(x varchar) returns boolean as 'x = current_role()'",
        "create schema elsewhere",
        "create view v as select home.place() a, current_schema() b",
        "use schema public",
    ]);
    s.check(&[
        ("select home.place(), current_schema()", &["HOME|PUBLIC"]),
        ("select home.path() = current_schemas()", &["true"]),
        (
            "select home.who(current_role()), home.who('x')",
            &["true|false"],
        ),
        ("select * from elsewhere.v", &["HOME|ELSEWHERE"]),
    ]);
}
