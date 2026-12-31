//! `FROM a, VALUES (…)` without parentheses around the rows, as recorded on
//! Snowflake on 2026-12-30 (#1460).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn values_behind_a_comma_is_a_table() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        1_798_600_000_000_000,
    ))));
    let token = svc
        .login(
            &Credentials {
                account: None,
                user: Some("values".into()),
            },
            &RequestedContext::default(),
        )
        .unwrap()
        .session_token;
    let rows = |sql: &str| -> Vec<String> {
        let out = svc
            .execute(&token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error.message));
        out.rows
            .iter()
            .map(|row| {
                let cells: Vec<String> = row
                    .iter()
                    .map(|cell| match cell {
                        Value::Text(text) => text.clone(),
                        Value::Number { unscaled, .. } => unscaled.to_string(),
                        other => format!("{other:?}"),
                    })
                    .collect();
                cells.join(" ")
            })
            .collect()
    };
    rows("create database d");
    rows("use schema d.public");
    rows("create table t(a int, s string) as select * from values (1,'x'),(3,'y')");
    for (sql, expected) in [
        (
            "select (s), column1 from t, values (1) order by 1",
            vec!["x 1", "y 1"],
        ),
        (
            "select * from t, values (10), (20) order by 1, 3",
            vec!["1 x 10", "1 x 20", "3 y 10", "3 y 20"],
        ),
        (
            "select * from t, values (10) as v(k), values (20) v2 order by 1",
            vec!["1 x 10 20", "3 y 10 20"],
        ),
        (
            "select * from t, values (10), (20) as v(k), lateral (select t.a + v.k as z) \
             order by 1, 3",
            vec!["1 x 10 11", "1 x 20 21", "3 y 10 13", "3 y 20 23"],
        ),
        (
            "select * from t, values (10), (20) join values (1) w on true order by 1, 3",
            vec!["1 x 10 1", "1 x 20 1", "3 y 10 1", "3 y 20 1"],
        ),
    ] {
        assert_eq!(rows(sql), expected, "{sql}");
    }
    // The items of a list are still named as they are written.
    let out = svc
        .execute(
            &token,
            "select a+1, (select max(column1) from t, values (1)) from t",
        )
        .unwrap();
    assert_eq!(out.columns[0].name, "A+1");
    rows("create view v as select (s), column1 from t, values (1)");
    assert_eq!(rows("select * from v order by 1"), ["x 1", "y 1"]);
    // Snowflake refuses a table behind rows without an alias.
    for sql in [
        "select * from t, values (10), t u",
        "select * from t, values (10), values (20)",
    ] {
        assert_eq!(svc.execute(&token, sql).unwrap_err().error.code, "001003");
    }
}

/// Recorded on Snowflake 2026-12-31 (#1566): a `VALUES` list takes no call that gives new
/// values, also one with a seed, and no `DEFAULT` that stands for one in an `INSERT`. A column
/// that the statement leaves out, `MERGE`, `UPDATE` and `INSERT ALL` take them.
#[test]
fn a_values_list_takes_no_call_that_gives_new_values() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        1_798_700_000_000_000,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("values".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let error = |sql: &str| match svc.execute(&token, sql) {
        Ok(_) => String::new(),
        Err(e) => format!("{} {}", e.error.code, e.error.message),
    };
    let ran = |sql: &str| assert_eq!(error(sql), "", "{sql}");
    ran("create database d");
    ran("use schema d.public");
    ran("create table t (a varchar default uuid_string(), b int, c int default random())");
    for (sql, call) in [
        ("select * from values (uuid_string())", "UUID_STRING()"),
        (
            "select * from values (uuid_string('fe971b24-9572-4005-b22f-351e9c09274d', 'x'))",
            "UUID_STRING('fe971b24-9572-4005-b22f-351e9c09274d', 'x')",
        ),
        ("select * from values (random(5))", "RANDOM(5)"),
        (
            "select * from values (uniform(1, 9, 3))",
            "UNIFORM(1, 9, 3)",
        ),
        ("select * from values (randstr(3, 1))", "RANDSTR(3, 1)"),
        ("select * from values (normal(0, 1, 2))", "NORMAL(0, 1, 2)"),
        ("select * from values (zipf(1, 9, 4))", "ZIPF(1, 9, 4)"),
        ("select * from values ((select random()))", "RANDOM()"),
        (
            "insert into t values (uuid_string(), 1, 2)",
            "UUID_STRING()",
        ),
        ("insert into t (b) values (1), (random())", "RANDOM()"),
        ("insert into t values (default, 1, 2)", "UUID_STRING()"),
        ("insert into t values ('x', 1, default)", "RANDOM()"),
    ] {
        let want =
            format!("002014 SQL compilation error:\nInvalid expression [{call}] in VALUES clause");
        assert_eq!(error(sql), want, "{sql}");
    }
    for sql in [
        "insert into t (b) values (1)",
        "merge into t using (select 7 b) s on t.b = s.b \
         when not matched then insert (a, b, c) values (uuid_string(), s.b, random())",
        "merge into t using (select 8 b) s on t.b = s.b \
         when not matched then insert values (default, s.b, default)",
        "insert all into t values (default, b, default) select 10 b",
        "update t set c = default, a = uuid_string()",
    ] {
        ran(sql);
    }
    // A view is made, and reading it fails.
    ran("create view v as select * from values (random())");
    assert!(error("select * from v").starts_with("002037 "));
}

/// What Snowflake folds away before it looks runs (#1585, recorded 2026-12-31).
#[test]
fn a_values_list_looks_at_what_folding_leaves() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        1_798_700_000_000_000,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("values".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let code = |sql: &str| match svc.execute(&token, sql) {
        Ok(_) => String::new(),
        Err(e) => e.error.code,
    };
    for cell in FOLDED {
        assert_eq!(
            code(&format!("select * from values ({cell})")),
            "",
            "{cell}"
        );
    }
    for cell in LEFT_OVER {
        let got = code(&format!("select * from values ({cell})"));
        assert_eq!(got, "002014", "{cell}");
    }
}

const FOLDED: &[&str] = &[
    "length(null)",
    "length(cast(null as varchar))",
    "length('a' || null)",
    "sqrt(null)",
    "round(null)",
    "round(5)",
    "round(1 + 1)",
    "round(1.0)",
    "round(-5)",
    "round(null::float)",
    "round(null, 1)",
    "datediff(day, null, current_date)",
    "lpad(null, 3)",
    "length(upper(null))",
    "sqrt(abs(null))",
    "(select length(null))",
    "iff(false, length('a'), 1)",
    "iff(true, 1, length('a'))",
    "iff(null, length('a'), 2)",
    "case when false then replace('a', 'a', 'b') else 'x' end",
    "case when true then 1 when length('a') > 0 then 2 end",
    "case when true then 1 else length('a') end",
    "coalesce(1, length('a'))",
    "coalesce(1 + 1, length('a'))",
    "nvl(1, length('a'))",
    "nvl2(null, length('a'), 2)",
    "nvl2(1, 2, length('a'))",
    "null + length('a')",
    "length('a') || null",
    "length('a') = null",
    "length('a') in (null)",
    "null in (length('a'))",
    "greatest(null, length('a'))",
    "least(length('a'), null)",
    "concat(null, replace('a', 'a', 'b'))",
    "nullif(null, length('a'))",
    "substr(null, length('a'))",
    "substr('abc', null, length('a'))",
    "false and length('a') > 0",
    "true or length('a') > 0",
];

const LEFT_OVER: &[&str] = &[
    "length('')",
    "coalesce(null, length('a'))",
    "nvl(null, length('a'))",
    "coalesce(length('a'), 1)",
    "iff(true, length('a'), 2)",
    "iff(false, 1, length('a'))",
    "case when true then length('a') end",
    "case when false then 1 else length('a') end",
    "case when length('a') > 0 then 1 end",
    "length('a') is null",
    "not (length('a') > 0)",
    "length('a') between null and 1",
    "equal_null(null, length('a'))",
    "upper(replace(null, 'a', 'b'))",
    "round(-1.25)",
    "round(1.5::float)",
    "round(5, 0)",
    "replace(null, 'a', 'b')",
    "md5(null)",
    "hash(null)",
];

/// The wider record of what is refused and what runs (#1585, recorded 2026-12-31).
#[test]
fn a_values_list_takes_no_more_calls_that_were_recorded() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        1_798_700_000_000_000,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("values".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let code = |sql: &str| match svc.execute(&token, sql) {
        Ok(_) => String::new(),
        Err(e) => e.error.code,
    };
    for cell in RUNS_AS_RECORDED {
        assert_eq!(
            code(&format!("select * from values ({cell})")),
            "",
            "{cell}"
        );
    }
    for cell in REFUSED_AS_RECORDED {
        let got = code(&format!("select * from values ({cell})"));
        assert_eq!(got, "002014", "{cell}");
    }
}

const RUNS_AS_RECORDED: &[&str] = &[
    "length(null)",
    "length(cast(null as varchar))",
    "length('a' || null)",
    "sqrt(null)",
    "round(null)",
    "round(5)",
    "round(1 + 1)",
    "ceil(5)",
    "ceil(-5)",
    "ceil(5.0)",
    "trunc(5)",
    "floor(1.5)",
    "ceil(null, 1)",
    "power(null, 2)",
    "datediff(day, null, current_date)",
    "trunc(current_date, 'month')",
    "iff(false, length('a'), 1)",
    "coalesce(1, length('a'))",
    "nvl(1, length('a'))",
    "case when false then replace('a', 'a', 'b') else 'x' end",
    "null + length('a')",
    "false and length('a') > 0",
    "null ilike 'a'",
    "'abc' like 'a%'",
    "bitor(6, 3)",
    "pi()",
    "to_char(current_date, 'YYYY')",
    "round(null::float)",
    "sin(abs(null))",
    "length(upper(null))",
    "sqrt(nullif(1, 1))",
    "coalesce(current_date, dayname(current_date))",
    "coalesce(1 + 1, length('a'))",
    "1 = 0 and length('a') > 0",
    "true or length('a') > 0",
    "null not ilike 'a'",
    "'a' not ilike null",
    "length(case when false then 'a' end)",
    "sqrt(nullifzero(0))",
    "sqrt(decode(1, 2, 3))",
    "power(null, exp(1))",
    "bitand(null, ascii('a'))",
    "lpad(null, length('a'))",
    "greatest(null::int, length('a'))",
    "greatest(abs(null), length('a'))",
    "concat(null::varchar, chr(65))",
    "least(nullif(1, 1), ascii('a'))",
];

const REFUSED_AS_RECORDED: &[&str] = &[
    "coalesce(null, length('a'))",
    "case when length('a') > 0 then 1 end",
    "ceil(12.345)",
    "ceil(5, 1)",
    "floor(12.345, 1)",
    "trunc(12.345)",
    "trunc('5')",
    "round(-1.25)",
    "round(1.5::float)",
    "power(2, 0)",
    "sign(5)",
    "length('')",
    "replace(null, 'a', 'b')",
    "rpad(null, 3)",
    "hash(null)",
    "booland(null, 1)",
    "date_from_parts(null, 1, 1)",
    "null rlike 'a'",
    "'abc' regexp 'a.*'",
    "'abc' ilike 'A%'",
    "'abc' not ilike 'a%'",
    "position('b' in 'abc')",
    "charindex('b', null)",
    "reverse(12)",
    "bitand(6, 3)",
    "bit_shiftleft(1, 3)",
    "dayname('2026-03-15'::date)",
    "hex_encode('abc')",
    "zeroifnull(length('a'))",
    "(select max(sign(b)) from (select 1 b))",
    "5 in (null, length('a'))",
    "nvl2(1, length('a'), 1)",
    "null not rlike 'a'",
    "1 in (null::int, length('a'))",
];

/// Snowflake checks the number and the types of the arguments before it looks at the list,
/// so a call that fails for those isn't `002014` (#1585, recorded 2026-12-31).
#[test]
fn a_call_with_wrong_arguments_fails_for_those() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        1_798_700_000_000_000,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("values".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let code = |sql: &str| match svc.execute(&token, sql) {
        Ok(_) => String::new(),
        Err(e) => e.error.code,
    };
    for cell in WRONG_ARGUMENTS {
        let got = code(&format!("select * from values ({cell})"));
        assert_ne!(got, "002014", "{cell}");
        assert_ne!(got, "", "{cell}");
    }
    for cell in RIGHT_ARGUMENTS {
        let got = code(&format!("select * from values ({cell})"));
        assert_eq!(got, "002014", "{cell}");
    }
}

const WRONG_ARGUMENTS: &[&str] = &[
    "random(), n102",
    "null, n102), (power(1::int, n102), n102",
    "length('a'), n102",
    "length(n102)",
    "length('a')), (booland(true, false)",
    "upper(replace('a', 'a', 'b')) || n102",
    "length(booland(true, false))",
    "round(length('a', 'b'))",
    "sqrt(t.x)",
    "booland(true, false)",
    "boolor(true, false)",
    "boolnot(true)",
    "length()",
    "length(1, 2)",
    "sqrt(true)",
    "sqrt(current_date)",
    "lpad('a')",
    "quarter(1)",
    "quarter('a')",
    "months_between('a', 'b')",
    "replace('a')",
    "md5()",
    "sha2(true, false)",
    "sin(1, 2)",
    "round(true)",
    "round(current_date, 1)",
    "date_from_parts(1, 2)",
    "datediff(1, 2, 3)",
    "power(2)",
    "hex_decode_string(1, 2)",
    "ascii(array_construct(1))",
    "jarowinkler_similarity(1, 2, 3)",
    "timestamp_from_parts(1, 2, 3)",
];

const RIGHT_ARGUMENTS: &[&str] = &[
    "length(current_user)",
    "length('a')), (current_user",
    "length('a')), (sq.nextval",
    "length('a')), (trunc(current_date, 'mm')",
    "length('a')), (datediff(yrs, current_date, current_date)",
    "length('a')), (dateadd(mons, 1, current_date)",
    "datediff('day', '2026-01-01'::date, '2026-02-01'::date)",
    "base64_encode('abc', 0, '+/=')",
    "bitand(x'0F', x'F0', 'LEFT')",
    "bitand(x'0F', to_binary('F0'))",
    "round(12.345, 1, 'HALF_TO_EVEN')",
    "timestamp_from_parts(current_date, current_time)",
    "boolxor('a', 'b')",
    "sqrt('a')",
    "dayname('a')",
    "ceil('a', 1)",
    "true rlike 'a'",
    "1 ilike '1'",
    "booland(1, 0)",
    "length(true)",
    "md5(current_date)",
];

/// Statements with the call that the message of `002014` shows; empty where it shows
/// another text than Snowflake.
const REFUSED: &[(&str, &str)] = &[
    ("select * from values (length('ab'))", "LENGTH('ab')"),
    ("select * from values (1), (len('abc') + 1)", "LEN('abc')"),
    (
        "select * from values (upper(replace('ab', 'a', 'x')))",
        "REPLACE('ab', 'a', 'x')",
    ),
    (
        "select * from values (round(1.25, 1)), (round(2.25, 1))",
        "ROUND(1.25, 1)",
    ),
    ("select * from values (sqrt(4))", "SQRT(4)"),
    (
        "select * from values (lpad('ab', 4, 'x'))",
        "LPAD('ab', 4, 'x')",
    ),
    ("select * from values (md5_hex('ab'))", "MD5_HEX('ab')"),
    ("select * from values (hash('ab'))", "HASH('ab')"),
    (
        "select * from values (array_construct(1))",
        "ARRAY_CONSTRUCT(1)",
    ),
    ("select * from values ([1, 2])", "ARRAY_CONSTRUCT(1, 2)"),
    (
        "select * from values (object_construct('a', 1))",
        "OBJECT_CONSTRUCT('a', 1)",
    ),
    (
        "select * from values ({'a': 1})",
        "OBJECT_CONSTRUCT('a', 1)",
    ),
    ("select * from values (to_variant(1))", "CAST(1 AS VARIANT)"),
    ("select * from values (1::variant)", "CAST(1 AS VARIANT)"),
    (
        "select * from values ((select max(length(a)) from t))",
        "LENGTH(a)",
    ),
    (
        "select * from values ((select length('ab')))",
        "LENGTH('ab')",
    ),
    (
        "insert into t (v) values (parse_json('1')), (parse_json('2'))",
        "PARSE_JSON('1')",
    ),
    (
        "insert into t (b) values (datediff(day, '2026-01-01', '2026-01-02'))",
        "",
    ),
    (
        "insert into t (b) values (timestampdiff(day, '2026-01-01', '2026-01-02'))",
        "",
    ),
    (
        "insert into t (b) values (timediff(day, '2026-01-01', '2026-01-02'))",
        "",
    ),
    ("insert into t (a, b) values (default, 1)", "MD5('x')"),
    ("insert into t (r) values (default)", "ARRAY_CONSTRUCT()"),
    ("insert into t (o) values (default)", "OBJECT_CONSTRUCT()"),
];

/// The other calls that Snowflake was seen to refuse in a `VALUES` list, and the other
/// spellings of the same calls (#1585).
#[test]
fn a_values_list_takes_no_call_that_snowflake_refuses() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        1_798_700_000_000_000,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("values".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let error = |sql: &str| match svc.execute(&token, sql) {
        Ok(_) => String::new(),
        Err(e) => format!("{} {}", e.error.code, e.error.message),
    };
    let ran = |sql: &str| assert_eq!(error(sql), "", "{sql}");
    ran("create database d");
    ran("use schema d.public");
    ran(
        "create table t (a varchar default md5('x'), b int, v variant, \
         r array default [], o object default {})",
    );
    for (sql, call) in REFUSED {
        let got = error(sql);
        assert!(got.starts_with("002014 "), "{sql}: {got}");
        if !call.is_empty() {
            let want = format!(
                "002014 SQL compilation error:\nInvalid expression [{call}] in VALUES clause"
            );
            assert_eq!(got, want, "{sql}");
        }
    }
    for sql in [
        "select * from values (abs(-1), floor(1.5), mod(3, 2), greatest(1, 2), 6 + 1)",
        "select * from values (upper('a'), lower('A'), substr('ab', 1), trim(' a'), concat('a', 'b'))",
        "select * from values (coalesce(null, 1), nvl(null, 1), iff(true, 1, 2), nullif(1, 2))",
        "select * from values (to_date('2026-01-01'), to_number('1'), to_char(1), '1'::int, \
         try_cast('1' as int), year(current_date), date_trunc('month', current_timestamp))",
        "insert into t (a, b, v) select default_a, 1, parse_json('1') from (select length('ab') default_a)",
        "select * from values ((select max(b) from t))",
    ] {
        ran(sql);
    }
}

/// Snowflake has no bare `VALUES` as the body of a `WITH` query; snowmock runs one, whose
/// columns a `*` beside another item must still find.
#[test]
fn a_star_over_a_bare_values_body_reads_the_engines_names() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        1_798_700_000_000_000,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("values".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for sql in [
        "with c as (values (1, 2)) select *, 5 column1 from c",
        "with c as (values (1, 2)), d as (values (3, 4)) select c.*, d.* from c, d",
        "select *, 5 column1 from (values (1, 2) union all values (3, 4))",
    ] {
        if let Err(e) = svc.execute(&token, sql) {
            panic!("{sql}: {}", e.error.message);
        }
    }
}
