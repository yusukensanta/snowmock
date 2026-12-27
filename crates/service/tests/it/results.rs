//! `LAST_QUERY_ID` and `RESULT_SCAN`, with the answers that Snowflake gave on
//! 2026-12-26 (docs/internals/query-results.md).

#![allow(clippy::unwrap_used, clippy::panic, missing_docs)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

/// A session in Los Angeles with the table `ag`.
fn session() -> (Service, String) {
    let clock = VirtualClock::starting_at(Timestamp::from_micros(0));
    let svc = Service::new(Arc::new(clock));
    let login = || {
        svc.login(
            &Credentials {
                account: Some("acme".into()),
                user: Some("alice".into()),
            },
            &RequestedContext {
                database: Some("db".into()),
                schema: Some("public".into()),
                ..RequestedContext::default()
            },
        )
        .unwrap()
        .session_token
    };
    svc.execute(&login(), "create database db").unwrap();
    let token = login();
    for sql in [
        "alter session set timezone = 'America/Los_Angeles'",
        "create table ag (g int, s varchar(1), n int, d number(3,2), b boolean, f float, dt date)",
        "insert into ag values (1,'b',2,1.50,true,1.5,'2024-01-02'),(1,'a',1,2.25,false,2.5,'2024-01-01'),(1,'a',3,null,null,null,null),(2,null,null,null,null,null,null),(3,'x',5,7.00,true,0.1,'2024-05-05'),(3,'',5,7.00,true,0.2,'2024-05-06')",
    ] {
        svc.execute(&token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error));
    }
    (svc, token)
}

/// The rows of `sql`, `;` between them and `|` between cells (`-`: NULL), with
/// JSON on one line; or the error's code and message.
fn answer(svc: &Service, token: &str, sql: &str) -> String {
    let out = match svc.execute(token, sql) {
        Ok(out) => out,
        Err(e) => return format!("{} {}", e.error.code, e.error.message),
    };
    let cell = |v: &Value| match v {
        Value::Null => "-".to_string(),
        Value::Text(t) => t.replace("\n  ", "").replace('\n', ""),
        Value::Number { unscaled, scale: 0 } => unscaled.to_string(),
        Value::Boolean(b) => if *b { "T" } else { "F" }.to_string(),
        other => format!("{other:?}"),
    };
    let row = |r: &Vec<Value>| r.iter().map(cell).collect::<Vec<_>>().join("|");
    out.rows.iter().map(row).collect::<Vec<_>>().join(";")
}

/// Each statement in one session, with its answer (`@`: any).
fn check(statements: &[(&str, &str)]) {
    let (svc, token) = session();
    let mut wrong = Vec::new();
    for (sql, want) in statements {
        let got = answer(&svc, &token, sql);
        if *want != "@" && got != *want {
            wrong.push(format!("{sql}\n   got  {got}\n   want {want}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

fn names(svc: &Service, token: &str, sql: &str) -> String {
    let out = svc.execute(token, sql).unwrap();
    let names: Vec<&str> = out.columns.iter().map(|c| c.name.as_str()).collect();
    names.join("|")
}

const LAST: &str = "select * from table(result_scan(last_query_id()))";

#[test]
fn the_result_before_is_a_table() {
    check(&[
        (
            "select g, s from ag where g < 3 order by n desc nulls last",
            "1|a;1|b;1|a;2|-",
        ),
        (LAST, "1|a;1|b;1|a;2|-"),
        (
            "select count(*) x from table(result_scan(last_query_id())) where g = 1",
            "3",
        ),
        ("select x + 1 y from table(result_scan())", "4"),
        ("select y as x from table(result_scan(-1))", "4"),
        (
            "select result_scan.x from table(result_scan(last_query_id())) where result_scan.x > 3",
            "4",
        ),
        (
            "select 1 a, 'x' b union all select 2, 'y' order by 1",
            "1|x;2|y",
        ),
        (
            "set id = last_query_id()",
            "Statement executed successfully.",
        ),
        (
            "select l.a, r.b from table(result_scan($id)) l join table(result_scan($id)) r on l.a = r.a order by 1",
            "1|x;2|y",
        ),
        (
            "with r as (select * from table(result_scan($id))) select max(b) x from r",
            "y",
        ),
        (
            "select a from table(result_scan($id)) where a in (select max(a) from table(result_scan($id)))",
            "2",
        ),
        (
            "select t.A x from table(result_scan($id)) as t order by x",
            "1;2",
        ),
        (
            "select x.a from (select 2 k) y, table(result_scan($id)) x where x.a = y.k",
            "2",
        ),
    ]);
}

#[test]
fn results_of_other_statements() {
    check(&[
        ("create table r (a int)", "Table R successfully created."),
        (
            r#"select "status" from table(result_scan(last_query_id()))"#,
            "Table R successfully created.",
        ),
        ("insert into r values (1), (2)", "2"),
        (
            r#"select "number of rows inserted" x from table(result_scan(last_query_id()))"#,
            "2",
        ),
        ("show tables", "@"),
        (
            r#"select "name", "rows" from table(result_scan(last_query_id())) order by 1"#,
            "AG|6;R|2",
        ),
        ("describe table r", "@"),
        (
            r#"select "name", "type" from table(result_scan(last_query_id()))"#,
            "A|NUMBER(38,0)",
        ),
        ("select a from r order by a", "1;2"),
        ("update r set a = a + 10", "@"),
        ("select * from table(result_scan(last_query_id(-2)))", "1;2"),
        (
            "insert into r select a + 100 from table(result_scan(last_query_id(-3)))",
            "2",
        ),
        (
            "delete from r where a in (select * from table(result_scan(last_query_id(-4))))",
            "0",
        ),
        (
            "merge into r using (select * from table(result_scan(last_query_id(-5)))) s on r.a = s.a + 10 when matched then delete",
            "2",
        ),
        ("select a from r order by a", "101;102"),
        ("select 1 a, 'x' b", "1|x"),
        (
            "create table c as select *, last_query_id() q from table(result_scan(last_query_id()))",
            "Table C successfully created.",
        ),
        ("select a, b, length(q) l from c", "1|x|36"),
        (
            "select column_name, data_type, character_maximum_length l from information_schema.columns where table_name = 'C' order by ordinal_position",
            "A|NUMBER|-;B|TEXT|1;Q|TEXT|16777216",
        ),
        // A view reads what is the last result when it is read itself.
        (
            "create view w as select last_query_id() is null x, r.* from table(result_scan()) r",
            "View W successfully created.",
        ),
        ("select 5 a, 6 b, 7 c", "5|6|7"),
        ("select * from w", "F|5|6|7"),
        // Another number of columns is refused, as for any view (recorded
        // 2026-12-27).
        ("select 5 a", "5"),
        (
            "select * from w",
            "002057 SQL compilation error:\nView definition for 'DB.PUBLIC.W' declared 4 column(s), but view query produces 2 column(s).",
        ),
        ("select 1 x where false", ""),
        (LAST, ""),
    ]);
}

#[test]
fn values_and_types_stay() {
    let (svc, token) = session();
    let all = "select 1.50::number(10,2) n, 2.5::float f, 'x'::varchar(5) s, true b, '2024-01-02'::date d, \
               '03:04:05.678'::time(3) t, '2024-01-02 03:04:05'::timestamp_ntz(3) z, \
               '2024-01-02 03:04:05'::timestamp_ltz(6) l, '2024-01-02 03:04:05 +02:00'::timestamp_tz(3) o, \
               'AB'::binary y, parse_json('{\"k\":[1,\"x\",null]}') v, array_construct(1, 'b') a, \
               object_construct('p', 1.5) j";
    let first = svc.execute(&token, all).unwrap();
    let again = svc.execute(&token, LAST).unwrap();
    assert_eq!(first.rows, again.rows);
    let types = |out: &snowmock_service::QueryOutcome| -> Vec<String> {
        out.columns
            .iter()
            .map(|c| format!("{} {}", c.name, c.ty))
            .collect()
    };
    assert_eq!(types(&first), types(&again));
    assert!(again.columns.iter().all(|c| c.nullable));
    // The value is still a VARIANT; a date in one is a text now.
    svc.execute(
        &token,
        "select '2024-01-01'::date::variant d, parse_json('{\"a\":[7]}') v",
    )
    .unwrap();
    let sql = "select typeof(d) a, v:a[0] b, typeof(v) c from table(result_scan(last_query_id()))";
    assert_eq!(answer(&svc, &token, sql), "VARCHAR|7|OBJECT");
    svc.execute(&token, "select null n, 'x' s").unwrap();
    assert_eq!(answer(&svc, &token, LAST), "-|x");
}

#[test]
fn repeated_and_quoted_names() {
    let (svc, token) = session();
    svc.execute(&token, r#"select 1 a, 2 a, 3 a, 4 "A_1", 5 "low er""#)
        .unwrap();
    assert_eq!(names(&svc, &token, LAST), "A|A_1|A_2|A_1_1|low er");
    svc.execute(&token, "select count(*), 1 + 1 from ag")
        .unwrap();
    assert_eq!(names(&svc, &token, LAST), "COUNT(*)|1 + 1");
}

#[test]
fn last_query_id_counts_the_sessions_statements() {
    let (svc, token) = session();
    let fresh = svc
        .login(
            &Credentials {
                account: Some("acme".into()),
                user: Some("alice".into()),
            },
            &RequestedContext::default(),
        )
        .unwrap()
        .session_token;
    assert_eq!(answer(&svc, &fresh, "select last_query_id()"), "-");
    let id = |sql: &str| svc.execute(&token, sql).unwrap().query_id;
    let (one, two) = (id("select 1"), id("select 2"));
    assert_eq!(
        answer(&svc, &token, "select last_query_id(-2), last_query_id(-1)"),
        format!("{one}|{two}")
    );
    // Describing a statement doesn't count.
    let last = id("select 3");
    svc.describe(&token, "select 4", &std::collections::BTreeMap::new())
        .unwrap();
    let out = svc.execute(&token, "select last_query_id() x").unwrap();
    assert_eq!(out.rows, vec![vec![Value::text(&last)]]);
    assert_eq!(out.columns[0].ty.to_string(), "VARCHAR(134217728)");
    // One that failed does.
    let failed = svc
        .execute(&token, "select * from nope")
        .unwrap_err()
        .query_id
        .unwrap();
    assert_eq!(answer(&svc, &token, "select last_query_id()"), failed);
    assert_eq!(
        answer(
            &svc,
            &token,
            &format!("select * from table(result_scan('{failed}'))")
        ),
        format!("000711 Query {failed} has no result because it failed")
    );
    // The first of the session, and none.
    let first = answer(
        &svc,
        &token,
        "select last_query_id(1) = last_query_id(1), last_query_id(0), last_query_id(null), last_query_id(999), last_query_id(-999)",
    );
    assert_eq!(first, "T|-|-|-|-");
    // Another session of the user reads the result, another user doesn't.
    let sql = format!("select * from table(result_scan('{two}'))");
    assert_eq!(answer(&svc, &fresh, &sql), "2");
    let other = svc
        .login(
            &Credentials {
                account: Some("acme".into()),
                user: Some("bob".into()),
            },
            &RequestedContext::default(),
        )
        .unwrap()
        .session_token;
    assert_eq!(
        answer(&svc, &other, &sql),
        format!("000709 Statement {two} not found")
    );
}

#[test]
fn arguments_are_constants() {
    let c = "SQL compilation error:\n";
    let mismatch = "Mismatch between number of columns produced by 'RESULT_SCAN_T' and the number of aliases specified.";
    let constant = |at: usize, found: &str| {
        format!("001015 {c}argument 1 to function {at} needs to be constant, found '{found}'")
    };
    let (svc, token) = session();
    for (sql, want) in [
        (
            "select last_query_id(1.6)",
            format!(
                "001015 {c}argument 1 to function LAST_QUERY_ID needs to be constant, found 'CAST(1.6 AS NUMBER(18,0))'"
            ),
        ),
        (
            "select last_query_id('a')",
            format!(
                "001015 {c}argument 1 to function LAST_QUERY_ID needs to be constant, found 'TO_NUMBER('a', 18, 0)'"
            ),
        ),
        (
            "select last_query_id(1, 2)",
            format!(
                "000939 {c}too many arguments for function [LAST_QUERY_ID(1, 2)] expected 1, got 2"
            ),
        ),
        (
            "select * from table(result_scan('nope'))",
            "000709 Statement nope not found".to_string(),
        ),
        (
            "select * from table(result_scan(last_query_id(0)))",
            "000709 Statement NULL not found".to_string(),
        ),
        (
            "select a from table(result_scan(getvariable('RV')))",
            constant(32, "getvariable"),
        ),
        ("select a from table(result_scan(+1))", constant(32, "+")),
        (
            "select a from table(result_scan('x'::varchar))",
            constant(35, "::"),
        ),
        (
            "select a from table(result_scan(last_query_id(-2)::varchar))",
            constant(49, "::"),
        ),
        (
            "select last_query_id(1::int)",
            format!(
                "001015 {c}argument 1 to function LAST_QUERY_ID needs to be constant, found 'CAST(1 AS NUMBER(38,0))'"
            ),
        ),
        (
            "select last_query_id(1 - 3)",
            format!(
                "001015 {c}argument 1 to function LAST_QUERY_ID needs to be constant, found '1 - 3'"
            ),
        ),
        (
            "select last_query_id(+1) = last_query_id('1')",
            "T".to_string(),
        ),
        ("select * from identifier($nope)", "@".to_string()),
        ("create table m (a int)", "@".to_string()),
        ("insert into m values (1)", "1".to_string()),
        ("select 1 a", "1".to_string()),
        (
            "merge into m t using table(result_scan(last_query_id())) on result_scan.a = t.a when matched then delete",
            "1".to_string(),
        ),
        (
            "select * from table(result_scan(null))",
            format!("001045 {c}argument needs to be a string: '1'"),
        ),
        (
            "select * from table(result_scan(lower('x')))",
            format!("001015 {c}argument 1 to function 32 needs to be constant, found 'lower'"),
        ),
        ("select 1 a, 2 b", "1|2".to_string()),
        (
            "select count(*) x from table(result_scan(last_query_id())), table(result_scan(last_query_id()))",
            format!("002027 {c}duplicate alias 'RESULT_SCAN'"),
        ),
        ("select 1 a, 2 b", "1|2".to_string()),
        (
            "select t.x from table(result_scan(last_query_id())) t(x, y)",
            format!("001087 {c}{mismatch}"),
        ),
        (
            "select result_scan('x')",
            format!("002139 {c}Unknown function RESULT_SCAN."),
        ),
    ] {
        let got = answer(&svc, &token, sql);
        assert!(
            want == "@" || got == want,
            "{sql}\n   got  {got}\n   want {want}"
        );
    }
}

#[test]
fn an_early_failure_counts_and_ids_have_one_spelling() {
    let (svc, token) = session();
    let id = svc.execute(&token, "select 1").unwrap().query_id;
    let failed = svc
        .execute(&token, "select * from identifier($nope)")
        .unwrap_err();
    assert_eq!(
        answer(&svc, &token, "select last_query_id()"),
        failed.query_id.unwrap()
    );
    for id in [id.to_uppercase(), id.replace('-', "")] {
        assert_eq!(
            answer(
                &svc,
                &token,
                &format!("select * from table(result_scan('{id}'))")
            ),
            format!("000709 Statement {id} not found")
        );
    }
}

#[test]
fn a_bind_is_an_argument() {
    let (svc, token) = session();
    let id = svc.execute(&token, "select 5 x").unwrap().query_id;
    let binds =
        std::collections::BTreeMap::from([(1, snowmock_service::Bind::new("TEXT", Some(&id)))]);
    let sql = "select x + 1 from table(result_scan(?))";
    let shape = svc.describe(&token, sql, &binds).unwrap();
    assert_eq!(
        (shape.columns.len(), shape.rows.len(), shape.bind_count),
        (1, 0, 1)
    );
    let out = svc.execute_with_binds(&token, sql, &binds).unwrap();
    assert_eq!(
        out.rows,
        vec![vec![Value::Number {
            unscaled: 6,
            scale: 0
        }]]
    );
}
