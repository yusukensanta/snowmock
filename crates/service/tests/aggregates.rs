//! `LISTAGG`, `COUNT_IF`, `MAX_BY` and the like, with the answers that Snowflake
//! gave on 2026-12-26 (docs/internals/aggregates.md).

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

#[test]
fn listagg_joins_the_texts_of_a_group() {
    check(&[
        (
            "select g, listagg(s, ',') within group (order by s, n) x from ag group by g order by g",
            "1|a,a,b;2|;3|,x",
        ),
        (
            "select listagg(s) within group (order by g, n) x from ag",
            "abax",
        ),
        (
            "select listagg(distinct s, '|') within group (order by s) x from ag",
            "|a|b|x",
        ),
        (
            "select listagg(distinct s, '|') within group (order by n) x from ag",
            "002024 SQL compilation error:\n[N] is not a valid order by expression",
        ),
        (
            "select listagg(distinct s, ',') within group (order by upper(s)) x from ag",
            ",a,b,x",
        ),
        (
            "select listagg(distinct upper(s), ',') within group (order by upper(s) desc) x from ag",
            "X,B,A,",
        ),
        (
            "select listagg(distinct s, ',') within group (order by s, n) x from ag",
            "002024 SQL compilation error:\n[N] is not a valid order by expression",
        ),
        (
            "select listagg(distinct n, ',') within group (order by n desc) x from ag",
            "5,3,2,1",
        ),
        (
            "select listagg(n, ',') within group (order by n desc) x, listagg(d, ',') within group (order by d) y, listagg(b, ',') within group (order by n) z, listagg(f, ',') within group (order by f) w, listagg(dt, ',') within group (order by dt) v from ag",
            "5,5,3,2,1|1.50,2.25,7.00,7.00|false,true,true,true|0.1,0.2,1.5,2.5|2024-01-01,2024-01-02,2024-05-05,2024-05-06",
        ),
        (
            "select listagg(s, ',') x, listagg(s, null) y from ag where false",
            "|",
        ),
        (
            "select listagg(s, null) within group (order by s) y from ag",
            "aabx",
        ),
        (
            "select listagg(s, 1) within group (order by s) y from ag",
            "1a1a1b1x",
        ),
        (
            "select listagg(s, ',' || '-') within group (order by s) x from ag",
            ",-a,-a,-b,-x",
        ),
        ("select listagg(null, ',') x", ""),
        ("select listagg(parse_json('\"a\"'), ',') x", "a"),
        (
            "select listagg(s, ', ') within group (order by s nulls first, n desc) x from ag",
            ", a, a, b, x",
        ),
        (
            "select listagg(s, ',') within group (order by n) x, listagg(s, ',') within group (order by n desc) y from ag where g = 1",
            "a,b,a|a,b,a",
        ),
        (
            "select g, listagg(s, ',') within group (order by s, n) x from ag group by rollup(g) order by g",
            "1|a,a,b;2|;3|,x;-|,a,a,b,x",
        ),
        (
            "select listagg(s, ',') || '!' x, upper(listagg(s, ',') within group (order by s)) y from ag where g = 1 having listagg(s) <> ''",
            "b,a,a!|A,A,B",
        ),
        (
            "select listagg('2024-01-01 01:02:03.4567'::timestamp_ntz, ',') x, listagg('01:02:03.4'::time, ',') y, listagg('2024-01-01 01:02:03 +0100'::timestamp_tz) z, listagg('2024-01-01 01:02:03'::timestamp_ltz) w",
            "2024-01-01 01:02:03.456|01:02:03|2024-01-01 01:02:03.000 +0100|2024-01-01 01:02:03.000 -0800",
        ),
    ]);
}

#[test]
fn listagg_in_a_window_and_its_errors() {
    check(&[
        (
            "select g, n, listagg(s, ',') within group (order by n) over (partition by g) x from ag where g < 3 order by g, n",
            "1|1|a,b,a;1|2|a,b,a;1|3|a,b,a;2|-|",
        ),
        (
            "select g, n, listagg(distinct s, ',') within group (order by s) over (partition by g) x from ag order by g, n",
            "1|1|a,b;1|2|a,b;1|3|a,b;2|-|;3|5|,x;3|5|,x",
        ),
        (
            "select g, n, listagg(s, ',') within group (order by n) over (partition by g order by n rows between unbounded preceding and unbounded following) x from ag where g = 1 order by g, n",
            "1|1|a,b,a;1|2|a,b,a;1|3|a,b,a",
        ),
        (
            "select g, n, listagg(s, ',') over (partition by g order by n) x from ag",
            "002303 SQL compilation error: error line 1 at position 13\nCumulative window frame unsupported for function LISTAGG",
        ),
        (
            "select listagg(s, g) within group (order by s) y from ag",
            "001015 SQL compilation error:\nargument 2 to function LISTAGG needs to be constant, found 'AG.G'",
        ),
        (
            "select listagg() from ag",
            "000938 SQL compilation error: error line 1 at position 7\nnot enough arguments for function [LISTAGG()], expected 1, got 0",
        ),
        (
            "select listagg(s, ',', 1) from ag",
            "000939 SQL compilation error: error line 1 at position 7\ntoo many arguments for function [LISTAGG(s, ',', 1)] expected 2, got 3",
        ),
        (
            "select listagg(x'00FF', ',') x",
            "001044 SQL compilation error: error line 0 at position 0\nInvalid argument types for function 'LISTAGG': (BINARY(2), VARCHAR(1))",
        ),
        (
            "select listagg([1], ',') x",
            "001044 SQL compilation error: error line 0 at position 0\nInvalid argument types for function 'LISTAGG': (ARRAY, VARCHAR(1))",
        ),
    ]);
}

#[test]
fn count_if_is_a_sum() {
    check(&[
        (
            "select g, count_if(n > 1) x, count_if(b) y from ag group by g order by g",
            "1|2|1;2|0|0;3|2|2",
        ),
        (
            "select count_if(n > 1) + 1 x, coalesce(count_if(b), 7) y, count_if(b) z from ag where false",
            "-|7|-",
        ),
        (
            "select count_if(n > 100) x, count_if(null) y from ag",
            "0|0",
        ),
        (
            "select g, n, count_if(b) over (partition by g) x, count_if(b) over (partition by g order by n) y from ag order by g, n",
            "1|1|1|0;1|2|1|1;1|3|1|1;2|-|0|0;3|5|2|2;3|5|2|2",
        ),
        (
            "select g, count_if(b) x from ag group by rollup(g) order by g",
            "1|1;2|0;3|2;-|3",
        ),
        (
            "select count_if(1) x",
            "001044 SQL compilation error: error line 0 at position 0\nInvalid argument types for function 'IFF': (NUMBER(1,0), NUMBER(1,0), NUMBER(1,0))",
        ),
        (
            "select count_if('true') x",
            "001044 SQL compilation error: error line 0 at position 0\nInvalid argument types for function 'IFF': (VARCHAR(4), NUMBER(1,0), NUMBER(1,0))",
        ),
        (
            "select count_if(parse_json('true')) x",
            "001044 SQL compilation error: error line 0 at position 0\nInvalid argument types for function 'IFF': (VARIANT, NUMBER(1,0), NUMBER(1,0))",
        ),
        (
            "select count_if(distinct b) x from ag",
            "001014 SQL compilation error:\ninvalid use of 'distinct' for function 'COUNT_IF(DISTINCT B)'",
        ),
        (
            "select count_if(true, true) x",
            "000939 SQL compilation error: error line 1 at position 7\ntoo many arguments for function [COUNT_IF(true, true)] expected 1, got 2",
        ),
    ]);
}

#[test]
fn boolean_aggregates() {
    check(&[
        (
            "select g, booland_agg(b) x, boolor_agg(b) y, boolxor_agg(b) z from ag group by g order by g",
            "1|F|T|T;2|-|-|-;3|T|T|F",
        ),
        (
            "select booland_agg(b) x, boolor_agg(b) y, boolxor_agg(b) z from ag where false",
            "-|-|-",
        ),
        (
            "select booland_agg(n) x, boolor_agg(n - 1) y from ag",
            "T|T",
        ),
        (
            "select booland_agg('true') x, booland_agg(null) y, booland_agg(parse_json('true')) z",
            "T|-|T",
        ),
        (
            "select booland_agg(1) x, boolor_agg(0) y, boolxor_agg(column1) z from values (true), (true), (true)",
            "T|F|F",
        ),
        (
            "select boolxor_agg(column1) z from values (true), (null), (false)",
            "T",
        ),
        (
            "select booland_agg('a') x",
            "100037 Boolean value 'a' is not recognized",
        ),
        (
            "select boolxor_agg(f) z from ag",
            "001007 SQL compilation error:\ninvalid type [TO_BOOLEAN(AG.F)] for parameter 'TO_BOOLEAN'",
        ),
        (
            "select g, n, booland_agg(b) over (partition by g) x, boolxor_agg(b) over (partition by g) y from ag order by g, n",
            "1|1|F|T;1|2|F|T;1|3|F|T;2|-|-|-;3|5|T|F;3|5|T|F",
        ),
        (
            "select booland_agg(b) over (order by n rows between 1 preceding and current row) y from ag",
            "002303 SQL compilation error: error line 1 at position 7\nSliding window frame unsupported for function BOOLAND_AGG",
        ),
        (
            "select boolxor_agg(distinct b) x from ag",
            "001014 SQL compilation error:\ninvalid use of 'distinct' for function 'BOOLXOR_AGG(DISTINCT B)'",
        ),
    ]);
}

#[test]
fn max_by_and_min_by_take_a_value_of_the_best_row() {
    check(&[
        (
            "select g, max_by(s, n) x, min_by(s, n) y from ag where g < 3 group by g order by g",
            "1|a|a;2|-|-",
        ),
        (
            "select max_by(s, d) x, max_by(dt, f)::varchar y, min_by(b, dt) z, max_by(n, s) w from ag",
            "x|2024-01-01|F|5",
        ),
        (
            "select max_by(n, n, 2) x, min_by(n, n, 3) y, max_by(n, n, 100) z from ag where g = 1",
            "[3,2]|[1,2,3]|[3,2,1]",
        ),
        (
            "select max_by(column1, column2) x, min_by(column1, column2) y from values (null, 5), (1, 3), (2, null)",
            "-|1",
        ),
        (
            "select max_by(column1, column2, 3) x, min_by(column1, column2, 3) y from values (null, 5), (1, 3), (2, null)",
            "[undefined,1]|[1,undefined]",
        ),
        (
            "select max_by(column1, column2) x, min_by(column1, column2) y, max_by(column1, column2, 2) z from values ('a', 1), ('b', 1), ('c', 1)",
            "a|a|[\"a\",\"b\"]",
        ),
        (
            "select max_by(s, n) x, max_by(s, n, 2) y from ag where false",
            "-|-",
        ),
        (
            "select max_by(parse_json(column1), column2) x, max_by(column2, parse_json(column1)) y from values ('1', 5), ('\"a\"', 3)",
            "1|3",
        ),
        (
            "select max_by([1], 1) x, max_by(1, [1]) y, max_by(1, {'a':1}) z, max_by(s, null) w from ag",
            "[1]|1|1|-",
        ),
        (
            "select g, n, max_by(s, n) over (partition by g) x from ag where g < 3 order by g, n",
            "1|1|a;1|2|a;1|3|a;2|-|-",
        ),
        (
            "select max_by(distinct s, n) x, max_by(s, n, '2') y from ag",
            "x|[\"x\",\"\"]",
        ),
        (
            "select max_by(s, n, 0) x from ag",
            "001046 SQL compilation error:\nInvalid value [0] for function 'MAX_BY', parameter 3: N (last argument) must be a positive number",
        ),
        (
            "select max_by(s, n, -1) x from ag",
            "001046 SQL compilation error:\nInvalid value [-1] for function 'MAX_BY', parameter 3: N (last argument) must be a positive number",
        ),
        (
            "select max_by(s, n, 1001) x from ag",
            "001046 SQL compilation error:\nInvalid value [1001] for function 'MAX_BY', parameter 3: N (last argument) cannot be larger than 1000",
        ),
        (
            "select max_by(s, n, null) x from ag",
            "001046 SQL compilation error:\nInvalid value [null] for function 'MAX_BY', parameter 3: N (last argument) must be non-null",
        ),
        (
            "select max_by(s, n, g) x from ag",
            "001015 SQL compilation error:\nargument 3 to function MAX_BY needs to be constant, found 'AG.G'",
        ),
        (
            "select max_by(s) x from ag",
            "000938 SQL compilation error: error line 1 at position 7\nnot enough arguments for function [MAX_BY(s)], expected 2, got 1",
        ),
        (
            "select max_by(s, n) over (order by n rows between current row and unbounded following) x from ag",
            "002303 SQL compilation error: error line 1 at position 7\nCumulative window frame unsupported for function MAX_BY",
        ),
    ]);
}

#[test]
fn mode_is_the_most_frequent_value() {
    check(&[
        (
            "select mode(s) x, mode(n) y, mode(d)::varchar z from ag",
            "a|5|7.00",
        ),
        (
            "select g, mode(s) x from ag group by g order by g",
            "1|a;2|-;3|x",
        ),
        ("select mode(s) x, mode(null) y from ag where false", "-|-"),
        ("select mode(column1) x from values (3), (1), (2)", "3"),
        (
            "select mode(column1) x from values (3), (1), (1), (3), (2)",
            "3",
        ),
        (
            "select mode(column1) x from values (null), (null), (1)",
            "1",
        ),
        (
            "select mode(parse_json(column1)) x from values ('1'), ('1.0'), ('2')",
            "1",
        ),
        (
            "select mode(true) x, mode('2024-01-01'::date)::varchar y",
            "T|2024-01-01",
        ),
        (
            "select mode([1]) x",
            "002016 SQL compilation error:\nFunction MODE does not support ARRAY argument type",
        ),
        (
            "select mode(s, n) x from ag",
            "000939 SQL compilation error: error line 1 at position 7\ntoo many arguments for function [MODE(s, n)] expected 1, got 2",
        ),
        (
            "select g, n, mode(s) over (partition by g) x from ag where g < 3 order by g, n",
            "1|1|a;1|2|a;1|3|a;2|-|-",
        ),
        (
            "select g, n, mode(s) over (partition by g order by n rows between unbounded preceding and unbounded following) x from ag where g < 3 order by g, n",
            "1|1|a;1|2|a;1|3|a;2|-|-",
        ),
    ]);
}

#[test]
fn percentile_disc_is_a_value_that_is_there() {
    const NO_KEY: &str = "002074 SQL compilation error:\nFunction PERCENTILE_DISC requires a WITHIN GROUP clause containing a single order by element.";
    check(&[
        (
            "select g, percentile_disc(0.5) within group (order by n) x, percentile_disc(0.5) within group (order by n desc) y from ag group by g order by g",
            "1|2|2;2|-|-;3|5|5",
        ),
        (
            "select (percentile_disc(0) within group (order by d))::varchar x, (percentile_disc(1) within group (order by d))::varchar y, percentile_disc(0.25) within group (order by f) z from ag",
            "1.50|7.00|Float(0.1)",
        ),
        (
            "select percentile_disc(0.5) within group (order by column1) x, percentile_disc(0.51) within group (order by column1) y, percentile_disc(0.75) within group (order by column1) z from values (1), (2), (3), (4)",
            "2|3|3",
        ),
        (
            "select percentile_disc(0.5) within group (order by n) x from ag where false",
            "-",
        ),
        (
            "select percentile_disc(0.5) within group (order by n nulls first) x from ag",
            "3",
        ),
        (
            "select g, n, percentile_disc(0.5) within group (order by n) over (partition by g) x from ag where g < 3 order by g, n",
            "1|1|2;1|2|2;1|3|2;2|-|-",
        ),
        (
            "select percentile_disc(1) within group (order by '7') x, percentile_disc(0.5) within group (order by parse_json('1')) y",
            "7|1",
        ),
        (
            "select percentile_disc(0.5) within group (order by s) x from ag",
            "100038 Numeric value 'b' is not recognized",
        ),
        (
            "select percentile_disc(0.5) within group (order by dt) x from ag",
            "001010 SQL compilation error:\nincompatible types: [DATE] and [NUMBER(9,0)]",
        ),
        (
            "select percentile_disc(1.5) within group (order by n) x from ag",
            "100050 Invalid parameter value: 1.5. Reason: percentile must be between 0 and 1",
        ),
        (
            "select percentile_disc(-0.1) within group (order by n) x from ag",
            "100050 Invalid parameter value: -0.1. Reason: percentile must be between 0 and 1",
        ),
        (
            "select percentile_disc(g) within group (order by n) x from ag",
            "001015 SQL compilation error:\nargument 1 to function PERCENTILE_DISC needs to be constant, found 'AG.G'",
        ),
        ("select percentile_disc(0.5) x from ag", NO_KEY),
        (
            "select percentile_disc(0.5) within group (order by n, d) x from ag",
            NO_KEY,
        ),
    ]);
}

#[test]
fn array_union_agg_keeps_the_most_of_each_value() {
    check(&[
        (
            "select array_sort(array_union_agg(column1)) x from (select [1,1,2] column1 union all select [1,3] union all select null)",
            "[1,1,2,3]",
        ),
        (
            "select array_sort(array_union_agg(column1)) x from (select [1,1,2] column1 union all select [2,1,1,1])",
            "[1,1,1,2]",
        ),
        (
            "select array_sort(array_union_agg(column1)) x from (select [1.0, null, 'a'] column1 union all select [1, null, parse_json('null')])",
            "[1,\"a\"]",
        ),
        ("select array_union_agg([1]) x from ag where false", "[]"),
        (
            "select array_union_agg(parse_json('[1]')) x, array_union_agg(parse_json('1')) y, array_union_agg(null) z, array_union_agg(distinct [1]) w",
            "[1]|[1]|[]|[1]",
        ),
        (
            "select g, array_union_agg([n]) over (partition by g) x from ag where g <> 1 order by g",
            "2|[];3|[5];3|[5]",
        ),
        (
            "select array_union_agg(1) x",
            "001044 SQL compilation error: error line 0 at position 0\nInvalid argument types for function 'ARRAY_UNION_AGG': (NUMBER(1,0))",
        ),
    ]);
}

#[test]
fn results_have_snowflakes_types() {
    let (svc, token) = session();
    let sql = "select listagg(s) a, max_by(s, n) b, mode(d) c, percentile_disc(0) within group (order by d) d, percentile_disc(0) within group (order by f) e, boolor_agg(b) f, max_by(s, n, 2) g, array_union_agg([1]) h, max_by(parse_json('1'), 1) i, count_if(b) j from ag";
    let out = svc.execute(&token, sql).unwrap();
    let types: Vec<String> = out.columns.iter().map(|c| c.ty.to_string()).collect();
    assert_eq!(
        types.join("|"),
        "VARCHAR(134217728)|VARCHAR(1)|NUMBER(3,2)|NUMBER(3,2)|FLOAT|BOOLEAN|ARRAY|ARRAY|VARIANT|NUMBER(13,0)"
    );
}

/// The engine collects the parts of a group apart and merges them.
#[test]
fn groups_of_many_partitions_are_merged() {
    let (svc, token) = session();
    svc.execute(&token, "create table many (g int, k int, s varchar)")
        .unwrap();
    for start in 0..12 {
        let rows: Vec<String> = (0..50)
            .map(|i| start + 12 * i)
            .map(|k| format!("({}, {k}, 's{:03}')", k % 3, k % 7))
            .collect();
        let sql = format!("insert into many values {}", rows.join(", "));
        svc.execute(&token, &sql).unwrap();
    }
    for (sql, want) in [
        (
            "select g, listagg(k, ',') within group (order by k) = listagg(k, ',') within group (order by k) , length(listagg(s) within group (order by k)), left(listagg(k, ',') within group (order by k desc), 11) from many group by g order by g",
            "0|T|800|597,594,591;1|T|800|598,595,592;2|T|800|599,596,593",
        ),
        (
            "select g, listagg(distinct s, ',') within group (order by s) from many group by g order by g",
            "0|s000,s001,s002,s003,s004,s005,s006;1|s000,s001,s002,s003,s004,s005,s006;2|s000,s001,s002,s003,s004,s005,s006",
        ),
        (
            "select g, max_by(k, k), min_by(s, k), max_by(k, k, 3) from many group by g order by g",
            "0|597|s000|[597,594,591];1|598|s001|[598,595,592];2|599|s002|[599,596,593]",
        ),
        (
            "select mode(iff(k < 200, 'a', s)), percentile_disc(0.5) within group (order by k), count_if(k < 10), boolxor_agg(k = 5), booland_agg(k >= 0), boolor_agg(k < 0) from many",
            "a|299|10|T|T|F",
        ),
        (
            "select g, array_size(array_union_agg([k % 5, 7])) from many group by g order by g",
            "0|6;1|6;2|6",
        ),
    ] {
        assert_eq!(answer(&svc, &token, sql), want, "{sql}");
    }
}
/// Recorded 2026-12-26: NULL and not the empty string of a `LISTAGG` over no rows.
#[test]
fn an_outer_row_without_a_match_has_null() {
    const FROM: &str = "from (select column1 g from values (2), (9)) a";
    const LIST: &str = "(select listagg(s) from ag b where b.g = a.g)";
    let (svc, token) = session();
    for (sql, want) in [
        (format!("select a.g, {LIST} is null, coalesce({LIST}, 'none'), {LIST} || 'x' {FROM} order by 1"), "2|F||x;9|T|none|-"),
        (format!("select a.g {FROM} where {LIST} is null"), "9"),
        (format!("select a.g, (select count_if(b.b) from ag b where b.g = a.g) x, (select array_union_agg([b.n]) from ag b where b.g = a.g) y {FROM} order by 1"), "2|0|[];9|-|-"),
        ("select a.g, (select listagg(b.s, ',') within group (order by b.n) from ag b where b.g = a.g) x from (select distinct g from ag) a order by 1".into(), "1|a,b,a;2|;3|x,"),
    ] {
        assert_eq!(answer(&svc, &token, &sql), want, "{sql}");
    }
    let out = svc
        .execute(
            &token,
            "select listagg(s), mode(s), array_union_agg([n]) from ag",
        )
        .unwrap();
    let nullable: Vec<bool> = out.columns.iter().map(|c| c.nullable).collect();
    assert_eq!(nullable, [false, true, false]);
}

#[test]
fn they_work_where_other_aggregates_do() {
    check(&[
        (
            "select g, listagg(s, ',') within group (order by n) from ag group by g order by listagg(s, ',') within group (order by n), g",
            "2|;1|a,b,a;3|x,",
        ),
        (
            "select g, count(*) from ag group by g having count_if(b) > 0 order by g",
            "1|3;3|2",
        ),
        (
            "select listagg(distinct s, ',') within group (order by s), count(distinct s), sum(n) from ag",
            ",a,b,x|4|16",
        ),
        (
            "with recursive r as (select 1 n union all select n + 1 from r where n < 3) select listagg(n, '-') within group (order by n) from r",
            "1-2-3",
        ),
        (
            "select listagg(s, ',') within group (order by parse_json(n::varchar)) from ag where n < 5",
            "a,b,a",
        ),
    ]);
}

#[test]
fn ratio_to_report_is_a_share_of_the_sum() {
    const NUMBERS: &str = "from (select g, n, ratio_to_report(n) over () x, ratio_to_report(n) over (partition by g) y, ratio_to_report(d) over () z from ag) order by g, n";
    let (svc, token) = session();
    let sql = format!("select g, n, x::varchar, y::varchar, z::varchar {NUMBERS}");
    assert_eq!(
        answer(&svc, &token, &sql),
        "1|1|0.062500|0.166667|0.12676056;1|2|0.125000|0.333333|0.08450704;1|3|0.187500|0.500000|-;2|-|-|-|-;3|5|0.312500|0.500000|0.39436620;3|5|0.312500|0.500000|0.39436620"
    );
    let sql = "select ratio_to_report(n) over () a, ratio_to_report(d) over () b, ratio_to_report(f) over () c, ratio_to_report(1::number(38,0)) over () d from ag";
    let out = svc.execute(&token, sql).unwrap();
    let types: Vec<String> = out.columns.iter().map(|c| c.ty.to_string()).collect();
    assert_eq!(
        types.join("|"),
        "NUMBER(38,6)|NUMBER(11,8)|FLOAT|NUMBER(38,6)"
    );
    check(&[
        (
            "select ratio_to_report(column1) over () x from values (0), (0)",
            "-;-",
        ),
        (
            "select ratio_to_report(column1) over () x from values (-1), (1)",
            "-;-",
        ),
        (
            "select ratio_to_report(n) over (order by n) = ratio_to_report(n) over () x from ag where g = 1",
            "T;T;T",
        ),
        (
            "select g, (ratio_to_report(sum(n)) over ())::varchar x from ag group by g order by g",
            "1|0.375000;2|-;3|0.625000",
        ),
        (
            "select ratio_to_report(parse_json(column1)) over () x from values ('1'), ('3')",
            "Float(0.25);Float(0.75)",
        ),
        (
            "select ratio_to_report(n) x from ag",
            "002064 SQL compilation error:\nMissing window specification for function [RATIO_TO_REPORT(N)].",
        ),
        (
            "select ratio_to_report() over () x from ag",
            "000938 SQL compilation error: error line 1 at position 7\nnot enough arguments for function [SUM()], expected 1, got 0",
        ),
    ]);
}

#[test]
fn conditional_events_count_rows_in_order() {
    check(&[
        (
            "select g, n, conditional_true_event(n > 1) over (order by g, n) x from ag order by g, n, x",
            "1|1|0;1|2|1;1|3|2;2|-|2;3|5|3;3|5|4",
        ),
        (
            "select g, n, conditional_true_event(b) over (partition by g order by n) x from ag order by g, n, x",
            "1|1|0;1|2|1;1|3|1;2|-|0;3|5|1;3|5|2",
        ),
        (
            "select column1 c, conditional_true_event(column2) over (order by column1) x from values (1, true), (2, false), (3, true), (4, null), (5, true) order by 1",
            "1|1;2|1;3|2;4|2;5|3",
        ),
        (
            "select max(x), min(x) from (select conditional_true_event(n) over (order by g, n) x from ag)",
            "5|1",
        ),
        (
            "select max(x), min(x) from (select conditional_true_event('true') over (order by g, n) x from ag)",
            "6|1",
        ),
        (
            "select max(x), min(x) from (select conditional_true_event(null) over (order by g, n) x from ag)",
            "0|0",
        ),
        (
            "select column1 c, column2 v, conditional_change_event(column2) over (order by column1) x from values (1, 1), (2, 1), (3, null), (4, 1), (5, 2), (6, null), (7, null), (8, 2), (9, 1) order by 1",
            "1|1|0;2|1|0;3|-|0;4|1|0;5|2|1;6|-|1;7|-|1;8|2|1;9|1|2",
        ),
        (
            "select column1 c, conditional_change_event(parse_json(column2)) over (order by column1) x from values (1, '1'), (2, '1.0'), (3, '\"a\"'), (4, 'null'), (5, null), (6, '\"a\"') order by 1",
            "1|0;2|0;3|1;4|2;5|2;6|2",
        ),
        (
            "select conditional_true_event(b) over () x from ag",
            "002061 SQL compilation error:\nWindow function type [CONDITIONAL_TRUE_EVENT] requires ORDER BY in window specification.",
        ),
        (
            "select conditional_change_event(s) over (partition by g) x from ag",
            "002061 SQL compilation error:\nWindow function type [LAG] requires ORDER BY in window specification.",
        ),
        (
            "select conditional_change_event(s) x from ag",
            "002064 SQL compilation error:\nMissing window specification for function [CONDITIONAL_CHANGE_EVENT(S)].",
        ),
        (
            "select conditional_true_event(b) over (order by g rows between unbounded preceding and current row) x from ag",
            "002303 SQL compilation error: error line 1 at position 7\nCumulative window frame unsupported for function CONDITIONAL_TRUE_EVENT",
        ),
        (
            "select conditional_true_event(b) over (order by g rows between 1 preceding and current row) x from ag",
            "002303 SQL compilation error: error line 1 at position 7\nSliding window frame unsupported for function CONDITIONAL_TRUE_EVENT",
        ),
        (
            "select conditional_true_event(s) over (order by g, n) x from ag",
            "100037 Boolean value 'a' is not recognized",
        ),
    ]);
}

/// Recorded 2026-12-26: other than a scalar subquery, a `LATERAL` has the values
/// over no rows.
#[test]
fn a_lateral_without_a_match_has_the_values_over_no_rows() {
    check(&[
        (
            "select a.g, l.x, l.y, l.z, l.x is null n from (select distinct g from ag) a, lateral (select listagg(s, ',') within group (order by n) x, count_if(b) y, array_union_agg([n]) z from ag b where b.g = a.g + 1) l order by 1",
            "1||0|[]|F;2|x,|2|[5]|F;3||-|[]|F",
        ),
        (
            "select a.g, l.x, l.y from (select distinct g from ag) a, lateral (select listagg(s, ',') within group (order by n) x, count(*) y from ag b where b.g = a.g) l order by 1",
            "1|a,b,a|3;2||1;3|x,|2",
        ),
    ]);
}

#[test]
fn ways_to_write_one_column_are_equal() {
    for sql in [
        "select listagg(distinct S, ',') within group (order by s) x from ag",
        "select listagg(distinct ag.s, ',') within group (order by s) x from ag",
        "select listagg(distinct s, ',') within group (order by ag.s) x from ag",
        "select listagg(distinct (s), ',') within group (order by s) x from ag",
    ] {
        check(&[(sql, ",a,b,x")]);
    }
    check(&[
        (
            "select listagg(distinct upper(S), ',') within group (order by UPPER(s)) x from ag",
            ",A,B,X",
        ),
        (
            "select listagg(distinct a.s, ',') within group (order by b.s) from ag a join ag b on a.g = b.g",
            "002024 SQL compilation error:\n[B.S] is not a valid order by expression",
        ),
        (
            "select listagg(distinct upper(s), ',') within group (order by s) x from ag",
            "002024 SQL compilation error:\n[S] is not a valid order by expression",
        ),
        (
            "select mode(column1::float) = 0 x from values ('-0'), ('0'), ('0'), ('-0'), ('1'), ('1'), ('1')",
            "T",
        ),
        (
            "select min_by(column2, column1) x from values (0::float, 'first'), (0::float * -1, 'second')",
            "first",
        ),
        (
            "select max_by(s, n, 99999999999999999999) x from ag",
            "001046 SQL compilation error:\nInvalid value [99999999999999999999] for function 'MAX_BY', parameter 3: N (last argument) cannot be larger than 1000",
        ),
        (
            "select max_by(s, n, 'a') x from ag",
            "001015 SQL compilation error:\nargument 3 to function MAX_BY needs to be constant, found ''a''",
        ),
        (
            "select max_by(s, n, true) x from ag",
            "001044 SQL compilation error: error line 0 at position 0\nInvalid argument types for function 'MAX_BY': (VARCHAR(1), NUMBER(38,0), BOOLEAN)",
        ),
    ]);
    let (svc, token) = session();
    for n in ["1 + 1", "1.4", "2::int", "1.4::int"] {
        let got = answer(&svc, &token, &format!("select max_by(s, n, {n}) x from ag"));
        assert!(got.starts_with("001015 "), "{n}: {got}");
    }
}

/// Recorded 2026-12-26.
#[test]
fn a_column_beside_an_aggregate_needs_a_group() {
    let ungrouped = |column: &str| {
        format!("000979 SQL compilation error:\n[AG.{column}] is not a valid group by expression")
    };
    let (svc, token) = session();
    for (sql, column) in [
        ("select s, listagg(n) x from ag", "S"),
        ("select s, max_by(n, n) x from ag", "S"),
        ("select s, mode(n) x from ag", "S"),
        ("select g from ag having listagg(s) = 'a'", "G"),
    ] {
        assert_eq!(answer(&svc, &token, sql), ungrouped(column), "{sql}");
    }
}

#[test]
fn calls_are_checked_in_views_variables_and_unloads() {
    let (svc, token) = session();
    let place = "not enough arguments for function [MAX_BY(s)], expected 2, got 1";
    for sql in [
        "set x = (select max_by(s) from ag)",
        "copy into @~/a from (select max_by(s) from ag)",
    ] {
        let got = answer(&svc, &token, sql);
        assert!(
            got.starts_with("000938") && got.ends_with(place),
            "{sql}: {got}"
        );
    }
    svc.execute(&token, "create view v as select max_by(s) x from ag")
        .unwrap();
    let got = answer(&svc, &token, "select * from v");
    assert!(got.ends_with(place), "{got}");
}
