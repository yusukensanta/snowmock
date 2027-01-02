//! `PIVOT` compared with recordings from a real Snowflake account (#654,
//! recorded 2026-12-26).

use std::sync::Arc;

use snowmock_core::{SfType, Timestamp, Value, VirtualClock};

use crate::{Credentials, QueryOutcome, RequestedContext, Service};

pub(crate) struct Session(Service, String);

pub(crate) fn session(setup: &[&str]) -> Session {
    let clock = VirtualClock::starting_at(Timestamp::from_micros(0));
    let service = Service::new(Arc::new(clock));
    let user = Credentials {
        account: None,
        user: Some("alice".into()),
    };
    let login = service.login(&user, &RequestedContext::default());
    let session = Session(service, login.unwrap().session_token);
    let first = [
        "create database d",
        "create schema if not exists d.s",
        "use schema d.s",
    ];
    for sql in first.iter().chain(setup) {
        session.0.execute(&session.1, sql).unwrap();
    }
    session
}

fn run(session: &Session, sql: &str) -> QueryOutcome {
    session
        .0
        .execute(&session.1, sql)
        .unwrap_or_else(|e| panic!("{sql}: {:?}", e.error))
}

fn shown(value: &Value) -> String {
    match value {
        Value::Null => "-".into(),
        Value::Boolean(b) => b.to_string(),
        Value::Text(text) => text.clone(),
        Value::Number { unscaled, scale: 0 } => unscaled.to_string(),
        Value::Number { unscaled, scale } => {
            let one = 10_i128.pow(u32::from(*scale));
            let width = usize::from(*scale);
            format!("{}.{:0width$}", unscaled / one, unscaled % one)
        }
        other => format!("{other:?}"),
    }
}

/// The names of the columns, and the rows, each as one text.
pub(crate) fn table(session: &Session, sql: &str) -> (String, Vec<String>) {
    let result = run(session, sql);
    let names: Vec<&str> = result.columns.iter().map(|c| c.name.as_str()).collect();
    let rows = result
        .rows
        .iter()
        .map(|row| row.iter().map(shown).collect::<Vec<_>>().join(" "));
    (names.join("|"), rows.collect())
}

/// The message of the error that `sql` gets.
pub(crate) fn message(session: &Session, sql: &str) -> String {
    let result = session.0.execute(&session.1, sql);
    result.unwrap_err().error.message
}

/// The type and whether it takes NULL of each column.
pub(crate) fn types(session: &Session, sql: &str) -> Vec<(SfType, bool)> {
    let result = run(session, sql);
    result.columns.iter().map(|c| (c.ty, c.nullable)).collect()
}

/// Checks the codes of the errors, and the ends of their messages.
pub(crate) fn errors(session: &Session, cases: &[(&str, &str, &str, &str)]) {
    let mut wrong = Vec::new();
    for (sql, code, state, message) in cases {
        let got = session.0.execute(&session.1, sql).map_err(|e| e.error);
        let same = got.as_ref().is_err_and(|e| {
            e.code == *code && e.sqlstate == *state && e.message.ends_with(message)
        });
        if !same {
            wrong.push(format!("{sql}: {got:?}, not {code} {message}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[track_caller]
pub(crate) fn check(session: &Session, sql: &str, names: &str, rows: &[&str]) {
    let got = table(session, sql);
    assert_eq!(got.0, names, "{sql}");
    assert_eq!(got.1, rows, "{sql}");
}

const SALES: [&str; 2] = [
    "create table s (emp int, dept varchar(10), month varchar(5), amount number(10,2), qty int)",
    "insert into s values (1,'a','JAN',10.50,1),(1,'a','JAN',1,2),(1,'a','FEB',20,3),\
     (2,'b','JAN',5,4),(2,'b',null,7,5),(3,null,'MAR',null,6)",
];

const THREE: &str = "(select emp, month, amount from s)";

#[test]
fn pivot_groups_by_the_other_columns() {
    let s = session(&SALES);
    check(
        &s,
        "select * from s pivot (sum(amount) for month in ('JAN','FEB',null)) order by 1,2,3",
        "EMP|DEPT|QTY|'JAN'|'FEB'|NULL",
        &[
            "1 a 1 10.50 - -",
            "1 a 2 1.00 - -",
            "1 a 3 - 20.00 -",
            "2 b 4 5.00 - -",
            "2 b 5 - - 7.00",
            "3 - 6 - - -",
        ],
    );
    check(
        &s,
        &format!(
            "select * from {THREE} pivot (sum(amount) as total for month in \
             ('JAN' as j, 'FEB' \"f b\", 'MAR')) as p order by 1"
        ),
        "EMP|J_TOTAL|f b_TOTAL|'MAR_TOTAL'",
        &["1 11.50 20.00 -", "2 5.00 - -", "3 - - -"],
    );
    // Without other columns there is one row, also over none.
    check(
        &s,
        "select * from (select month, amount from s where false) \
         pivot (sum(amount) for month in ('JAN'))",
        "'JAN'",
        &["-"],
    );
    check(
        &s,
        "select * from (select emp, month, amount from s where false) pivot (sum(amount) for month in ('JAN'))",
        "EMP|'JAN'",
        &[],
    );
    check(
        &s,
        "select * from (select month, amount from s) pivot (count(amount) for month in ('JAN','APR'))",
        "'JAN'|'APR'",
        &["3 0"],
    );
}

#[test]
fn pivot_names_a_value_as_snowflake_writes_it() {
    let s = session(&SALES);
    let names = |list: &str| {
        let from = "(select qty, amount from s)";
        table(
            &s,
            &format!("select * from {from} pivot (sum(amount) for qty in ({list}))"),
        )
        .0
    };
    assert_eq!(names("1, 2.0, -3, '5'"), "1|2|-3|'5'");
    assert_eq!(names(".5, 1., -1.250, 1.5e-1"), "0.5|1|-1.25|0.15");
    assert_eq!(names("1+3 as four, null"), "FOUR|NULL");
    assert_eq!(
        table(
            &s,
            "select * from (select month, amount from s) pivot (sum(amount) as \"lower\" for \
             month in ('a''b', '', ' x ', Null as n, 'Jan' as \"q\"))"
        )
        .0,
        "'a''b_lower'|'_lower'|' x _lower'|N_lower|q_lower"
    );
}

#[test]
fn pivot_has_the_recorded_types() {
    let s = session(&SALES);
    let number = |precision, scale| SfType::Number { precision, scale };
    assert_eq!(
        types(
            &s,
            &format!("select * from {THREE} pivot (sum(amount) for month in ('JAN'))")
        ),
        [(number(38, 0), true), (number(22, 2), true)]
    );
    assert_eq!(
        types(
            &s,
            "select * from (select month, amount from s) pivot (count(amount) for month in ('JAN'))"
        ),
        [(number(18, 0), false)]
    );
    assert_eq!(
        types(
            &s,
            &format!(
                "select * from {THREE} pivot (sum(amount) for month in ('JAN') \
                 default on null (1.234+1))"
            )
        ),
        [(number(38, 0), true), (number(23, 3), false)]
    );
}

#[test]
fn pivot_defaults_and_alias_columns() {
    let s = session(&SALES);
    check(
        &s,
        &format!(
            "select * from {THREE} pivot (sum(amount) for month in ('JAN','FEB') \
             default on null (0)) order by 1"
        ),
        "EMP|'JAN'|'FEB'",
        &["1 11.50 20.00", "2 5.00 0.00", "3 0.00 0.00"],
    );
    let pivot = "pivot (sum(amount) for month in ('JAN','FEB')) as p";
    check(
        &s,
        &format!("select * from {THREE} {pivot} (e, j, f) order by 1"),
        "E|J|F",
        &["1 11.50 20.00", "2 5.00 -", "3 - -"],
    );
    check(
        &s,
        &format!("select p.e, \"'JAN'\" from {THREE} {pivot} (e) order by 1"),
        "E|'JAN'",
        &["1 11.50", "2 5.00", "3 -"],
    );
}

#[test]
fn pivot_takes_part_in_the_query_around_it() {
    let mut setup = SALES.to_vec();
    setup.push("create view v as select emp, month, amount from s");
    let s = session(&setup);
    check(
        &s,
        &format!(
            "select p.\"'JAN'\", p.emp, x.dept from {THREE} pivot (sum(amount) for month in \
             ('JAN','FEB')) p join (select distinct emp, dept from s) x on p.emp = x.emp \
             where \"'JAN'\" > 1 order by p.emp"
        ),
        "'JAN'|EMP|DEPT",
        &["11.50 1 a", "5.00 2 b"],
    );
    check(
        &s,
        &format!(
            "select * from {THREE} pivot (sum(amount) for month in ('JAN')) p \
             join (select distinct emp, dept from s) x using (emp) order by emp"
        ),
        "EMP|'JAN'|DEPT",
        &["1 11.50 a", "2 5.00 b", "3 - -"],
    );
    for source in ["v", "c"] {
        check(
            &s,
            &format!(
                "with c as (select emp, month, amount from s) select * exclude (emp) from {source} pivot (sum(amount) for month in ('JAN')) \
                 order by 1",
            ),
            "'JAN'",
            &["5.00", "11.50", "-"],
        );
    }
    check(
        &s,
        "select s.emp from s pivot (sum(amount) for s.month in ('JAN')) order by 1",
        "EMP",
        &["1", "1", "1", "2", "2", "3"],
    );
    check(
        &s,
        "select count(*), sum(\"'JAN'\") from (select * from s pivot \
         (sum(amount) for month in ('JAN')))",
        "COUNT(*)|SUM(\"'JAN'\")",
        &["6 16.50"],
    );
    check(
        &s,
        "select * from (values ('a', 1)) v(k, n) pivot (sum(n) for k in ('a'))",
        "'a'",
        &["1"],
    );
    s.0.execute(
        &s.1,
        &format!(
            "create view pv as select * from {THREE} pivot (sum(amount) for month in ('JAN'))"
        ),
    )
    .unwrap();
    check(
        &s,
        "select * from pv order by 1",
        "EMP|'JAN'",
        &["1 11.50", "2 5.00", "3 -"],
    );
    check(
        &s,
        "select * from (select emp, month, amount, qty from s) \
         pivot (sum(amount) for month in ('JAN' as j)) pivot (sum(qty) for emp in (1,2)) \
         order by 1",
        "J|1|2",
        &["1.00 2 -", "5.00 - 4", "10.50 1 -", "- 3 5"],
    );
    // A column whose name has a quote is shown in quotes.
    check(
        &s,
        "select * from (select emp as \"'JAN'\", month, amount from s) \
         pivot (sum(amount) for month in ('JAN')) order by 1",
        "\"'JAN'\"|'JAN'",
        &["1 11.50", "2 5.00", "3 -"],
    );
}

#[test]
fn a_value_can_be_named_like_a_grouped_column() {
    let s = session(&[]);
    let from = "(select 1 as g, true as b, 2 as x)";
    check(
        &s,
        &format!("select * from {from} pivot (sum(x) for b in (true as g))"),
        "G|G",
        &["1 2"],
    );
    check(
        &s,
        &format!("select * from {from} pivot (sum(x) for b in (true, false))"),
        "G|TRUE|FALSE",
        &["1 2 -"],
    );
    let ambiguous = format!("select g from {from} pivot (sum(x) for b in (true as g))");
    errors(
        &s,
        &[(&ambiguous, "002028", "42601", "ambiguous column name 'G'")],
    );
}

#[test]
fn pivot_fails_as_on_snowflake() {
    let s = session(&SALES);
    let from = "select * from (select emp, month, amount from s) pivot";
    let sql = |rest: &str| format!("{from} {rest}");
    let cases = [
        (
            sql("(sum(amount) for month in ('JAN','JAN'))"),
            "001085",
            "42601",
            "The column ''JAN'' was specified multiple times for 'from'",
        ),
        (
            sql("(upper(amount) for month in ('JAN'))"),
            "001086",
            "42601",
            "'UPPER' is not a recognized aggregate function",
        ),
        (
            sql("(sum(nope) for month in ('JAN'))"),
            "000904",
            "42000",
            "invalid identifier 'NOPE'",
        ),
        (
            sql("(sum(amount) for nope in ('JAN'))"),
            "000904",
            "42000",
            "invalid identifier 'NOPE'",
        ),
        (
            sql("(sum(amount) for month in ('JAN')) p (a,b,c)"),
            "001087",
            "42601",
            "columns produced by 'P' and the number of aliases specified.",
        ),
        (
            sql("(sum(amount) for month in ('JAN') default on null (amount))"),
            "001144",
            "42601",
            "due to dependency on column AMOUNT.",
        ),
        (
            "select amount from s pivot (sum(amount) for month in ('JAN'))".to_string(),
            "000904",
            "42000",
            "invalid identifier 'AMOUNT'",
        ),
    ];
    let cases: Vec<_> = cases
        .iter()
        .map(|(sql, code, state, end)| (sql.as_str(), *code, *state, *end))
        .collect();
    errors(&s, &cases);
}

const WIDE: [&str; 2] = [
    "create table u (id int, \"a\" number(10,2), b number(10,2), c number(10,2), s varchar(3), \
     t varchar(9))",
    "insert into u values (1,1,null,3,'x','yy'),(2,null,null,null,null,null)",
];

#[test]
fn unpivot_turns_columns_into_rows() {
    let s = session(&WIDE);
    check(
        &s,
        "select * from u unpivot (v for n in (\"a\", b, c)) order by id, n desc",
        "ID|S|T|N|V",
        &["1 x yy a 1.00", "1 x yy C 3.00"],
    );
    check(
        &s,
        "select * from u unpivot include nulls (v for n in (b as \"Bee\", c as cee, \"a\" as x)) \
         order by id, n",
        "ID|S|T|N|V",
        &[
            "1 x yy Bee -",
            "1 x yy CEE 3.00",
            "1 x yy X 1.00",
            "2 - - Bee -",
            "2 - - CEE -",
            "2 - - X -",
        ],
    );
    let number = |precision, scale| SfType::Number { precision, scale };
    let varchar = |length| SfType::Varchar { length };
    assert_eq!(
        types(
            &s,
            "select n, v from u unpivot exclude nulls (v for n in (b, c))"
        ),
        [(varchar(134_217_728), true), (number(10, 2), true)]
    );
    assert_eq!(
        types(&s, "select v from u unpivot (v for n in (s, t))"),
        [(varchar(9), true)]
    );
    // Names after those of the columns are ignored.
    check(
        &s,
        "select * from u unpivot (v for n in (b, c)) x (i, aa, ss, tt, nn, vv, ww)",
        "I|AA|SS|TT|NN|VV",
        &["1 1.00 x yy C 3.00"],
    );
    check(
        &s,
        "select x.id, x.v from u unpivot (v for n in (b, c)) x join u on u.id = x.id",
        "ID|V",
        &["1 3.00"],
    );
    check(
        &s,
        "select u.id, u.v from u unpivot (v for n in (b, c))",
        "ID|V",
        &["1 3.00"],
    );
    check(
        &s,
        "select * from (select 1 as \"'q'\", 2 as a, 3 as \"b b\") unpivot (v for n in (a, \"b b\")) \
         order by n",
        "'q'|N|V",
        &["1 A 2", "1 b b 3"],
    );
}

#[test]
fn unpivot_compares_types_and_takes_any_one_type() {
    let s = session(&[
        "create table t (e time(0), f time(9), g timestamp_ntz(3), h timestamp_ntz(9))",
        "create table v (p variant, q variant, a array, b array, x binary, y binary)",
        "insert into v select parse_json('1'), parse_json('\"two\"'), array_construct(1), \
         array_construct(2), to_binary('aa'), to_binary('bb')",
    ]);
    let conflict = "conflicts with the type of other columns in the UNPIVOT list.";
    errors(
        &s,
        &[
            (
                "select * from t unpivot (v for n in (e, f))",
                "001090",
                "22000",
                conflict,
            ),
            (
                "select * from t unpivot (v for n in (g, h))",
                "001090",
                "22000",
                conflict,
            ),
            (
                "select * from (select 1 k, 2 k, 3 a) unpivot (v for n in (k, a))",
                "002028",
                "42601",
                "ambiguous column name 'K'",
            ),
        ],
    );
    // Snowflake takes a column twice, and a repeated name that isn't listed.
    check(
        &s,
        "select n, v from (select 1 a, 2 b) unpivot (v for n in (a, a))",
        "N|V",
        &["A 1", "A 1"],
    );
    check(
        &s,
        "select n, v from (select 1 k, 2 k, 3 a) unpivot (v for n in (a))",
        "N|V",
        &["A 3"],
    );
    for (list, ty) in [("p, q", SfType::Variant), ("a, b", SfType::Array)] {
        let sql = format!("select v from v unpivot (v for n in ({list}))");
        assert_eq!(types(&s, &sql), [(ty, true)], "{sql}");
        assert_eq!(table(&s, &sql).1.len(), 2, "{sql}");
    }
    let sql = "select v from v unpivot (v for n in (x, y))";
    assert_eq!(table(&s, sql).1.len(), 2);
}

#[test]
fn unpivot_fails_as_on_snowflake() {
    let s = session(&WIDE);
    let sql = |rest: &str| format!("select * from u unpivot {rest}");
    let conflict = "conflicts with the type of other columns in the UNPIVOT list.";
    let cases = [
        (
            sql("(v for s in (b, c))"),
            "002025",
            "42S21",
            "duplicate column name 'S'",
        ),
        (
            sql("(id for n in (b, c))"),
            "002025",
            "42S21",
            "duplicate column name 'ID'",
        ),
        (
            sql("(b for n in (b, c))"),
            "002025",
            "42S21",
            "duplicate column name 'B'",
        ),
        (
            sql("(v for n in (\"a\", nope))"),
            "000904",
            "42000",
            "invalid identifier 'NOPE'",
        ),
        (sql("(v for n in (\"a\", s))"), "001090", "22000", conflict),
        (sql("(v for n in (id, b))"), "001090", "22000", conflict),
        (sql("(v for n in (b + 1, c))"), "001003", "42000", "'."),
        (sql("(v for n in (u.b, c))"), "001003", "42000", "'."),
        (sql("(v for n in (b as 'Bee', c))"), "001003", "42000", "'."),
        (
            "select b from u unpivot (v for n in (b, c))".into(),
            "000904",
            "42000",
            "'B'",
        ),
    ];
    let cases: Vec<_> = cases
        .iter()
        .map(|(sql, code, state, end)| (sql.as_str(), *code, *state, *end))
        .collect();
    errors(&s, &cases);
}

#[test]
fn pivot_reads_its_values_from_the_data() {
    let s = session(&SALES);
    let from = "(select month, amount from s)";
    let pivot =
        |values: &str| format!("select * from {from} pivot (sum(amount) for month in ({values}))");
    check(
        &s,
        &pivot("any"),
        "'FEB'|'JAN'|'MAR'|NULL",
        &["20.00 16.50 - 7.00"],
    );
    check(
        &s,
        &pivot("any order by month desc nulls first"),
        "NULL|'MAR'|'JAN'|'FEB'",
        &["7.00 - 16.50 20.00"],
    );
    check(
        &s,
        &pivot("select distinct month from s where month <> 'MAR' order by month desc"),
        "'JAN'|'FEB'",
        &["16.50 20.00"],
    );
    check(
        &s,
        &pivot("select month from s"),
        "'FEB'|'JAN'|'MAR'|NULL",
        &["20.00 16.50 - 7.00"],
    );
    check(
        &s,
        &format!(
            "with c as {from}, d as (select 'JAN' m) \
                  select * from c pivot (sum(amount) as t for month in (select m from d))"
        ),
        "'JAN_T'",
        &["16.50"],
    );
    check(
        &s,
        "select * from (select emp, month, amount from s where false) \
         pivot (sum(amount) for month in (any))",
        "EMP",
        &[],
    );
    // Numbers, booleans, dates and strings with quotes are written as literals are.
    check(
        &s,
        "select * from (select column1 k, column2 a from values (-1.50, 1), (0, 2), (100, 3)) \
         pivot (sum(a) for k in (any))",
        "-1.5|0|100",
        &["1 2 3"],
    );
    check(
        &s,
        "select * from (select column1 k, column2 a from values (true, 1), (false, 2)) \
         pivot (sum(a) for k in (any))",
        "FALSE|TRUE",
        &["2 1"],
    );
    check(
        &s,
        "select * from (select column1::date k, column2 a from values ('2024-02-01', 1), \
         ('2024-01-01', 2)) pivot (sum(a) for k in (any order by k))",
        "'2024-01-01'|'2024-02-01'",
        &["2 1"],
    );
    check(
        &s,
        "select * from (select column1 k, column2 a from values ('a''b', 1), ('c\\\\d', 2), ('', 3)) \
         pivot (sum(a) for k in (any order by k))",
        "''|'a''b'|'c\\\\d'",
        &["3 1 2"],
    );
    // The values are those of each run, so a view of them breaks when there
    // are more (recorded 2026-12-27).
    s.0.execute(&s.1, &format!("create view pv as {}", pivot("any")))
        .unwrap();
    s.0.execute(&s.1, "insert into s values (4, 'd', 'APR', 9, 1)")
        .unwrap();
    let error = s.0.execute(&s.1, "select * from pv").unwrap_err().error;
    assert_eq!(error.code, "002057", "{}", error.message);
}

#[test]
fn pivot_over_data_fails_as_on_snowflake() {
    let s = session(&SALES);
    let sql = |values: &str| {
        format!(
            "select * from (select month, amount from s) pivot (sum(amount) for month in ({values}))"
        )
    };
    let cases = [
        (
            sql("select month from s order by month"),
            "001150",
            "42601",
            "'SELECT \"MONTH\" FROM s ORDER BY \"MONTH\"'",
        ),
        (
            sql("select 'a', 1"),
            "001145",
            "42601",
            "but selected 2 instead.",
        ),
        (
            sql("any order by 1"),
            "001149",
            "42601",
            "must be column name in 'order by 1'",
        ),
        (
            "select * from (select month, amount from s where false) \
             pivot (sum(amount) for month in (any))"
                .to_string(),
            "001146",
            "42601",
            "with no GROUP BY columns specified.",
        ),
    ];
    let mut cases: Vec<_> = cases
        .iter()
        .map(|(sql, code, state, end)| (sql.as_str(), *code, *state, *end))
        .collect();
    cases[0].3 = "'";
    errors(&s, &cases);
    for values in ["select parse_json('1')", "select array_construct(1)"] {
        let pivot = sql(values);
        errors(
            &s,
            &[(
                &pivot,
                "SNOWMOCK-0001",
                "0A000",
                "is not supported by snowmock yet",
            )],
        );
    }
}

/// A function written in SQL in the source, and over a column that a value made.
#[test]
fn functions_beside_any() {
    let s = session(&[
        "create table f (id int, region varchar, amt int)",
        "insert into f values (1, 'east', 10), (2, 'west', 20), (1, 'west', 5)",
        "create function dbl(x int) returns int as 'x * 2'",
    ]);
    check(
        &s,
        "select id, dbl(\"'west'\") d from (select dbl(id) id, region, amt from f) \
         pivot (sum(amt) for region in (any)) order by id",
        "ID|D",
        &["2 10", "4 40"],
    );
}

const FLAGS: [&str; 2] = [
    "create table f (emp int, month varchar(5), amount number(10,2), flag boolean)",
    "insert into f values (1,'JAN',10,true),(1,'JAN',1,false),(1,'FEB',20,null),\
     (2,'JAN',5,true),(2,null,7,false),(3,'MAR',null,null)",
];

#[test]
fn pivot_takes_listagg_and_count_if() {
    let s = session(&FLAGS);
    // Nothing to join gives an empty string, not NULL.
    check(
        &s,
        "select * from (select emp, month, amount from f where emp > 1) \
         pivot (listagg(amount) for month in ('JAN','FEB','APR')) order by 1",
        "EMP|'JAN'|'FEB'|'APR'",
        &["2 5.00  ", "3   "],
    );
    let listed = "(select month, amount from f) pivot (listagg(amount) for month in ('FEB'))";
    check(&s, &format!("select * from {listed}"), "'FEB'", &["20.00"]);
    assert_eq!(
        types(&s, &format!("select * from {listed}")),
        [(
            SfType::Varchar {
                length: 134_217_728
            },
            false
        )]
    );
    for none in ["", " default on null ('x')"] {
        let sql = format!(
            "select * from (select month, amount from f where false) \
             pivot (listagg(amount) for month in ('JAN'){none})"
        );
        check(&s, &sql, "'JAN'", &[""]);
    }
    check(
        &s,
        "select * from (select emp, month, flag from f) \
         pivot (count_if(flag) for month in ('JAN','FEB','APR')) order by 1",
        "EMP|'JAN'|'FEB'|'APR'",
        &["1 1 0 0", "2 1 0 0", "3 0 0 0"],
    );
    check(
        &s,
        "select * from (select month, flag from f where false) \
         pivot (count_if(flag) for month in ('JAN'))",
        "'JAN'",
        &["-"],
    );
    check(
        &s,
        "select * from (select month, flag from f) \
         pivot (count_if(flag) as c for month in ('APR') default on null (9))",
        "'APR_C'",
        &["0"],
    );
}

#[test]
fn pivot_refuses_the_aggregates_that_snowflake_refuses() {
    let s = session(&FLAGS);
    let pivot = |aggregate: &str| {
        format!(
            "select * from (select month, amount from f) pivot ({aggregate} for month in ('JAN'))"
        )
    };
    let any = pivot("any_value(amount)");
    errors(
        &s,
        &[(
            &any,
            "001086",
            "42601",
            "'ANY_VALUE' is not a recognized aggregate function",
        )],
    );
    // Syntax errors on Snowflake, not supported here.
    for aggregate in [
        "listagg(amount, ',')",
        "listagg(distinct amount)",
        "listagg(amount) within group (order by amount)",
        "count_if(amount > 1)",
        "sum(iff(flag, 100, 5))",
        "sum(iff(flag, amount, 0))",
    ] {
        let sql = pivot(aggregate);
        errors(
            &s,
            &[(
                &sql,
                "SNOWMOCK-0001",
                "0A000",
                "is not supported by snowmock yet",
            )],
        );
    }
}

/// Recorded on 2026-12-27 (#766). Each gives what it gives over no rows where no
/// row has the value.
#[test]
fn pivot_takes_the_other_aggregates_of_one_argument() {
    let s = session(&[
        "create table p (id int, m varchar, v number(10,2))",
        "insert into p values (1,'A',1),(1,'A',3),(1,'A',3),(1,'B',2),(2,'B',null)",
    ]);
    let pivot = |source: &str, aggregate: &str| {
        format!("select * from ({source}) pivot ({aggregate} for m in ('A','B','C')) order by id")
    };
    let numbers = "select id, m, v from p";
    for (aggregate, rows) in [
        ("approx_count_distinct(v)", ["1 2 1 0", "2 0 0 0"]),
        ("hll(v)", ["1 2 1 0", "2 0 0 0"]),
        (
            "variance_pop(v)",
            ["1 0.8888888889 0.0000000000 -", "2 - - -"],
        ),
        ("variance_samp(v)", ["1 1.3333333333 - -", "2 - - -"]),
        ("bit_and_agg(v)", ["1 1 2 -", "2 - - -"]),
        ("bit_or_agg(v)", ["1 3 2 -", "2 - - -"]),
        ("bit_xor_agg(v)", ["1 1 2 -", "2 - - -"]),
    ] {
        check(&s, &pivot(numbers, aggregate), "ID|'A'|'B'|'C'", &rows);
    }
    let number = |precision, scale| SfType::Number { precision, scale };
    for (aggregate, ty) in [
        ("approx_count_distinct(v)", number(18, 0)),
        ("hll(v)", number(18, 0)),
        ("variance_pop(v)", number(38, 10)),
        ("approx_top_k(v)", SfType::Array),
    ] {
        let got = types(&s, &pivot(numbers, aggregate));
        assert!(got[1..].iter().all(|c| c.0 == ty), "{aggregate}: {got:?}");
    }
    // The semi-structured results, as text.
    let arrays = "select id, m, array_construct(v::int) w from p where v is not null \
                  union all select id, m, null from p where v is null";
    for (source, aggregate, rows) in [
        (
            numbers,
            "approx_top_k(v)",
            ["1|[[3,2]]|[[2,1]]|[]", "2|[]|[]|[]"],
        ),
        (
            numbers,
            "array_unique_agg(v)",
            ["1|[1,3]|[2]|[]", "2|[]|[]|[]"],
        ),
        (
            arrays,
            "array_union_agg(w)",
            ["1|[1,3]|[2]|[]", "2|[]|[]|[]"],
        ),
    ] {
        let sql = format!(
            "select id, to_json(\"'A'\"), to_json(\"'B'\"), to_json(\"'C'\") from ({})",
            pivot(source, aggregate).trim_end_matches(" order by id")
        ) + " order by id";
        let result = run(&s, &sql);
        let got: Vec<String> = result
            .rows
            .iter()
            .map(|row| {
                let cells: Vec<String> = row.iter().map(shown).collect();
                cells.join("|").replace(".00", "")
            })
            .collect();
        assert_eq!(got, rows, "{aggregate}");
    }
    // `DISTINCT` of the statement's own stays refused: a syntax error there.
    errors(
        &s,
        &[
            (
                &pivot(numbers, "array_agg(distinct v)"),
                "SNOWMOCK-0001",
                "0A000",
                "is not supported by snowmock yet",
            ),
            (
                &pivot(numbers, "hash_agg(v)"),
                "SNOWMOCK-0001",
                "0A000",
                "is not supported by snowmock yet",
            ),
        ],
    );
}

/// The name that `ARRAY_UNIQUE_AGG` is written under for the engine is still
/// read as an `ARRAY_AGG` by what follows.
#[test]
fn array_unique_agg_takes_within_group() {
    let s = session(&["create table p (v int)", "insert into p values (2),(1),(2)"]);
    check(
        &s,
        "select to_json(array_unique_agg(v) within group (order by v desc)) as a from p",
        "A",
        &["[2,1]"],
    );
}

/// Recorded on 2026-12-27 (#766): the columns of values that aren't one literal,
/// and which rows they take.
#[test]
fn a_value_is_named_as_snowflake_writes_it() {
    let s = session(&[
        "create table p (k int, v int, w int)",
        "insert into p values (4,100,4),(1,1,2),(100,100,100)",
    ]);
    let pivot = |values: &str| {
        format!("select * from (select k, v, w from p) pivot (sum(w) for k in ({values}))")
    };
    for (value, name) in [
        ("1+3", "1 + 3"),
        ("2*(1+1)", "2 * (1 + 1)"),
        ("(1+2)*3", "(1 + 2) * 3"),
        ("2*3+1", "(2 * 3) + 1"),
        ("1+2+3", "(1 + 2) + 3"),
        ("1.50+1", "1.5 + 1"),
        ("1+-2", "1 + -2"),
        ("10 - (2 - 1)", "10 - (2 - 1)"),
        ("5%3", "5 % 3"),
        ("((2))", "2"),
        ("(abs(-1))", "ABS(-1)"),
        ("abs((1+2))", "ABS(1 + 2)"),
        ("coalesce(null,5)", "COALESCE(null, 5)"),
        ("coalesce(v, 0) + 1", "(COALESCE(V, 0)) + 1"),
        ("iff(true,1,2)", "IFF(TRUE, 1, 2)"),
        ("Mod(5,3)", "MOD(5, 3)"),
        ("floor(2.5)", "FLOOR(2.5)"),
        ("'1'::int", "CAST('1' AS NUMBER(38,0))"),
        ("cast(2 as number(10,2))", "CAST(2 AS NUMBER(10,2))"),
        ("v*1.50", "V * 1.5"),
        ("v - -1", "V - -1"),
        ("case when true then 1 end", "CASE(TRUE, 1, null)"),
    ] {
        assert_eq!(table(&s, &pivot(value)).0, format!("V|{name}"), "{value}");
    }
    // A column is read row by row, and the value's column is numbered where a
    // grouped one has its name.
    for (values, names, rows) in [
        ("w", "V|W", ["1 -", "100 104"]),
        ("v", "V|V_1", ["1 2", "100 100"]),
        ("(v)", "V|V_1", ["1 2", "100 100"]),
        ("k", "V|K", ["1 2", "100 104"]),
        ("1+3", "V|1 + 3", ["1 -", "100 4"]),
    ] {
        check(&s, &(pivot(values) + " order by v"), names, &rows);
    }
    let strings = "select * from (select 'a' as m, 1 as x) pivot (sum(x) for m in ('a'||''))";
    check(&s, strings, "'a' || ''", &["1"]);
    let strings =
        "select * from (select 'A' as m, 1 as x) pivot (sum(x) as t for m in (upper('a')))";
    check(&s, strings, "UPPER('a')_T", &["1"]);
    errors(
        &s,
        &[(&pivot("id"), "000904", "42000", "invalid identifier 'ID'")],
    );
    // A form whose name isn't recorded.
    for value in ["-(1+2) * 2", "1 != 2", "not true", "length(random())"] {
        let sql = pivot(value);
        errors(
            &s,
            &[(
                &sql,
                "SNOWMOCK-0001",
                "0A000",
                "is not supported by snowmock yet",
            )],
        );
    }
}

/// Brackets around a literal change neither its name nor its rows, and the
/// alias of the aggregate goes behind an expression, not into its last string.
#[test]
fn a_bracketed_literal_is_the_literal() {
    let s = session(&[
        "create table p (m varchar, x int)",
        "insert into p values ('yes', 1)",
    ]);
    let pivot = |aggregate: &str, values: &str| {
        format!("select * from p pivot ({aggregate} for m in ({values}))")
    };
    check(&s, &pivot("sum(x)", "((true))"), "TRUE", &["1"]);
    check(&s, &pivot("sum(x)", "((null))"), "NULL", &["-"]);
    check(&s, &pivot("sum(x)", "('yes')"), "'yes'", &["1"]);
    check(&s, &pivot("sum(x) as t", "('yes')"), "'yes_T'", &["1"]);
    check(
        &s,
        &pivot("sum(x) as t", "'ye'||'s'"),
        "'ye' || 's'_T",
        &["1"],
    );
}

/// Recorded on 2026-12-27 (#766): the columns of `ANY` and of a subquery over
/// floats, times, timestamps and binary values.
#[test]
fn values_of_other_types_from_the_data_are_named_as_recorded() {
    let s = session(&["alter session set timezone = 'America/Los_Angeles'"]);
    let pivot = |value: &str, values: &str, aggregate: &str| {
        run(
            &s,
            &format!("create or replace table p as select {value} as k, 1 as v"),
        );
        format!("select * from p pivot ({aggregate} for k in ({values}))")
    };
    for (value, name) in [
        ("1.5::float", "1.5"),
        ("100::float", "100.0"),
        ("-0.1::float", "-0.1"),
        ("1e7::float", "1.0E7"),
        ("9999999::float", "9999999.0"),
        ("0.001::float", "0.001"),
        ("0.0009::float", "9.0E-4"),
        ("1.23456789012345e-7::float", "1.23456789012345E-7"),
        ("1e20::float", "1.0E20"),
        ("0::float", "0.0"),
        ("'nan'::float", "NaN"),
        ("'inf'::float", "Infinity"),
        ("'-inf'::float", "-Infinity"),
        ("'01:02:03'::time", "'01:02:03.000000000'"),
        ("'23:59:59.123456789'::time", "'23:59:59.123456789'"),
        ("'01:02:03.1'::time(3)", "'01:02:03.100000000'"),
        (
            "'2024-01-02 03:04:05.123456789'::timestamp_ntz",
            "'2024-01-02 03:04:05.123456789Z'",
        ),
        (
            "'1969-12-31 23:59:59.5'::timestamp_ntz",
            "'1969-12-31 23:59:59.500000000Z'",
        ),
        (
            "'2024-07-02 03:04:05.5'::timestamp_ltz",
            "'2024-07-02 10:04:05.500000000Z'",
        ),
        (
            "'2024-01-02 03:04:05 -02:30'::timestamp_tz",
            "'2024-01-02 05:34:05.000000000Ztz=1290'",
        ),
        ("to_binary('00ff', 'hex')", "X'00FF'"),
        ("to_binary('', 'hex')", "X''"),
    ] {
        // The value takes its own row again.
        for values in ["any", "select k from p"] {
            let sql = pivot(value, values, "sum(v)");
            check(&s, &sql, name, &["1"]);
        }
    }
    for (value, name) in [
        ("'01:02:03'::time", "'01:02:03.000000000_T'"),
        ("to_binary('41', 'hex')", "X'41'_T"),
        ("1.5::float", "1.5_T"),
    ] {
        check(&s, &pivot(value, "any", "sum(v) as t"), name, &["1"]);
    }
    // In their order, `NaN` last.
    run(
        &s,
        "create or replace table p as select column1::float as k, 1 as v \
         from values ('nan'), ('inf'), ('1.5'), ('-inf'), ('-0.1')",
    );
    check(
        &s,
        "select * from p pivot (sum(v) for k in (any order by k))",
        "-Infinity|-0.1|1.5|Infinity|NaN",
        &["1 1 1 1 1"],
    );
}

/// What is put back for a value takes its own rows again, whatever the session
/// reads texts as, and values that are one in a comparison are one column.
#[test]
fn a_value_from_the_data_is_one_column_that_takes_its_rows() {
    let s = session(&[
        "alter session set time_input_format = 'HH24:MI'",
        "alter session set timestamp_input_format = 'DD/MM/YYYY HH24:MI'",
        "alter session set date_input_format = 'DD/MM/YYYY'",
    ]);
    let pivot = |rows: &str, values: &str| {
        run(&s, &format!("create or replace table p as {rows}"));
        table(
            &s,
            &format!("select * from p pivot (count(v) for k in ({values}))"),
        )
    };
    for value in [
        "time_from_parts(1, 2, 3)",
        "timestamp_ntz_from_parts(2024, 1, 2, 3, 4, 5)",
        "timestamp_ltz_from_parts(2024, 1, 2, 3, 4, 5)",
        "timestamp_tz_from_parts(2024, 1, 2, 3, 4, 5, 0, 'Asia/Tokyo')",
        "date_from_parts(2024, 1, 2)",
    ] {
        let got = pivot(&format!("select {value} as k, 1 as v"), "any");
        assert_eq!(got.1, ["1"], "{value}");
    }
    // The texts below are read as ISO again.
    run(&s, "alter session unset timestamp_input_format");
    for values in ["any", "select k from p"] {
        let nan = "select column1::float as k, 1 as v from values ('nan'), ('nan')";
        assert_eq!(pivot(nan, values), ("NaN".into(), vec!["2".into()]));
        // A subquery that isn't DISTINCT names the column by the first zero, as
        // recorded. `ANY` sees 0.0 in the engine (pivot.md).
        let first = if values == "any" { "0.0" } else { "-0.0" };
        for (rows, name, count) in [
            ("('-0')", first, "1"),
            ("('-0'), ('0'), ('0')", first, "3"),
            ("('0'), ('-0'), ('0')", "0.0", "3"),
        ] {
            let zeros = format!("select column1::float as k, 1 as v from values {rows}");
            let got = pivot(&zeros, values);
            assert_eq!(got, (name.into(), vec![count.into()]), "{values} {rows}");
        }
        let instant = "select column1::timestamp_tz as k, 1 as v from values \
             ('2024-01-01 00:00:00 +0000'), ('2024-01-01 01:00:00 +0100'), \
             ('2024-01-01 00:00:00 +0000')";
        assert_eq!(pivot(instant, values).1, ["3"], "{values}");
    }
}

/// `-0.0` and `0.0` are one value however they are compared, as recorded for
/// `CASE`, `DECODE` and `IN`; the column of a `PIVOT` takes the rows of both.
/// Snowflake's `ANY ORDER BY k` can give `NULL` there instead (pivot.md).
#[test]
fn both_zeros_of_a_float_are_one_value() {
    let s = session(&[
        "create table p (k float, v int)",
        "insert into p select column1::float, column2 from values ('0', 1), ('-0', 2)",
        "create table negative (k float, v int)",
        "insert into negative select '-0'::float, 4",
    ]);
    for values in [
        "0",
        "0::float",
        "'-0'::float",
        "any",
        "select k from p",
        "select '-0'::float",
    ] {
        for (source, sum) in [("p", "3"), ("negative", "4")] {
            let sql = format!("select * from {source} pivot (sum(v) for k in ({values}))");
            // A subquery over `p` gives nothing for the row of `negative` but its zero.
            assert_eq!(table(&s, &sql).1, [sum], "{sql}");
        }
    }
    // A value that is a column, `-0.0` in one row.
    run(&s, "create table c (k float, z float, v int)");
    run(
        &s,
        "insert into c select column1::float, column2::float, column3 \
         from values ('0', '-0', 1), ('-0', '0', 2)",
    );
    check(
        &s,
        "select * from (select k, z, v from c) pivot (sum(v) for k in (z))",
        "Z|Z_1",
        &["Float(0.0) 3"],
    );
    // A simple `CASE` compares so too.
    for (condition, sum) in [
        ("case k when 0 then v end", "3"),
        ("case k when 0::float then v end", "3"),
        ("case k when '-0'::float then v end", "3"),
        ("case 0::float when k then v end", "3"),
        ("case k when z then v end", "3"),
        ("decode(k, 0::float, v)", "3"),
        // A string beside a `FLOAT` is one.
        ("case k when '-0' then v end", "3"),
        ("case '-0' when k then v end", "3"),
    ] {
        let sql = format!("select sum({condition})::int from c");
        assert_eq!(table(&s, &sql).1, [sum], "{condition}");
    }
    // What can't be compared is refused as before.
    let sql = "select case k when current_date then 1 end from c".to_string();
    let refused = s.0.execute(&s.1, &sql).map(|_| ()).unwrap_err().error;
    let same = "select case when k = current_date then 1 end from c";
    let compared = s.0.execute(&s.1, same).map(|_| ()).unwrap_err().error;
    assert_eq!(refused.code, compared.code, "{refused}");
}

/// Recorded on 2026-12-27 (#766): the values come in the order of their first
/// row, when the source is sorted so.
#[test]
fn any_is_ordered_by_another_column() {
    let s = session(&[
        "create table p (k varchar, o int, t int, v int)",
        "insert into p values ('d', 1, 1, 1), ('b', null, 1, 1), ('c', 3, 1, 1), \
         ('a', 2, 1, 1), ('e', 9, 1, 1), ('e', null, 1, 1)",
    ]);
    for (order, names) in [
        ("o", "'d'|'a'|'c'|'e'|'b'"),
        ("o desc", "'b'|'e'|'c'|'a'|'d'"),
        ("o nulls first", "'b'|'e'|'d'|'a'|'c'"),
        ("o desc nulls last", "'e'|'c'|'a'|'d'|'b'"),
        ("t, o desc", "'b'|'e'|'c'|'a'|'d'"),
        ("o, k", "'d'|'a'|'c'|'e'|'b'"),
        ("v, k desc", "'e'|'d'|'c'|'b'|'a'"),
    ] {
        let sql = format!("select * from p pivot (sum(v) for k in (any order by {order}))");
        assert_eq!(table(&s, &sql).0, format!("O|T|{names}"), "{order}");
    }
    let sql = "select * from p pivot (sum(v) for k in (any order by nope))".to_string();
    errors(
        &s,
        &[(&sql, "000904", "42000", "invalid identifier 'NOPE'")],
    );
}

/// A written `DISTINCT` is what `ARRAY_UNIQUE_AGG` does anyway (recorded 2027-01-01,
/// #1716).
#[test]
fn array_unique_agg_takes_a_written_distinct() {
    let s = session(&[
        "create table p (v int)",
        "insert into p values (2),(1),(null),(2)",
    ]);
    check(
        &s,
        "select array_size(array_unique_agg(distinct v)) as a from p",
        "A",
        &["2"],
    );
    check(
        &s,
        "select array_size(array_unique_agg(distinct v) over ()) as a from p limit 1",
        "A",
        &["2"],
    );
}

/// Where Snowflake takes no written `DISTINCT`, the call stays as it was (recorded
/// 2027-01-01, #1716).
#[test]
fn array_unique_agg_with_distinct_in_a_place_that_takes_none() {
    let s = session(&[
        "create table p (v int, g varchar)",
        "insert into p values (1,'a'),(2,'a'),(2,'b')",
    ]);
    for sql in [
        "select * from p pivot (array_unique_agg(distinct v) for g in ('a', 'b'))",
        "select array_unique_agg(distinct v) over (order by v) from p",
        "select array_unique_agg(distinct v) over (partition by g order by v) from p",
        "select array_unique_agg(distinct v) within group (order by v desc) from p",
    ] {
        assert!(s.0.execute(&s.1, sql).is_err(), "{sql}");
    }
    check(
        &s,
        "select array_size(array_unique_agg(v)) + array_size(array_unique_agg(distinct v)) \
         as a from p",
        "A",
        &["4"],
    );
}
