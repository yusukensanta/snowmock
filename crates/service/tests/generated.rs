//! `GENERATOR`, `SEQ4`, `UNIFORM`, `RANDSTR` and `NORMAL`, with the answers that
//! Snowflake gave on 2026-12-26 (docs/internals/generated-data.md).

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

fn check(statements: &[(&str, &str)]) {
    let (svc, token) = session();
    let mut wrong = Vec::new();
    for (sql, want) in statements {
        let got = answer(&svc, &token, sql);
        if got != *want {
            wrong.push(format!("{sql}\n   got  {got}\n   want {want}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

fn types(svc: &Service, token: &str, sql: &str) -> String {
    let out = svc.execute(token, sql).unwrap();
    let types: Vec<String> = out.columns.iter().map(|c| c.ty.to_string()).collect();
    types.join("|")
}

#[test]
fn generator_makes_rows_without_a_column() {
    check(&[
        (
            "select seq4() a, seq1() b, seq2() c, seq8() d from table(generator(rowcount => 3))",
            "0|0|0|0;1|1|1|1;2|2|2|2",
        ),
        (
            "select count(*) x from table(generator(rowcount => 0))",
            "0",
        ),
        (
            "select count(*) x from table(generator(rowcount => null))",
            "0",
        ),
        ("select count(*) x from table(generator())", "0"),
        (
            "select count(*) x from table(generator(timelimit => null))",
            "0",
        ),
        (
            "select count(*) x from table(generator(timelimit => null::int))",
            "0",
        ),
        (
            "select count(*) x from table(generator(timelimit => 1))",
            "SNOWMOCK-0001 GENERATOR with a TIMELIMIT and no ROWCOUNT is not supported by snowmock yet",
        ),
        (
            "select count(*) x from table(generator(rowcount => null, timelimit => 1))",
            "SNOWMOCK-0001 GENERATOR with a TIMELIMIT and no ROWCOUNT is not supported by snowmock yet",
        ),
        (
            "select count(*) x from table(generator(rowcount => 5, timelimit => 1))",
            "5",
        ),
        ("select count(*) x from table(generator(5))", "0"),
        (
            "select count(*) x from table(generator(rowcount => 2.5))",
            "2",
        ),
        (
            "select count(*) x from table(generator(rowcount => 2 + 3))",
            "5",
        ),
        ("select count(*) x from table(generator(foo => 1))", "0"),
        (
            "select count(*) x from table(generator(ROWCOUNT => 3, ROWCOUNT => 4))",
            "4",
        ),
        (
            "select count(*) x from table(generator(rowcount => 100000))",
            "100000",
        ),
        (
            "select 1 x, 'a' y from table(generator(rowcount => 2))",
            "1|a;1|a",
        ),
        (
            "select seq4() x from table(generator(rowcount => 3)) order by x desc",
            "2;1;0",
        ),
        (
            "select count(*) x from table(generator(rowcount => 3)) a, table(generator(rowcount => 4)) b",
            "12",
        ),
        (
            "select row_number() over (order by seq4()) x from table(generator(rowcount => 3))",
            "1;2;3",
        ),
        (
            "select ('2024-01-01'::date + seq4())::varchar x from table(generator(rowcount => 3))",
            "2024-01-01;2024-01-02;2024-01-03",
        ),
        (
            "select g, x.n from (select distinct g from ag) a, (select seq4() n from table(generator(rowcount => 2))) x order by 1, 2",
            "1|0;1|1;2|0;2|1;3|0;3|1",
        ),
        (
            "select count(*) x from table(generator(rowcount => -1))",
            "001046 SQL compilation error:\nInvalid value [-1] for function 'GENERATOR', parameter rowcount:  must be non-negative.",
        ),
        (
            "select count(*) x from table(generator(rowcount => '5'))",
            "001007 SQL compilation error:\ninvalid type [VARCHAR(1)] for parameter 'rowcount'",
        ),
        (
            "select * from table(generator(rowcount => 2))",
            "001080 SQL compilation error: error line 1 at position 0\nSELECT with no columns",
        ),
        (
            "select g.* from table(generator(rowcount => 2)) g",
            "001080 SQL compilation error: error line 1 at position 0\nSELECT with no columns",
        ),
        (
            "select count(*) x from table(generator(rowcount => n)), (select 1 n)",
            "000904 SQL compilation error: error line 0 at position 0\ninvalid identifier 'N'",
        ),
    ]);
}

#[test]
fn seq_counts_the_rows_of_its_place() {
    check(&[
        ("select seq4() x", "0"),
        (
            "select max(x), min(x), count(distinct x) from (select seq4() x from ag)",
            "5|0|6",
        ),
        (
            "select seq4() x, seq4() y from table(generator(rowcount => 2))",
            "0|0;1|1",
        ),
        (
            "select min(seq1()) x, max(seq1()) y, max(seq1(1)) z, min(seq1(1)) w from table(generator(rowcount => 300))",
            "0|127|127|-128",
        ),
        (
            "select max(seq2()) x, min(seq2()) y, max(seq2(1)) z, min(seq2(1)) w from table(generator(rowcount => 70000))",
            "32767|0|32767|-32768",
        ),
        (
            "select seq4() x from table(generator(rowcount => 5)) where seq4() > 2",
            "0;1",
        ),
        (
            "select sum(seq4()) x from table(generator(rowcount => 5))",
            "10",
        ),
        (
            "select seq4() + 1 x from table(generator(rowcount => 4)) limit 2",
            "1;2",
        ),
        (
            "with s as (select seq4() n from table(generator(rowcount => 2))) select a.n, b.n from s a join s b on a.n = b.n order by 1",
            "0|0;1|1",
        ),
        (
            "select seq4(2) x",
            "100050 Invalid parameter value: 2. Reason: sign must be 0 or 1",
        ),
        (
            "select seq4(0, 1) x",
            "000939 SQL compilation error: error line 1 at position 7\ntoo many arguments for function [SEQ4(0, 1)] expected 1, got 2",
        ),
        (
            "select seq4() over () x from table(generator(rowcount => 1))",
            "002060 SQL compilation error:\nInvalid function type [SEQ4] for window function.",
        ),
    ]);
    let (svc, token) = session();
    assert_eq!(
        types(
            &svc,
            &token,
            "select seq1(), seq2(), seq4(), seq8(), seq4() + 1"
        ),
        "NUMBER(3,0)|NUMBER(5,0)|NUMBER(10,0)|NUMBER(19,0)|NUMBER(11,0)"
    );
}

#[test]
fn uniform_gives_snowflakes_numbers() {
    check(&[
        (
            "select uniform(1, 10, 5) x, uniform(1, 10, 6) y, uniform(1, 10, 0) z, uniform(-5, 5, 1) w, uniform(5, 5, 1) v",
            "1|8|1|1|5",
        ),
        (
            "select uniform(1, 3, seq4()) x from table(generator(rowcount => 10))",
            "1;2;1;3;2;1;3;1;3;2",
        ),
        (
            "select uniform(1, 1000000000000, 1) x, uniform(0::number(38,0), 99999999999999999999999999999999999999, 1) y",
            "618033991220|19901953055548543208861684932880792597",
        ),
        (
            "select uniform(0::float, 1::float, 1) x, uniform(1, 2.5::float, 1) y, uniform('1', '10', 1) z",
            "Float(0.6180339887498949)|Float(1.9270509831248424)|Float(6.562305898749054)",
        ),
        (
            "select uniform(1.5, 2.5, 1)::varchar x, uniform(-1.25, 10.5, 1)::varchar y, uniform(-1.25, 10.5, 2)::varchar z",
            "2.1|6.01|1.52",
        ),
        (
            "select uniform(1, 10, '1') y, uniform(1, 10, 2.5) z, uniform(1, 10, -2.5) w, uniform(1 + 1, 10, 1) v, uniform(1, 10, null) u",
            "7|9|2|7|-",
        ),
        (
            "select uniform(1, 10, n) x from ag where g < 3 order by n",
            "7;3;9;-",
        ),
        (
            "select min(x) >= 1, max(x) <= 10, count(distinct x) from (select uniform(1, 10, random()) x from table(generator(rowcount => 1000)))",
            "T|T|10",
        ),
        (
            "select uniform(1, 10) x",
            "000938 SQL compilation error: error line 1 at position 7\nnot enough arguments for function [UNIFORM(1, 10)], expected 3, got 2",
        ),
        (
            "select uniform(10, 1, 1) x",
            "100050 Invalid parameter value: 10, 1. Reason: a must be smaller than or equal to b",
        ),
        (
            "select uniform(null, 10, 1) x",
            "100050 Invalid parameter value: NULL. Reason: a must not be NULL",
        ),
        (
            "select uniform('a', 10, 1) x",
            "100038 Numeric value 'a' is not recognized",
        ),
        (
            "select uniform(1, 10, 'a') x",
            "100038 Numeric value 'a' is not recognized",
        ),
        (
            "select uniform(n, 10, 1) x from ag",
            "001015 SQL compilation error:\nargument 1 to function UNIFORM needs to be constant, found 'AG.N'",
        ),
        (
            "select uniform(1, 10, true) x",
            "001044 SQL compilation error: error line 0 at position 0\nInvalid argument types for function 'UNIFORM': (NUMBER(1,0), NUMBER(2,0), BOOLEAN)",
        ),
    ]);
    let (svc, token) = session();
    assert_eq!(
        types(
            &svc,
            &token,
            "select uniform(1, 5, 1), uniform(1, 100, 1), uniform(1::int, 10::int, 1), uniform(1.5, 2.5, 1), uniform(1, 2.5, 1), uniform(-1.25, 10.5, 1), uniform(0.5, 10, 1), uniform(1::number(5,2), 2::number(8,3), 1), uniform(0.25, 0.75, 1), uniform(1, 2::float, 1)"
        ),
        "NUMBER(2,0)|NUMBER(3,0)|NUMBER(38,0)|NUMBER(3,1)|NUMBER(3,1)|NUMBER(4,2)|NUMBER(3,1)|NUMBER(8,3)|NUMBER(4,2)|FLOAT"
    );
}

#[test]
fn randstr_and_normal_give_snowflakes_values() {
    check(&[
        (
            "select randstr(8, column1) x from values (0), (1), (2), (3), (-1), (1000) order by column1",
            "nYxv4yJc;046Bony4;CaFHJdoX;egeN43eQ;QmNTpS3J;2kqvatCA",
        ),
        (
            "select randstr(0, 1) x, randstr(5, null) y, randstr(2.5, 1) z, randstr('3', 1) w",
            "|-|CaF|CaF",
        ),
        (
            "select randstr(n, seq4()) x from ag where g = 1 and n = 3",
            "046",
        ),
        (
            "select count(distinct uniform(1, 1000000, random() + 1)) > 90 x from table(generator(rowcount => 100))",
            "T",
        ),
        (
            "select count(distinct randstr(5, random())) x, max(length(randstr(1000, random()))) y from table(generator(rowcount => 100))",
            "100|1000",
        ),
        (
            "select randstr(-1, 1) x",
            "100050 Invalid parameter value: -1. Reason: length must not be negative",
        ),
        (
            "select randstr(null, 1) x",
            "100050 Invalid parameter value: NULL. Reason: length must not be NULL",
        ),
        (
            "select randstr(200000000, 1) x",
            "100050 Invalid parameter value: 200000000. Reason: length must be at most 134217728",
        ),
        (
            "select randstr(5) x",
            "000938 SQL compilation error: error line 1 at position 7\nnot enough arguments for function [RANDSTR(5)], expected 2, got 1",
        ),
        (
            "select randstr(true, 1) x",
            "001044 SQL compilation error: error line 0 at position 0\nInvalid argument types for function 'RANDSTR': (BOOLEAN, NUMBER(1,0))",
        ),
        (
            "select round(normal(0, 1, 1), 12) x, round(normal(5, 2, 0), 12) y, round(normal(5, 2, 2), 12) z",
            "Float(-1.143416214223)|Float(5.44994095993)|Float(3.430600823395)",
        ),
        (
            "select normal(5, -2, 1) x",
            "100050 Invalid parameter value: -2. Reason: stddev must not be negative",
        ),
        (
            "select normal(null, 1, 1) x",
            "100050 Invalid parameter value: NULL. Reason: mean must not be NULL",
        ),
        (
            "select normal(0, 1) x",
            "001044 SQL compilation error: error line 0 at position 0\nInvalid argument types for function 'NORMAL': (NUMBER(1,0), NUMBER(1,0))",
        ),
    ]);
}

/// Recorded 2026-12-26.
#[test]
fn numbers_beyond_64_bits_are_refused() {
    let (svc, token) = session();
    let refused = "100038 Numeric value '9223372036854775808' is not recognized";
    for sql in [
        "select uniform(1, 10, 9223372036854775808) x",
        "select randstr(5, 9223372036854775808) x",
        "select randstr(9223372036854775808, 1) x",
        "select normal(0, 1, 9223372036854775808) x",
    ] {
        assert_eq!(answer(&svc, &token, sql), refused, "{sql}");
    }
    let sql = "select uniform(0, 9999999999999999999, 1) x";
    assert_eq!(types(&svc, &token, sql), "NUMBER(19,0)");
}

#[test]
fn a_default_can_have_a_random_seed() {
    let (svc, token) = session();
    for (column, default) in [
        ("varchar", "randstr(5, random())"),
        ("int", "uniform(1, 10, random())"),
        ("float", "normal(0, 1, random())"),
        ("int", "uniform(1, 10, '1')"),
    ] {
        let run = |sql: &str| answer(&svc, &token, sql);
        run(&format!(
            "create or replace table e (id int, r {column} default {default})"
        ));
        assert_eq!(run("select count(*) from e"), "0", "{default}");
        assert_eq!(run("insert into e (id) values (1)"), "1", "{default}");
        assert_eq!(run("select id, r is null from e"), "1|F", "{default}");
        assert_eq!(run("update e set id = 2"), "1|0", "{default}");
    }
}

/// Snowflake's `SEQ4` counts every row there, recorded 2026-12-26.
#[test]
fn a_counter_in_a_branch_is_refused() {
    const REFUSED: &str = "SNOWMOCK-0001 a SEQ1, SEQ2, SEQ4 or SEQ8 in a branch of a conditional, an AND or an OR is not supported by snowmock yet";
    check(&[
        (
            "select case when seq4() % 2 = 0 then seq4() else -1 end x from table(generator(rowcount => 6))",
            REFUSED,
        ),
        (
            "select iff(seq4() % 2 = 0, seq4(), -1) x from table(generator(rowcount => 6))",
            REFUSED,
        ),
        (
            "select coalesce(null, seq4()) x from table(generator(rowcount => 6))",
            REFUSED,
        ),
        (
            "select case when seq4() % 2 = 0 then 'even' else 'odd' end x from table(generator(rowcount => 3))",
            "even;odd;even",
        ),
        (
            "select iff(seq4() % 2 = 0, 1, 0) x, coalesce(seq4(), 7) y from table(generator(rowcount => 3))",
            "1|0;0|1;1|2",
        ),
        (
            "select case when n % 2 = 0 then n else -1 end x from (select seq4() n from table(generator(rowcount => 4)))",
            "0;-1;2;-1",
        ),
    ]);
}

/// Recorded 2026-12-26.
#[test]
fn a_range_has_one_value_and_conditions_count_every_row() {
    let refused = "SNOWMOCK-0001 a SEQ1, SEQ2, SEQ4 or SEQ8 in a branch of a conditional, an AND or an OR is not supported by snowmock yet";
    check(&[
        (
            "select seq4() between 1 and 3 x from table(generator(rowcount => 5))",
            "F;T;T;T;F",
        ),
        (
            "select not (seq4() between 1 and 3) x from table(generator(rowcount => 5))",
            "T;F;F;F;T",
        ),
        (
            "select seq4() in (1, 3) x from table(generator(rowcount => 5))",
            "F;T;F;T;F",
        ),
        (
            "select count_if(uniform(1, 100, random()) between 41 and 60) between 19000 and 21000 x from table(generator(rowcount => 100000))",
            "T",
        ),
        // Snowflake runs these, and in the WHERE counts the rows that are left.
        (
            "select seq4() = 1 or seq4() = 3 x from table(generator(rowcount => 5))",
            refused,
        ),
        (
            "select seq4() x from table(generator(rowcount => 5)) where seq4() between 1 and 3",
            refused,
        ),
        (
            "select seq4() x from table(generator(rowcount => 5)) where seq4() > 0 and seq4() > 1",
            refused,
        ),
        (
            "select column1 x from values (seq4()), (seq4())",
            "002014 SQL compilation error:\nInvalid expression [SEQ4()] in VALUES clause",
        ),
    ]);
}

/// Recorded 2026-12-26, but for what is refused.
#[test]
fn a_later_item_reads_the_alias_of_a_counter() {
    let refused = |name: &str| {
        format!(
            "SNOWMOCK-0001 reading '{name}', an alias of a function that gives another value each time, is not supported by snowmock yet"
        )
    };
    check(&[
        (
            "select seq4() a, a + 1 b from table(generator(rowcount => 4))",
            "0|1;1|2;2|3;3|4",
        ),
        (
            "select seq4() a, a + 1 b from ag where g = 1",
            "0|1;1|2;2|3",
        ),
        (
            "select count_if(a = b) x from (select uniform(1, 1000000, seq4()) a, a b from table(generator(rowcount => 100)))",
            "100",
        ),
        // A window function would count the rows in another order, a condition other rows.
        (
            "select seq4() a, row_number() over (order by a desc) r from table(generator(rowcount => 4))",
            &refused("A"),
        ),
        (
            "select seq4() a, sum(a) over (partition by a % 2) r from ag",
            &refused("A"),
        ),
        (
            "select uniform(1, 100, seq4()) a, a + 1 c, rank() over (order by c) r from ag",
            &refused("C"),
        ),
        (
            "select uniform(1, 100, seq4()) a, rank() over (order by a) r from ag",
            &refused("A"),
        ),
        (
            "select seq4() a, max(a) over (partition by n) r from ag",
            &refused("A"),
        ),
        (
            "select seq4() a, 1 + iff(a > 1, max(n) over (), 0) r from ag",
            &refused("A"),
        ),
        (
            "select g, seq4() a, max(a) x from ag group by g",
            &refused("A"),
        ),
        (
            "select seq4() a, a + 1 c, c * 2 e, row_number() over (order by n, d) > 0 r from ag where g = 1 order by a",
            "0|1|2|T;1|2|4|T;2|3|6|T",
        ),
        ("select seq4() a, sum(a) x from ag", &refused("A")),
        (
            "select a, row_number() over (order by a desc) r from (select seq4() a from table(generator(rowcount => 4))) order by a",
            "0|4;1|3;2|2;3|1",
        ),
        (
            "select seq4() a from table(generator(rowcount => 4)) where a > 1",
            &refused("A"),
        ),
        ("select seq4() a from ag where a > 1", &refused("A")),
        (
            "select random() a, a b from table(generator(rowcount => 4))",
            &refused("A"),
        ),
        (
            "select a from (select seq4() a from table(generator(rowcount => 4))) where a > 1",
            "2;3",
        ),
    ]);
}
