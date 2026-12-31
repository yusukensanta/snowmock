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

/// The columns of these sources aren't known when the places of arguments are
/// looked for, so such a statement is read as before.
#[test]
fn a_place_over_a_table_function_still_answers() {
    let s = Session::new(&["create function one() returns table(m int) as 'select 5'"]);
    s.check(&[
        ("select twice($1) from table(one())", &["10"]),
        ("select twice(\"$1\") from table(one())", &["10"]),
        (
            "with c as (select * from table(one())) select twice($1) from c",
            &["10"],
        ),
    ]);
}

/// A `$n` of an argument is a column of the statement, not of the body's table
/// (#1476). Snowflake answers 11 and 21 (recorded 2026-12-30).
#[test]
fn a_place_in_an_argument_is_the_callers_column() {
    let s = Session::new(&[
        "create table r as select 1 a, 2 b",
        "create table o as select 10 x, 20 y",
        "create function plus(v int) returns int as 'select a + v from r'",
        "create function rows_of(v int) returns table(n int) as 'select a + v from r'",
    ]);
    s.check(&[
        ("select n from o, table(rows_of($1))", &["11"]),
        ("select n from o, table(rows_of($2))", &["21"]),
        // A body that reads no table takes a column anywhere.
        ("select twice($1), twice($2) from o", &["20|40"]),
    ]);
    for sql in [
        "select plus($1) from o",
        "select plus(\"$1\") from o",
        "select plus($1) from r",
    ] {
        assert_eq!(s.fails(sql).code, "002031", "{sql}");
    }
    s.rows("update o set x = twice($2)");
    s.check(&[("select x from o", &["40"])]);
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
        "create function f6(a varchar) returns varchar as 'ai_complete(\\'m\\', a)'",
    ]);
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

/// Table functions, where the recordings have nothing.
#[test]
fn table_functions_stand_wherever_a_table_can() {
    let s = Session::new(&[
        "create function of(k int) returns table (x int, y int) as 'select a, b from u where a = k'",
        "create function sum_of(a int, b int) returns table (x int) as 'select a * 10 + b'",
        "create function late(k int) returns table (x int) as 'select b as y from u where y > k'",
        "create function values_of(v array) returns table (x int) as 'select value::int from table(flatten(v))'",
        "create function highest(k int) returns int as 'select max(y) from table(of(k))'",
        "create function third(a int) returns table (z number(7,6)) as 'select a / 3'",
        "create function same(a number(4,1)) returns number(4,1) as 'a'",
    ]);
    s.check(&[
        (
            "select t.a, f.x, f.y from t, table(of(t.a)) f order by 1, 3",
            &["1|1|100", "2|2|200", "2|2|201"],
        ),
        (
            "select a, f.y from t, table(of(a)) f where f.y > 100 order by 2",
            &["2|200", "2|201"],
        ),
        (
            "select t.a, x from t, table(sum_of(t.a, t.b)) order by 1",
            &["1|20", "2|40", "3|60"],
        ),
        (
            "select t.a, f.x, g.y from t, table(sum_of(0, t.a)) f, table(of(f.x)) g order by 1, 3",
            &["1|1|100", "2|2|200", "2|2|201"],
        ),
        (
            "select g.x from table(of(1)) f, table(of(f.x + 1)) g",
            &["2", "2"],
        ),
        ("select * from table(late(200))", &["201"]),
        (
            "select * from table(values_of([3, 4])) order by 1",
            &["3", "4"],
        ),
        ("select highest(1), highest(2)", &["100|201"]),
        (
            "select same(z)::varchar from table(third(1))",
            &["0.333333"],
        ),
        (
            "with q as (select 2 k) select y from q, table(of(q.k)) order by 1",
            &["200", "201"],
        ),
        (
            "select a from t where a in (select x from table(of(2)))",
            &["2"],
        ),
        ("insert into t (a, b) select x, y from table(of(1))", &["1"]),
        ("select count(*) from t", &["4"]),
    ]);
    // An aggregate has a row for each call, which the engine can't plan beside a table.
    s.rows("create function many(k int) returns table (n int) as 'select count(*) from u where a <= k'");
    s.check(&[("select * from table(many(1))", &["1"])]);
    let error = s.fails("select t.a, n from t, table(many(t.a))");
    assert_eq!(error.code, "SNOWMOCK-0001");
}

/// Neither when the call is planned nor when its types are asked for.
#[test]
fn a_column_as_an_argument_is_not_the_one_that_the_function_declares() {
    let s = Session::new(&[
        "create function swapped(p int, q int) returns table (b int, a int) as 'select p, q'",
        "create function exact(p int, q int) returns table (p int, q int) as 'select a, b from u where a = p and b = q'",
        "create table dt (day date, month int)",
        "insert into dt values ('2024-01-31', 1)",
        "create function later(d date, n int) returns table (month date) as 'select dateadd(month, n, d)'",
        "create function counted(k int) returns table (n int) as 'select count(*) from u where a <= k'",
        "create function kinds(n int) returns table (x int) as 'select z from (select distinct a as z from u where b > n)'",
        "create function within(k int) returns table (x int) as 'select a from u where a in (select a from t where b > k)'",
    ]);
    s.check(&[
        (
            "select t.a, t.b, f.b, f.a from t, table(swapped(a, b)) f order by 1",
            &["1|10|1|10", "2|20|2|20", "3|30|3|30"],
        ),
        (
            "select f.* from (select 1 as p, 999 as q) z, table(exact(p, q)) f",
            &[],
        ),
        (
            "select f.month::varchar from dt, table(later(day, month)) f",
            &["2024-02-29"],
        ),
        // The names in these arguments are no columns of tables beside the call.
        (
            "select n from table(counted((select max(a) from t where a < 3)))",
            &["3"],
        ),
        (
            "select n from table(counted(datediff(day, '2024-05-16'::date, '2024-05-17'::date)))",
            &["1"],
        ),
        ("select x from table(kinds(150)) order by 1", &["2"]),
        ("select x from table(within(15)) order by 1", &["2", "2"]),
    ]);
    for sql in [
        "select t.a, x from t, table(kinds(t.a * 50))",
        "select t.a, x from t, table(within(t.b))",
    ] {
        assert_eq!(s.fails(sql).code, "SNOWMOCK-0001", "{sql}");
    }
}

/// A subquery without a table reads the row beside it, also outside a function.
#[test]
fn a_lateral_subquery_of_one_row_reads_the_row_beside_it() {
    let s = Session::new(&[]);
    s.check(&[
        ("select t.a, l.x from t, lateral (select t.a * 10 as x) l order by 1", &["1|10", "2|20", "3|30"]),
        ("select t.a, l.x from t join lateral (select t.a * 10 as x) l on l.x > 10 order by 1", &["2|20", "3|30"]),
        ("select l.x, m.y from t, lateral (select t.a * 10 as x) l, lateral (select l.x + t.b as y) m order by 1", &["10|20", "20|40", "30|60"]),
        ("select t.a, l.a from t, lateral (select t.a + 1 as a) l where t.b = 10", &["1|2"]),
        ("select count(*) from t, lateral (select t.a + 1 as a) l", &["3"]),
    ]);
    let left = "select t.a, l.x from t left join lateral (select t.a * 10 as x) l on l.x > 10";
    assert_eq!(s.fails(left).code, "SNOWMOCK-0001");
}

/// `ARRAY_AGG` and `OBJECT_AGG` over no rows are empty beside a `LATERAL`, and NULL in a
/// correlated scalar subquery (recorded 2026-12-26).
#[test]
fn an_empty_aggregate_is_null_only_in_a_scalar_subquery() {
    let s = Session::new(&[
        "create table e (a int, b int)",
        "insert into e values (1, 100), (1, 101)",
        "create function all_b(z int) returns array as 'array_agg(z)'",
        "create function sizes(k int) returns table (x int) as 'select n from (select array_size(all_b(b)) as n from e where a = k)'",
    ]);
    s.check(&[
        ("select t.a, x from t, table(sizes(t.a)) f order by 1", &["1|2", "2|0", "3|0"]),
        ("select t.a, array_size(q) from t, lateral (select array_agg(b) q from e where a = t.a) order by 1", &["1|2", "2|0", "3|0"]),
        ("select t.a, q::varchar from t, lateral (select object_agg(b, b) q from e where a = t.a) order by 1", &["1|{\"100\":100,\"101\":101}", "2|{}", "3|{}"]),
        ("select t.a, array_size(q) from t, lateral (select b, array_agg(b) q from e where a = t.a group by b) order by 1", &["1|1", "1|1"]),
        ("select t.a, array_size(q) from t, lateral (select array_agg(b) q from e where a = t.a having count(*) > 5) order by 1", &[]),
        ("select t.a, array_size(q) from t, lateral (select array_agg(b) q from e where a = t.a having count(*) = 0) order by 1", &["2|0", "3|0"]),
    ]);
    for value in [
        "array_agg(b)",
        "array_size(array_agg(b))",
        "array_unique_agg(b)",
        "object_agg(b, b)",
        "listagg(b)",
    ] {
        for having in ["", "having t.a = 1", "having count(*) > 1"] {
            let sql = format!(
                "select a, (select {value} from e where e.a = t.a {having}) is null from t order by 1"
            );
            s.check(&[(sql.as_str(), &["1|false", "2|true", "3|true"])]);
        }
        let sql =
            format!("select a, (select {value} from e having t.a = 1) is null from t order by 1");
        s.check(&[(sql.as_str(), &["1|false", "2|true", "3|true"])]);
    }
}

/// A table function whose query starts with a bracket and goes on behind it (#827).
#[test]
fn a_table_function_can_start_with_a_query_in_brackets() {
    let session = Session::new(&[
        "create function br(n int) returns table (x int) as '(select n) union all (select n + 1)'",
        "create function br2(n int) returns table (x int) \
         as '((select n)) union (select 1) order by 1 desc limit 1'",
        "create function alone(n int) returns table (x int) as '(select b from u where a = n)'",
        "create function nothing(n int) returns table (x int) as '(select null as x)'",
    ]);
    assert_eq!(
        session.rows("select x from table(br(1)) order by x"),
        ["1", "2"]
    );
    assert_eq!(session.rows("select x from table(br2(5))"), ["5"]);
    // One query in brackets alone is read as before.
    assert_eq!(
        session.rows("select f.x from t, table(alone(t.a)) f order by f.x"),
        ["100", "200", "201"]
    );
    assert_eq!(session.rows("select x from table(nothing(1))"), ["-"]);
    // Two queries are none, wherever that is told.
    let two = "create function two() returns table (x int) as '(select 1); (select 2)'";
    let made = session.0.execute(&session.1, two);
    let called = session.0.execute(&session.1, "select x from table(two())");
    assert!(made.is_err() || called.is_err());
}

/// An argument from another table in the `SELECT` list of a body that reads a table
/// (#827, #359). The rows are Snowflake's (recorded 2026-12-27).
#[test]
fn a_column_in_the_select_list_of_a_body_over_a_table() {
    let session = Session::new(&[
        "create table s (n int)",
        "insert into s values (1), (2), (3)",
        "create table w (a int, b int)",
        "insert into w values (1, 10), (2, 20), (2, 21)",
        "create function one(n int) returns table (x int) as 'select n + a from w'",
        "create function mix(n int) returns table (x int, y int) \
         as 'select n * 100 + b, a from w where a = n'",
    ]);
    let rows = |sql: &str| session.rows(sql).join(" ");
    for from in [
        "s, table(one(s.n)) f",
        "s, lateral (select s.n + w.a x from w) f",
    ] {
        let sql = format!("select s.n || ':' || f.x from {from} order by s.n, f.x");
        assert_eq!(rows(&sql), "1:2 1:3 1:3 2:3 2:4 2:4 3:4 3:5 3:5", "{sql}");
    }
    assert_eq!(
        rows("select s.n || ':' || f.x || ':' || f.y from s, table(mix(s.n)) f order by s.n, f.x"),
        "1:110:1 2:220:2 2:221:2"
    );
    assert_eq!(
        rows(
            "select s.n || ':' || f.x from s, \
             lateral (select s.n + w.a x from w where w.b > 10) f where f.x > 3 order by 1"
        ),
        "2:4 2:4 3:5 3:5"
    );
    // A column of the table inside goes by its own name.
    assert_eq!(
        rows(
            "select f.z || ':' || f.a from s, lateral (select s.n + 1 z, w.a from w) f \
             where s.n = 1 order by 1"
        ),
        "2:1 2:2 2:2"
    );
    // What isn't supported is refused as before.
    for sql in [
        "select 1 from s, w, lateral (select s.n + w.a c from w) f",
        "select 1 from s, lateral (select s.n + count(*) c from w) f",
    ] {
        assert_eq!(session.fails(sql).code, "SNOWMOCK-0001", "{sql}");
    }
}

/// Where `$n` can't be made a column before the functions are put in, a body
/// that would read it beside its own `FROM` is refused (#1476). It answered with
/// a column of that `FROM`: Snowflake answers 101 where this gave 2.
#[test]
fn a_place_that_a_body_would_take_is_refused() {
    let s = Session::new(&[
        "create table r as select 1 a, 2 b",
        "create function plus(v int) returns int as 'select a + v from r'",
        "create function nested(v int) returns int as 'plus(v)'",
        "create function own(v int) returns int as 'select v from (select 1 z)'",
        "create function rows_of(v int) returns table(n int) as 'select a + v from r'",
        "create function sums(v int) returns int as 'select max(a) + v from r'",
        "create function beside(v int) returns int as '(select max(a) from r) + v'",
        "create function one() returns table(m int) as 'select 5'",
    ]);
    for sql in [
        "select plus($1) from table(one())",
        "select nested($1) from table(one())",
        "select own($1) from table(one())",
        "select n from table(one()), table(rows_of($1))",
        "select plus($1) from information_schema.tables",
    ] {
        assert_eq!(s.fails(sql).code, "002031", "{sql}");
    }
    let sql = "select sums($1) from table(one())";
    assert_eq!(s.fails(sql).code, "SNOWMOCK-0001", "{sql}");
    // A body without a `FROM` around the argument still answers.
    s.check(&[
        ("select twice($1) from table(one())", &["10"]),
        ("select beside($1) from table(one())", &["6"]),
        ("select plus(100) from table(one())", &["101"]),
    ]);
    // A place that the body's table has no column for is the statement's.
    s.check(&[
        (
            "create function two() returns table(a int, b int, c int) as 'select 5, 6, 7'",
            &["Function TWO successfully created."],
        ),
        ("select n from table(two()), table(rows_of($3))", &["8"]),
    ]);
}
