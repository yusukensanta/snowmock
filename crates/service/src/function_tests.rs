//! Functions compared with recordings from a real Snowflake account (#384).
//!
//! The statements and results are what was recorded on 2026-12-25. Line numbers
//! in messages are left out, as snowmock doesn't track them.

use std::sync::Arc;

use snowmock_core::{SfError, Timestamp, Value, VirtualClock};

use crate::{Credentials, RequestedContext, Service};

fn session() -> (Service, String) {
    let clock = VirtualClock::starting_at(Timestamp::from_micros(0));
    let service = Service::new(Arc::new(clock));
    let user = Credentials {
        account: None,
        user: Some("alice".into()),
    };
    let login = service.login(&user, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for sql in [
        "create database d",
        "create schema if not exists d.s",
        "use schema d.s",
    ] {
        service.execute(&token, sql).unwrap();
    }
    (service, token)
}

fn shown(value: &Value) -> String {
    match value {
        Value::Null => "NULL".into(),
        Value::Boolean(b) => b.to_string(),
        Value::Text(text) => format!("'{text}'"),
        Value::Float(x) if x.is_nan() => "nan".into(),
        Value::Float(x) if x.is_finite() => format!("{x:?}"),
        Value::Float(x) => x.to_string(),
        Value::Number { unscaled, scale: 0 } => unscaled.to_string(),
        other => format!("{other:?}"),
    }
}

/// The last column of the result of `sql`.
fn column((service, token): &(Service, String), sql: &str) -> Result<String, SfError> {
    let result = service.execute(token, sql).map_err(|e| e.error)?;
    let last = result.rows.iter().map(|row| shown(row.last().unwrap()));
    Ok(last.collect::<Vec<_>>().join(", "))
}

fn values(session: &(Service, String), from: &str, cases: &[(&str, &str)]) {
    let mut wrong = Vec::new();
    for (expr, want) in cases {
        let got = column(session, &format!("select {expr}{from}"));
        if got.as_deref() != Ok(*want) {
            wrong.push(format!("{expr}: {got:?}, not {want}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Cases with the code, the state and the end of the message of their errors.
fn errors(session: &(Service, String), from: &str, cases: &[(&str, &str, &str, &str)]) {
    let mut wrong = Vec::new();
    for (expr, code, state, message) in cases {
        let got = column(session, &format!("select {expr}{from}"));
        let same = got.as_ref().is_err_and(|e| {
            e.code == *code && e.sqlstate == *state && e.message.ends_with(message)
        });
        if !same {
            wrong.push(format!("{expr}: {got:?}, not {code} {message}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn functions_give_the_recorded_values() {
    let cases = [
        ("position('b','abc')", "2"),
        ("position('','abc')", "1"),
        ("position('b','abcb',3)", "4"),
        ("position('b','abcb',0)", "2"),
        ("position('b','abcb',-1)", "2"),
        ("position('b','abcb',5)", "0"),
        ("position(null,'abc')", "NULL"),
        ("position('b' in 'abc')", "2"),
        ("charindex('b','abcb',3)", "4"),
        ("position('É','éÉ')", "2"),
        ("position(1,212)", "2"),
        ("regexp_like('abc','b')", "false"),
        ("regexp_like('abc','a.c')", "true"),
        ("regexp_like('abc','^b')", "false"),
        ("regexp_like('ABC','abc','i')", "true"),
        ("regexp_like('ABC','abc','ic')", "false"),
        ("regexp_like('a\\nb','a.b')", "false"),
        ("regexp_like('a\\nb','a.b','s')", "true"),
        ("regexp_like('a\\nb','a$','m')", "false"),
        ("regexp_like('','')", "true"),
        ("regexp_like('abc','')", "false"),
        ("regexp_like(null,'a')", "NULL"),
        ("regexp_like('abc','a.c',null)", "NULL"),
        ("rlike('abc','b')", "false"),
        ("'abc' rlike 'b'", "false"),
        ("'abc' regexp 'b'", "false"),
        ("'abc' rlike 'a.*'", "true"),
        ("'abc' not rlike 'b'", "true"),
        ("regexp_like(123,'1.3')", "true"),
        ("regexp_replace('abcb','b','x')", "'axcx'"),
        ("regexp_replace('abcb','b')", "'ac'"),
        ("regexp_replace('abcb','b','x',3)", "'abcx'"),
        ("regexp_replace('abcb','b','x',1,2)", "'abcx'"),
        ("regexp_replace('abcb','b','x',1,0)", "'axcx'"),
        ("regexp_replace('abcb','B','x',1,0,'i')", "'axcx'"),
        ("regexp_replace('ab','(a)(b)','\\\\2\\\\1')", "'ba'"),
        ("regexp_replace('ab','(a)(b)','$2$1')", "'$2$1'"),
        ("regexp_replace('ab','(a)(b)','\\\\0-')", "'ab-'"),
        ("regexp_replace('ab','','-')", "'ab'"),
        ("regexp_replace('abc','x*','-')", "'-a-b-c-'"),
        ("regexp_replace('abcb','b',null)", "NULL"),
        ("regexp_replace('abcb','b','x',9)", "'abcb'"),
        ("regexp_replace('abcb','b','x',1,3)", "'abcb'"),
        ("regexp_replace('a.b','.','x')", "'xxx'"),
        ("regexp_replace('a.b','\\\\.','x')", "'axb'"),
        ("regexp_replace('a$b','b','$1')", "'a$$1'"),
        ("regexp_replace('ab','b','\\\\\\\\')", "'a\\'"),
        ("ascii('é')", "195"),
        ("ascii('')", "0"),
        ("ascii(null)", "NULL"),
        ("ascii('€')", "226"),
        ("ascii('abc')", "97"),
        ("ascii(12)", "49"),
        ("ln(null)", "NULL"),
        ("ln(1)", "0.0"),
        ("log(10,100)", "2.0"),
        ("log(2,8)", "3.0"),
        ("acos(1)", "0.0"),
        ("acosh(1)", "0.0"),
        // 1.3169578969248166 on Snowflake.
        ("round(acosh(2), 15)", "1.316957896924817"),
        ("atanh(1)", "inf"),
        ("sqrt(4)", "2.0"),
        ("factorial(0)", "1"),
        ("factorial(5)", "120"),
        ("factorial(2.5)", "6"),
        ("factorial(null)", "NULL"),
        ("ln('nan'::float)", "nan"),
        ("sqrt('inf'::float)", "inf"),
        ("acos('nan'::float)", "nan"),
        ("power(0,-1)", "inf"),
        ("exp(1000)", "inf"),
        ("regexp_like('ab','a|ab')", "true"),
    ];
    values(&session(), "", &cases);
}

/// The rows with `like` are recorded.
#[test]
fn a_backslash_in_a_constant_is_read_once() {
    let cases = [
        (r"'\\3'", r"'\3'"),
        (r"length('\\3')", "2"),
        (r"replace('a\\b', '\\', '/')", "'a/b'"),
        (r"split_part('a\\b', '\\', 2)", "'b'"),
        (r"'a\\b' = 'a\\b'", "true"),
        (r"'a\\b' like 'a\\b'", "true"),
        (r"'a\b' like $$a\b$$", "false"),
        (r"$$a\b$$ like $$a\b$$", "true"),
        (r"'\\$'", r"'\$'"),
        (r"'\\$$t'", r"'\$$t'"),
        (r"'\\$$t$'", r"'\$$t$'"),
        (r"'a%b' like 'a\\%b'", "false"),
        (r"'a\\b' like ('a\\b')", "true"),
        (r"'a\\b' like 'a\\b' || ''", "true"),
        (r"'x\\y' ilike concat('X\\', '%')", "true"),
        (r"'a%b' like 'a\\' || '%b'", "false"),
        (r"'a%b' not like 'a\\' || '%b'", "true"),
        (r"'12' like null::varchar", "NULL"),
        (r"case 'a\\' when 'a\\' then 'it''s \\' end", r"'it's \'"),
        (r"'a\\b'::varchar(3)", r"'a\b'"),
    ];
    values(&session(), "", &cases);
    // A pattern from a column, recorded too.
    let table =
        r" from values ('a\\b', 'a\\b'), ('a%b', 'a\\%b'), ('axb', 'a\\%b'), ('a_b', 'a_b')";
    let sql = format!("select column1{table} where column1 like column2");
    assert_eq!(column(&session(), &sql).unwrap(), r"'a\b', 'a_b'");
    let session = session();
    column(&session, r"set v = 'a\\%'").unwrap();
    let like = r"'a%' like $v, 'a\\b' like $v";
    for (sql, result) in [
        (format!("select {like}"), "true"),
        (r"select 'a%' like $v".into(), "false"),
        (r"select regexp_like('a%', $v)".into(), "true"),
    ] {
        assert_eq!(column(&session, &sql).unwrap(), result, "{sql}");
    }
}

#[test]
#[allow(clippy::too_many_lines)] // a table
fn functions_fail_with_the_recorded_errors() {
    let cases = [
        (
            "regexp_like('abc','a.c','x')",
            "100050",
            "22023",
            "Invalid parameter value: x. Reason: Unknown parameter: 'x'",
        ),
        (
            "regexp_like('abc','(')",
            "100048",
            "2201B",
            "Invalid regular expression: '(', missing ): (",
        ),
        (
            "regexp_like('abc','a.c','z')",
            "100050",
            "22023",
            "Invalid parameter value: z. Reason: Unknown parameter: 'z'",
        ),
        (
            "regexp_replace('ab','(a)(b)','\\\\3')",
            "100077",
            "2201B",
            "Replace string could not be rewritten, pattern: '(a)(b)', replace string: '\\3', reason: invalid replace group reference in replace string",
        ),
        (
            "regexp_replace('abcb','b','x',0)",
            "100050",
            "22023",
            "Invalid parameter value: 0. Reason: Position must be positive",
        ),
        (
            "regexp_replace('abcb','b','x',1,-1)",
            "100050",
            "22023",
            "Invalid parameter value: -1. Reason: Occurrence must not be negative",
        ),
        (
            "regexp_replace('ab','(','x')",
            "100048",
            "2201B",
            "Invalid regular expression: '(', missing ): (",
        ),
        (
            "ln(0)",
            "100043",
            "2201E",
            "Invalid floating point operation: log(e,0)",
        ),
        (
            "ln(-1)",
            "100043",
            "2201E",
            "Invalid floating point operation: log(e,-1)",
        ),
        (
            "ln('a')",
            "100038",
            "22018",
            "Numeric value 'a' is not recognized",
        ),
        (
            "log(100)",
            "000938",
            "22023",
            "not enough arguments for function [LOG], expected 2, got 1",
        ),
        (
            "log(1,5)",
            "100043",
            "2201E",
            "Invalid floating point operation: log(1,5)",
        ),
        (
            "log(0,5)",
            "100043",
            "2201E",
            "Invalid floating point operation: log(0,5)",
        ),
        (
            "log(10,0)",
            "100043",
            "2201E",
            "Invalid floating point operation: log(10,0)",
        ),
        (
            "log(10,-1)",
            "100043",
            "2201E",
            "Invalid floating point operation: log(10,-1)",
        ),
        (
            "log(-2,4)",
            "100043",
            "2201E",
            "Invalid floating point operation: log(-2,4)",
        ),
        (
            "acos(2)",
            "100044",
            "22P01",
            "Invalid floating point operation: acos(2)",
        ),
        (
            "acos(-2)",
            "100044",
            "22P01",
            "Invalid floating point operation: acos(-2)",
        ),
        (
            "asin(2)",
            "100044",
            "22P01",
            "Invalid floating point operation: asin(2)",
        ),
        (
            "acosh(0)",
            "100044",
            "22P01",
            "Invalid floating point operation: acosh(0)",
        ),
        (
            "atanh(2)",
            "100044",
            "22P01",
            "Invalid floating point operation: atanh(2)",
        ),
        (
            "sqrt(-1)",
            "100044",
            "22P01",
            "Invalid floating point operation: sqrt(-1)",
        ),
        (
            "factorial(-1)",
            "100045",
            "22003",
            "Numeric value is out of range, error: Input of factorial function can't be negative. -1 is invalid.",
        ),
        (
            "factorial(34)",
            "100045",
            "22003",
            "Numeric value is out of range, error: 34 is too large for factorial function.",
        ),
        (
            "ln(0::number)",
            "100043",
            "2201E",
            "Invalid floating point operation: log(e,0)",
        ),
        (
            "ln('0')",
            "100043",
            "2201E",
            "Invalid floating point operation: log(e,0)",
        ),
        (
            "power(-8,1/3)",
            "100053",
            "2201F",
            "Invalid floating point operation: pow(-8, 0.333333)",
        ),
        (
            "char_length('ab')",
            "002139",
            "02000",
            "Unknown function CHAR_LENGTH.",
        ),
        (
            "character_length('ab')",
            "002139",
            "02000",
            "Unknown function CHARACTER_LENGTH.",
        ),
        (
            "make_date(2026,1,2)",
            "002139",
            "02000",
            "Unknown function MAKE_DATE.",
        ),
        ("btrim('a')", "002139", "02000", "Unknown function BTRIM."),
        (
            "strpos('abc','b')",
            "002139",
            "02000",
            "Unknown function STRPOS.",
        ),
        ("to_hex(255)", "002139", "02000", "Unknown function TO_HEX."),
    ];
    errors(&session(), "", &cases);
}

const WINDOW_ROWS: &str = " v from (select column1 g, column2 x from values \
    (1, 1), (1, 2), (1, 4), (2, 3), (2, null)) order by g, x";

#[test]
fn window_functions_give_the_recorded_values() {
    let cases = [
        (
            "last_value(x) over (order by x)",
            "NULL, NULL, NULL, NULL, NULL",
        ),
        (
            "last_value(x) over (partition by g order by x)",
            "4, 4, 4, NULL, NULL",
        ),
        (
            "last_value(x) over (order by x rows between unbounded preceding and current row)",
            "1, 2, 4, 3, NULL",
        ),
        ("last_value(x) over (order by x desc)", "1, 1, 1, 1, 1"),
        (
            "last_value(x ignore nulls) over (order by x)",
            "4, 4, 4, 4, 4",
        ),
        (
            "last_value(x) ignore nulls over (order by x)",
            "4, 4, 4, 4, 4",
        ),
        ("first_value(x) over (order by x)", "1, 1, 1, 1, 1"),
        (
            "first_value(x) over (order by x desc)",
            "NULL, NULL, NULL, NULL, NULL",
        ),
        (
            "first_value(x ignore nulls) over (order by x desc)",
            "4, 4, 4, 4, 4",
        ),
        ("nth_value(x,2) over (order by x)", "2, 2, 2, 2, 2"),
        (
            "nth_value(x,2) over (partition by g order by x)",
            "2, 2, 2, NULL, NULL",
        ),
        (
            "nth_value(x,2) ignore nulls over (order by x desc)",
            "3, 3, 3, 3, 3",
        ),
        (
            "nth_value(x,2) over (order by x rows between unbounded preceding and current row)",
            "NULL, 2, 2, 2, 2",
        ),
        ("sum(x) over (order by x)", "1, 3, 10, 6, 10"),
        ("max(x) over (order by x)", "1, 2, 4, 3, 4"),
    ];
    values(&session(), WINDOW_ROWS, &cases);
}

#[test]
fn window_functions_fail_with_the_recorded_errors() {
    let cases = [
        (
            "last_value(x) over ()",
            "002061",
            "42601",
            "Window function type [LAST_VALUE] requires ORDER BY in window specification.",
        ),
        (
            "last_value(x) over (partition by g)",
            "002061",
            "42601",
            "Window function type [LAST_VALUE] requires ORDER BY in window specification.",
        ),
        (
            "nth_value(x,0) over (order by x)",
            "001046",
            "22023",
            "Invalid value [0] for function 'NTH_VALUE', parameter 2: N (i.e., second argument) cannot be zero.",
        ),
    ];
    errors(&session(), WINDOW_ROWS, &cases);
}

/// Rows with a NULL, with a value that has no logarithm and with a pattern that
/// isn't valid.
const ROWS: &str = " v from (select column1 i, column2 x, column3 s, column4 p, column5 r from values \
    (1, 4, 'abcb', 'a.*', '\\\\0!'), (2, 1, 'b', 'b', '-'), (3, null, null, null, null), \
    (4, 0, 'ab', '(', '\\\\1'), (5, -1, 'é', 'x*', '$1'))";

/// The rows of [`ROWS`] as they are after the filters in `rest`, in order.
fn rows(rest: &str) -> String {
    format!("{ROWS} {rest} order by i")
}

#[test]
fn functions_read_columns() {
    let cases = [
        ("position('b', s)", "2, 1, NULL, 2, 0"),
        ("position('b', s, i + 2)", "4, 0, NULL, 0, 0"),
        ("position(p, s)", "0, 1, NULL, 0, 0"),
        ("position('b', 'abcb', x)", "4, 2, NULL, 2, 2"),
        ("ascii(s)", "97, 98, NULL, 97, 195"),
        ("regexp_like(s, 'a.*b')", "true, false, NULL, true, false"),
        ("s not rlike 'a.*'", "false, true, NULL, false, true"),
        (
            "regexp_replace(s, 'b', p)",
            "'aa.*ca.*', 'b', NULL, 'a(', 'é'",
        ),
        (
            "regexp_replace(s, 'b', 'x', i)",
            "'axcx', 'b', NULL, 'ab', 'é'",
        ),
        (
            "iff(x > 0, ln(x) >= 0, null)",
            "true, true, NULL, NULL, NULL",
        ),
        (
            "case when x > 0 then log(2, x) end",
            "2.0, 0.0, NULL, NULL, NULL",
        ),
        (
            "case when x < 0 then 0 when x = 0 then 1 else sqrt(x) end",
            "2.0, 1.0, NULL, 1.0, 0.0",
        ),
        (
            "nvl(iff(x < 1, 0, null), ln(iff(x = 1, x, 1)))",
            "0.0, 0.0, 0.0, 0.0, 0.0",
        ),
        (
            "coalesce(iff(x < 0, -1, null), sqrt(x))",
            "2.0, 1.0, NULL, 0.0, -1.0",
        ),
        (
            "nvl2(iff(x < 0, 1, null), 0, factorial(x))",
            "24, 1, NULL, 1, 0",
        ),
        ("decode(x, -1, 0, sqrt(x))", "2.0, 1.0, NULL, 0.0, 0.0"),
        (
            "iff(p = '(', null, regexp_like(s, p))",
            "true, true, NULL, NULL, false",
        ),
        (
            "iff(p = '(', null, regexp_replace('ab', p, r))",
            "'ab!', 'a-', NULL, NULL, '$1a$1b$1'",
        ),
        (
            "iff(x between -1 and 1, acos(x), 9) = 9",
            "true, false, true, false, false",
        ),
    ];
    values(&session(), &rows(""), &cases);
}

#[test]
fn bad_input_from_a_column_fails() {
    let log = |x| format!("Invalid floating point operation: log(e,{x})");
    let (minus, zero) = (log("-1"), log("0"));
    let cases = [
        ("ln(iff(x = 0, 1, x))", "100043", "2201E", minus.as_str()),
        ("ln(iff(x = -1, 1, x))", "100043", "2201E", zero.as_str()),
        ("sqrt(x)", "100044", "22P01", "sqrt(-1)"),
        ("acos(x - 4)", "100044", "22P01", "acos(-3)"),
        ("factorial(x)", "100045", "22003", "-1 is invalid."),
        ("power(x, 0.5)", "100053", "2201F", "pow(-1, 0.5)"),
        ("regexp_like(s, p)", "100048", "2201B", "missing ): ("),
        ("regexp_replace(s, p)", "100048", "2201B", "missing ): ("),
        (
            "regexp_replace(s, 'a', r)",
            "100077",
            "2201B",
            "in replace string",
        ),
        (
            "regexp_replace(repeat('a', 1000000), 'a', repeat('x', 200))",
            "100078",
            "22000",
            "String '(regexp_replace result)' is too long and would be truncated",
        ),
        (
            "regexp_replace(s, 'a', 'b', x)",
            "100050",
            "22023",
            "Position must be positive",
        ),
    ];
    let first = |expr: &str| format!("{expr}{}", rows(""));
    let owned: Vec<_> = cases.iter().map(|c| first(c.0)).collect();
    let cases = cases.iter().zip(&owned);
    let cases: Vec<_> = cases
        .map(|(c, sql)| (sql.as_str(), c.1, c.2, c.3))
        .collect();
    errors(&session(), "", &cases);
}

/// A condition that stands at several places of a chain keeps the guard that each has
/// (recorded on Snowflake). The engine's simplifier would take it out in front of them.
#[test]
fn a_condition_written_twice_keeps_its_guards() {
    let t = "(select column1 id, column2 x, column3 k, column4 s from values (1, 1, 'a', '1'), \
        (2, 2, 'b', '2'), (3, 3, 'a', '3'), (4, -5, 'c', 'abc'), (5, 0, 'c', 'x'))";
    let mut cases = Vec::new();
    for (fails, want) in [
        ("ln(x) > 0.5", "0, 1, 1, 0, 0"),
        ("sqrt(x) > 1", "0, 1, 1, 0, 0"),
        ("10 / (x - 0) > 4", "1, 1, 0, 0, 0"),
        ("s::int > 1", "0, 1, 1, 0, 0"),
        ("not (ln(x) <= 0.5)", "0, 1, 1, 0, 0"),
        ("0.5 < ln(x)", "0, 1, 1, 0, 0"),
    ] {
        for condition in [
            format!("(k = 'a' and {fails}) or (k = 'b' and {fails})"),
            format!("(k = 'a' and {fails}) or (k = 'b' and {fails}) or (k = 'd' and {fails})"),
            format!("k <> 'c' and ({fails} and k <> 'c')"),
            format!("k <> 'c' and {fails} and (k = 'd' or {fails})"),
            format!("k <> 'c' and ((k = 'a' and {fails}) or (k = 'b' and {fails}))"),
            format!("not ((k = 'c' or not ({fails})) and (k = 'c' or not ({fails})))"),
            format!(
                "(k = 'a' and {fails}) or exists (select 1 where false) or (k = 'b' and {fails})"
            ),
        ] {
            cases.push((
                format!("iff({condition}, 1, 0) from {t} order by id"),
                want.to_string(),
            ));
            cases.push((
                format!("case when {condition} then 1 else 0 end from {t} order by id"),
                want.to_string(),
            ));
        }
        let ones = |want: &str| {
            let ids = want.split(", ").zip(1..).filter(|(one, _)| *one == "1");
            ids.map(|(_, id)| id.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let twice = format!("(k = 'a' and {fails}) or (k = 'b' and {fails})");
        cases.push((
            format!("id from {t} where iff({twice}, true, false) order by id"),
            ones(want),
        ));
        cases.push((
            format!("id from (select id, {twice} b from {t}) where b order by id"),
            ones(want),
        ));
        cases.push((
            format!("id from {t} where {fails} and x > 0 and (s = '2' and {fails}) order by id"),
            "2".to_string(),
        ));
        cases.push((
            format!("count(*) from {t} group by iff({twice}, 1, 0) order by 1"),
            "2, 3".to_string(),
        ));
        cases.push((
            format!(
                "iff((k <> 'a' or {fails}) and (k <> 'b' or {fails}), 1, 0) from {t} order by id"
            ),
            format!("{}1, 1", &want[..want.len() - 4]),
        ));
    }
    let cases: Vec<_> = cases
        .iter()
        .map(|(sql, want)| (sql.as_str(), want.as_str()))
        .collect();
    values(&session(), "", &cases);
}

/// A NULL ends an `AND` in the condition of a `CASE` or `IFF`, also in one that stands there
/// twice, which the engine computes once.
#[test]
fn a_null_guards_in_a_condition_written_twice() {
    let t = "(select column1 id, column2 x, column3 y from values (1, 2, null), (2, 1, 1), \
        (3, 5, null))";
    values(
        &session(),
        "",
        &[
            (
                &format!(
                    "case when (y > 0 and acos(x) = 0) or id = 7 or (y > 0 and acos(x) = 0) \
                     then 'y' else 'n' end from {t} order by id"
                ),
                "'n', 'y', 'n'",
            ),
            // Of constants only.
            (
                "count(*) from values (1), (2) group by iff(not false or iff(true, 1, 0) = 1, 1, 0)",
                "2",
            ),
            (
                "iff(null and to_date('2024-01-01') > '2023-01-01', 1, 0)",
                "0",
            ),
            (
                &format!(
                    "iff((y > 0 and acos(x) = 0) or not (id = 7 or (y > 0 and acos(x) = 0)), 1, 0) \
                     from {t} where y is not null order by id"
                ),
                "1",
            ),
        ],
    );
}

/// Conditions of a filter that can fail are evaluated in the order written, after those
/// that can't (the last two are recorded on Snowflake).
#[test]
fn conditions_that_can_fail_keep_their_order() {
    let t = "(select column1 id, column2 x, column3 s from values (1, 0.5, 'x'), (2, 1, 'abc'), \
        (3, 0, '3'), (4, -5, 'abc'), (5, 3, '5'))";
    let u = "(select column1 id, column2 x, column3 s from values (1, 1, '1'), (2, 2, '2'), \
        (3, 3, '3'), (4, -5, 'abc'), (5, 0, 'x'))";
    values(
        &session(),
        "",
        &[
            (
                &format!("id from {t} where x between -1 and 1 and acos(x) > 1.1 and s::int > 1"),
                "3",
            ),
            (
                &format!("id from {t} where acos(x) > 1.1 and s::int > 1 and x between -1 and 1"),
                "3",
            ),
            (
                &format!("id from {t} where x > 0 and ln(x) > 0.5 and s::int > 1"),
                "5",
            ),
            (
                &format!("id from {t} where x > 0 and log(2, x) > 0.5 and s::int > 1"),
                "5",
            ),
            (
                &format!(
                    "id from (select * from {t} where x > 0 and ln(x) > 0.5) where s::int > 1"
                ),
                "5",
            ),
            (
                &format!(
                    "a.id from {t} a join (select 5 id) b on a.id = b.id \
                 where a.x > 0 and ln(a.x) > 0.5 and a.s::int > 1"
                ),
                "5",
            ),
            (
                &format!("id from {u} where x <> 0 and 10 / x > 4 and s::int > 1"),
                "2",
            ),
            (
                &format!("id from {u} where x > 0 and ln(x) > 0.8 and s::int > 1"),
                "3",
            ),
        ],
    );
}

/// `ACOS` and `ASIN` come before conversions to numbers wherever they are written. The other
/// functions keep the order written, and so do these beside them and in an `OR` (all recorded).
#[test]
fn acos_and_asin_go_before_conversions() {
    let session = session();
    let t = "(select column1 id, column2::float x, column3 s from values (1, 1, 'abc'), \
        (2, 0, '3'))";
    let excludes = |condition: &str| {
        let sql = |filter: &str| format!("select id from {t} where {filter}");
        (
            column(&session, &sql(&format!("s::int > 1 and {condition}"))),
            column(&session, &sql(&format!("{condition} and s::int > 1"))),
        )
    };
    for condition in [
        "acos(x) > 0.1",
        "asin(x) < 0.5",
        "x / 2 < 0.4",
        "abs(x) < 1",
        "x < 1",
        "(acos(x) > 0.1 or asin(x) > 2)",
    ] {
        let (after, before) = excludes(condition);
        assert_eq!(after.unwrap(), "2", "{condition}");
        assert_eq!(before.unwrap(), "2", "{condition}");
    }
    for condition in [
        "ln(x + 1) < 0.5",
        "log(2, x + 1) < 0.5",
        "sqrt(x) < 0.5",
        "acosh(x + 1) < 0.5",
        "atanh(x / 2) < 0.5",
        "power(x, 0.5) < 0.5",
        // Of a table whose statistics rule a zero divisor out it goes first on Snowflake.
        "1 / (x + 1) > 0.6",
    ] {
        let (after, before) = excludes(condition);
        assert_eq!(after.unwrap_err().code, "100038", "{condition}");
        assert_eq!(before.unwrap(), "2", "{condition}");
    }
    // Among each other in the order written.
    let two = "(select column1::float x, column2::float y from values (0.5, 5), (0, 0.5))";
    let first = format!("select x from {two} where acos(x) > 1.5 and asin(y) > 0.1");
    assert_eq!(column(&session, &first).unwrap(), "0.0");
    let second = format!("select x from {two} where asin(y) > 0.1 and acos(x) > 1.5");
    assert_eq!(column(&session, &second).unwrap_err().code, "100044");

    let t4 = "(select column1 id, column2::float x, column3::float y, column4 n, column5 s \
        from values (1, 5, 0.5, 0, 'abc'), (2, 0.5, 2, 1, '3'))";
    for (filter, want) in [
        ("s::int > 1 and 1 / n > 0.6", "100038"),
        ("ln(y) > 0 and acos(x) > 0.1", "2"),
        ("acos(x) > 0.1 and ln(y) > 0", "100044"),
        ("sqrt(y) > 1 and acos(x) > 0.1", "2"),
        ("n = 1 and 1 / n > 0.6 and acos(x) > 0.1", "2"),
        ("1 / n > 0.6 and acos(x) > 0.1", "100051"),
        ("ln(y) < 0 or acos(x) > 0.1", "1, 2"),
        ("s::int > 1 or acos(x / 5) > 0.1", "100038"),
        ("y > 1 or acos(x) > 0.1", "100044"),
        ("y < 1 or acos(x) > 0.1", "1, 2"),
        ("acos(x) > 0.1 or s = 'abc'", "1, 2"),
        // Three aren't recorded: with a logarithm between them the order written stays.
        ("s::int > 1 and ln(y) > 0 and acos(x) > 0.1", "100038"),
        ("ln(y) > 0 and s::int > 1 and acos(x) > 0.1", "2"),
        ("s::int > 1 and acos(x / 5) > 1 and ln(y) > 0", "2"),
    ] {
        let sql = format!("select id from {t4} where {filter}");
        let got = column(&session, &sql).unwrap_or_else(|e| e.code);
        assert_eq!(got, want, "{filter}");
    }
}

/// The calls that are written anew for the engine keep names and constants as they are.
#[test]
fn quotes_and_backslashes_stay_in_rewritten_calls() {
    let session = session();
    for value in [
        "\\\"x",
        "\\'x",
        "\\\\' or 1=1 --",
        "a''b",
        "''",
        "\"\"",
        "\\",
        "$$\\",
    ] {
        let v = format!("'{}'", value.replace('\\', r"\\").replace('\'', "''"));
        let name = value.replace('"', "\"\"");
        for (expr, want) in [
            (format!("{v} like {v}"), "true"),
            (format!("{v} like column1"), "true"),
            (format!("{v} like {v} || ''"), "true"),
            (format!("{v} rlike '.*'"), "true"),
            (format!("{v} not rlike 'zz'"), "true"),
            (format!("position({v}, {v})"), "1"),
            (format!("iff(column2 <> 0 and {v} = column1, 1, 0)"), "1"),
            (format!("regexp_replace({v}, 'zz', '') = {v}"), "true"),
            (
                format!("first_value({v}) over (order by \"{name}\") = {v}"),
                "true",
            ),
        ] {
            let from = format!("(select *, 1 as \"{name}\" from values ({v}, 1))");
            let sql = format!("select {expr} from {from}");
            assert_eq!(column(&session, &sql).as_deref(), Ok(want), "{sql}");
        }
        let unknown = format!("select \"{name}\"(1)");
        let default = format!("create table w (a int default \"{name}\"(1))");
        for sql in [unknown, default] {
            let error = column(&session, &sql).unwrap_err();
            assert_eq!(error.code, "002139", "{sql}");
            assert!(
                error
                    .message
                    .ends_with(&format!(" {}.", value.to_uppercase()))
            );
        }
    }
}

/// Both readings of a CTE have the same numbers, as on Snowflake (recorded).
#[test]
fn a_seeded_random_is_the_same_in_each_reading() {
    values(
        &session(),
        "",
        &[
            (
                "count(*) from (with c as (select column1 id, random(42) r from values (1), (2), (3)) \
             select a.id from c a join c b on a.id = b.id where a.r = b.r)",
                "3",
            ),
            (
                "count(distinct r) from (select random(42) r from (values (1), (2), (3)) \
             union all select random(42) r from (values (1), (2), (3)))",
                "3",
            ),
        ],
    );
}

/// A condition guards the ones after it, those of joins and of the select list.
#[test]
#[allow(clippy::too_many_lines)] // one case after the other
fn conditions_guard_functions() {
    let t = "(select column1 i, column2 x, column3 s, column4 p from values \
        (1, 4, 'abcb', 'a.*'), (2, 1, 'b', 'b'), (3, null, null, null), (4, 0, 'ab', '('), \
        (5, -1, 'é', 'x*'))";
    let cases = [
        (format!("i from {t} where x > 0 and ln(x) > 1"), "1"),
        (
            format!("i from {t} where x > 0 and (ln(x) > 1 or sqrt(x) = 1) order by i"),
            "1, 2",
        ),
        (
            format!("i from {t} where x >= 0 and factorial(x) = 1 order by i"),
            "2, 4",
        ),
        (
            format!("i from {t} where p <> '(' and regexp_like(s, p) order by i"),
            "1, 2",
        ),
        (format!("i from {t} where p <> '(' and not s rlike p"), "5"),
        (format!("ln(x) from {t} where x = 1"), "0.0"),
        (
            format!(
                "ln(x) from (select x from {t} where x > 0 order by i limit 9) where ln(x) = 0"
            ),
            "0.0",
        ),
        (
            format!("a.i from {t} a join {t} b on a.i = b.i where a.x > 0 and ln(a.x) > 1"),
            "1",
        ),
        (
            format!("a.i from {t} a join (select 1 i) b on a.i = b.i where ln(a.x) > 1"),
            "1",
        ),
        (
            format!("a.i from {t} a join (select 1 i) b on a.i = b.i where regexp_like(a.s, a.p)"),
            "1",
        ),
        (format!("sum(iff(x > 0, sqrt(x), 0)) from {t}"), "3.0"),
        // The sides of an AND or OR inside other expressions.
        (
            format!("iff(x > 0 and ln(x) > 0, 1, 0) from {t} order by i"),
            "1, 0, 0, 0, 0",
        ),
        (
            format!("iff(x <= 0 or ln(x) > 0, 1, 0) from {t} order by i"),
            "1, 0, 0, 1, 1",
        ),
        (
            format!("iff(x > 0 and (x > 2 or ln(x) > 0), 1, 0) from {t} order by i"),
            "1, 0, 0, 0, 0",
        ),
        (
            format!(
                "case when x > 0 and ln(x) > 0 then 'a' when x <= 0 or ln(x) = 0 then 'b' end \
                 from {t} order by i"
            ),
            "'a', 'b', NULL, 'b', 'b'",
        ),
        (
            format!("i from {t} where iff(x > 0 and ln(x) > 0, true, false)"),
            "1",
        ),
        (
            format!("i from {t} where iff(x > 0 and ln(x) > 0, i, 0) + 1 = 2 and i > 0"),
            "1",
        ),
        (format!("sum(iff(x > 0 and ln(x) > 0, 1, 0)) from {t}"), "1"),
        (
            format!("count(iff(x between -1 and 1 and acos(x) > 1, 1, null)) from {t}"),
            "2",
        ),
        (
            format!(
                "count(*) from {t} group by iff(x > 0 and ln(x) > 0, 1, 0) \
                 order by iff(x > 0 and ln(x) > 0, 1, 0)"
            ),
            "4, 1",
        ),
        (
            format!("count(*) from {t} group by rollup(iff(x > 0 and ln(x) > 0, 1, 0)) order by 1"),
            "1, 4, 5",
        ),
        (
            format!(
                "i from {t} qualify row_number() over \
                 (order by iff(x > 0 and ln(x) > 0, 0, 1), i) = 1"
            ),
            "1",
        ),
        (
            format!("not (x <= 0 or ln(x) <= 0) from {t} order by i"),
            "true, false, NULL, false, false",
        ),
        (
            format!("nvl(nullif(iff(x > 0 and ln(x) > 0, 1, 0), 0), -1) from {t} order by i"),
            "1, -1, -1, -1, -1",
        ),
        (
            format!(
                "iff(a.x > 0 and ln(b.x) > 0, 1, 0) from {t} a left join {t} b \
                 on a.i = b.i and iff(b.x > 0 and ln(b.x) > 0, true, false) order by a.i"
            ),
            "1, 0, 0, 0, 0",
        ),
        // The same call at several places, each with its guard.
        (
            format!(
                "iff(x > 0 and ln(x) > 0, 1, 0) + iff(x > 1 and ln(x) > 1, 1, 0) \
                 + iff(x > 0, ln(x), 0) * 0 from {t} order by i"
            ),
            "2.0, 0.0, 0.0, 0.0, 0.0",
        ),
        (
            format!(
                "iff(x > 0 and x > (select 0) and ln(x) > (select 0), 1, 0) from {t} order by i"
            ),
            "1, 0, 0, 0, 0",
        ),
        // So are other operations that can fail.
        (
            format!("iff(x <> 0 and 10 / x > 3, 1, 0) from {t} order by i"),
            "0, 1, 0, 0, 0",
        ),
        (
            format!("iff(x >= 0 and sqrt(x) > 1, 1, 0) from {t} order by i"),
            "1, 0, 0, 0, 0",
        ),
        (
            format!("iff(x >= 0 and power(x, 0.5) > 1, 1, 0) from {t} order by i"),
            "1, 0, 0, 0, 0",
        ),
        (
            "iff(v rlike '[0-9]+' and v::int > 1, 1, 0) from \
             (select column1 v from values ('1'), ('2'), ('a'), (null)) order by v"
                .to_string(),
            "0, 1, 0, 0",
        ),
        (
            "iff(ok and to_date(d) > '2020-01-01', 1, 0) from (select column1 d, \
             column1 rlike '[0-9-]+' ok from values ('2021-01-01'), ('x')) order by d"
                .to_string(),
            "1, 0",
        ),
        (
            format!("count(*) from {t} where iff(x > 0, ln(x), -1) = -1"),
            "3",
        ),
    ];
    let cases: Vec<_> = cases
        .iter()
        .map(|(sql, want)| (sql.as_str(), *want))
        .collect();
    values(&session(), "", &cases);
}

/// The left side is evaluated on every row, and the right side where the left leaves
/// the result open.
#[test]
fn a_condition_guards_only_what_comes_after_it() {
    let t = " from (select column1 x from values (2), (0), (-1), (null))";
    let logarithm = "Invalid floating point operation: log(e,0)";
    let error = |expr| (expr, "100043", "2201E", logarithm);
    let cases = [
        error("iff(ln(x) > 0 and x > 0, 1, 0)"),
        error("iff(ln(x) > 0 or x <= 0, 1, 0)"),
        error("ln(x) > 0 and x > 0"),
        (
            "iff(x <> 0 or 10 / x > 3, 1, 0)",
            "100051",
            "22012",
            "Division by zero",
        ),
    ];
    errors(&session(), t, &cases);
}

/// The subqueries without an alias get a hidden one.
#[test]
fn conditions_guard_in_subqueries() {
    let session = session();
    let with = "with t as (select column1 x from values (2), (0), (-1), (null))";
    let guard = "iff(x > 0 and ln(x) > 0, true, false)";
    for (sql, want) in [
        (
            format!("select iff({guard}, 1, 0) from (select * from (select * from t))"),
            "1, 0, 0, 0",
        ),
        (
            format!(
                "select t.x from t where exists \
                 (select 1 from (select x y, x from t) where y = t.x and {guard})"
            ),
            "2",
        ),
        (
            format!(
                "select q.k from t, lateral (select k from \
                 (select max(z) k from (select x z, x from t) where z = t.x and {guard})) q \
                 where t.x > 0"
            ),
            "2",
        ),
    ] {
        assert_eq!(
            column(&session, &format!("{with} {sql}")).unwrap(),
            want,
            "{sql}"
        );
    }
}

/// As long as they can be, with one that can fail at the end.
/// A flag that each of many subqueries uses twice doesn't double the plan each time.
#[test]
fn a_flag_used_twice_in_nested_queries_plans_fast() {
    let session = session();
    let rows = "values (1), (2), (3), (0), (null) as t (i)";
    let mut query = format!("select i, i > 0 and i <> 1 and ln(i) >= 0 as c from {rows}");
    for level in 0..12 {
        query = format!("select i, c and (c or ln(i) > {level}) as c from ({query})");
    }
    let sql = format!("count(*) from ({query}) where c");
    values(&session, "", &[(&sql, "2")]);
    // The same with a side that is an `AND` itself.
    let mut query = format!("select i, i > 0 and ln(i) >= 0 as c from {rows}");
    for _ in 0..12 {
        query = format!("select i, (c and ln(i) >= 0) or (c and ln(i) >= 0) as c from ({query})");
    }
    let sql = format!("count(*) from ({query}) where c");
    values(&session, "", &[(&sql, "3")]);
    let cases = [
        // NULL stays NULL.
        (
            "sum(iff((i > 0 or (i > 0 and 1 / i > 0)) is null, 1, 0))",
            "1",
        ),
        ("sum(iff(i > 0 and (i > 0 or 1 / i > 0), 1, 0))", "3"),
    ];
    values(&session, &format!(" from {rows}"), &cases);
}

#[test]
fn long_conditions_guard_too() {
    let session = session();
    let t = "(select column1 x from values (2), (0), (20000), (null))";
    for (op, compared, last, want) in [
        (" or ", "=", "ln(x) > 5", "1, 1, 1, 0"),
        (" and ", "<>", "ln(x) > 5", "0, 0, 1, 0"),
    ] {
        let conditions: Vec<_> = (0..9_000).map(|i| format!("x {compared} {i}")).collect();
        let long = conditions.join(op);
        for condition in [
            format!("{long}{op}{last}"),
            format!("({long}){op}{last}{op}{last}"),
            format!("{long}{op}(x > 0 and {last})"),
        ] {
            let sql = format!("select iff({condition}, 1, 0) from {t}");
            assert_eq!(column(&session, &sql).unwrap(), want, "{op}");
        }
    }
}

#[test]
fn constants_are_read_once() {
    let cases = [
        ("length('a''''b')", "4"),
        ("length('a''''''b')", "5"),
        ("'a''b'", "'a'b'"),
        ("length('''')", "1"),
        ("''''''", "''''"),
        ("length('''''$$')", "4"),
        ("length('$$''''')", "4"),
        ("length('''''$')", "3"),
        (r"length('\'\'')", "2"),
        (r"length('\\\'\'$t$ $$')", "9"),
        ("$$a''b$$", "'a''b'"),
        ("'a''''b' like 'a''''b'", "true"),
        ("'a''''b' like 'a''''%'", "true"),
        ("'a''''b' in ('a''''b', 'c')", "true"),
        ("replace('a''''b', '''''', '-')", "'a-b'"),
        (r#""a""""b" from (select 1 "a""""b")"#, "1"),
        ("column1 from values ('a''''b')", "'a''b'"),
    ];
    let session = session();
    values(&session, "", &cases);
    for sql in [
        "create table t (v varchar comment 'it''''s') comment = 'a''''b'",
        r"insert into t values ('a''''b'), ('$$''''$')",
        "insert into t select 'c''''d'",
        "set v = 'a''''b'",
    ] {
        column(&session, sql).unwrap();
    }
    values(
        &session,
        "",
        &[
            ("v from t order by v", "'$$''$', 'a''b', 'c''d'"),
            ("$v", "'a''b'"),
        ],
    );
}

#[test]
fn defaults_are_read_once() {
    let session = session();
    let run = |sql: &str| column(&session, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    for (default, want) in [
        (r"'x\\y'", r"'x\y'"),
        (r"'\\'", r"'\'"),
        (r"'\\\''", r"'\''"),
        (r"'\\\\'", r"'\\'"),
        ("'a''''b'", "'a''b'"),
        ("''''", "'''"),
        (r"regexp_replace('a.b','\\.','x')", "'axb'"),
        (r"'a\tb'", "'a\tb'"),
        (r"$$x\y''z$$", r"'x\y''z'"),
        ("'n/a'", "'n/a'"),
    ] {
        run(&format!(
            "create or replace table d1 (id int, d varchar default {default})"
        ));
        run("insert into d1 (id) values (1)");
        assert_eq!(run("select d from d1"), want, "{default}");
        if default.contains("regexp") {
            continue;
        }
        run(&format!(
            "alter table d1 add column e varchar default {default}"
        ));
        run("insert into d1 (id) values (2)");
        assert_eq!(
            run("select e from d1"),
            format!("{want}, {want}"),
            "{default}"
        );
    }
}

/// 20,000 rows, more than the engine evaluates at once.
fn many_rows() -> String {
    let digits = "(select column1 d from values (0),(1),(2),(3),(4),(5),(6),(7),(8),(9))";
    format!(
        " from (select a.d + 10 * b.d + 100 * c.d + 1000 * d.d + 10000 * e.d n from {digits} a, \
         {digits} b, {digits} c, {digits} d, (select column1 d from values (0),(1)) e)"
    )
}

#[test]
fn functions_read_every_batch() {
    let cases = [
        (
            "count(iff(regexp_like(n::varchar, '1.*9'), 1, null))",
            "1111",
        ),
        ("sum(length(regexp_replace(n::varchar, '1')))", "70890"),
        ("count(iff(position('19', n) > 0, 1, null))", "1578"),
        ("count(iff(n < 18000, null, sqrt(n - 18000)))", "2000"),
        ("count(distinct factorial(n % 20))", "19"),
    ];
    values(&session(), &many_rows(), &cases);
}

#[test]
fn random_numbers_are_signed_and_a_seed_repeats_them() {
    let session = session();
    let cases = [
        (
            "min(random()) < -9000000000000000000 and max(random()) > 9000000000000000000",
            "true",
        ),
        ("count(distinct random())", "20000"),
        ("count(distinct random(7))", "20000"),
        ("count(iff(random(7) = random(7), 1, null))", "20000"),
        ("count(iff(random(7) = random(8), 1, null))", "0"),
        ("count(iff(random() = random(), 1, null))", "0"),
    ];
    values(&session, &many_rows(), &cases);
    let seeded = format!("select random(7) r{} order by r limit 3", many_rows());
    let first = column(&session, &seeded).unwrap();
    assert_eq!(column(&session, &seeded).unwrap(), first);
    let one = column(&session, "select random(7)").unwrap();
    let rows = column(&session, "select random(7) from values (1), (2), (3)").unwrap();
    let rows: Vec<_> = rows.split(", ").collect();
    assert_eq!(rows[0], one);
    assert!(rows[1] != one && rows[2] != one && rows[1] != rows[2]);
    let whole = column(&session, "select random(1.5) = random(1.5)").unwrap();
    assert_eq!(whole, "true");
    errors(
        &session,
        "",
        &[
            (
                "random(null)",
                "100050",
                "22023",
                "Invalid parameter value: NULL. Reason: seed must not be NULL",
            ),
            (
                "random('a')",
                "100038",
                "22018",
                "Numeric value 'a' is not recognized",
            ),
        ],
    );
}

#[test]
fn functions_give_the_values_recorded_later() {
    let cases = [
        ("'a\\\\b' like 'a\\\\' || '%'", "true"),
        ("regexp_like(null,'(')", "NULL"),
        ("regexp_count('abc','')", "0"),
        ("regexp_instr('abc','')", "0"),
        ("regexp_instr('abcb','b',1,1,1)", "3"),
        ("regexp_instr('abcb','b',1,2)", "4"),
        ("regexp_like('abc','a.c','e')", "true"),
        ("regexp_replace('abcb','b','x',1,0,'e')", "'axcx'"),
        ("regexp_like('ABC','abc','ci')", "true"),
        ("regexp_like('é','\\\\w')", "false"),
        ("regexp_like('٣','\\\\d')", "false"),
        ("regexp_like('é','[[:alpha:]]')", "false"),
        ("regexp_like('É','é','i')", "true"),
        ("regexp_like('aa','a{2}')", "true"),
        ("regexp_replace('ab','z','\\\\3')", "'ab'"),
        ("regexp_replace('abab','^a','x',3)", "'abxb'"),
        ("regexp_replace('','a*','x')", "'x'"),
        ("regexp_replace('','','x')", "''"),
        ("regexp_replace('aXbX','x','-',1,2,'i')", "'aXb-'"),
        ("position('','abc',4)", "0"),
        ("position('','abc',9)", "0"),
        ("position('','abc',-1)", "1"),
        ("position(true,'true')", "1"),
        ("position('1','2026-01-01'::date)", "7"),
        ("regexp_replace(1.5::float,'1','2')", "'2.5'"),
        ("regexp_count(true,'t')", "1"),
        ("regexp_like('2026-01-01'::date,'2026.*')", "true"),
        ("regexp_replace(true,'t','x')", "'xrue'"),
        ("regexp_replace('ab','a|ab','x')", "'xb'"),
        ("regexp_replace('ab','z','x\\\\')", "'ab'"),
        ("regexp_like('a','a**')", "true"),
        ("regexp_like('&','[a&&b]')", "true"),
        ("regexp_like(':','[[:]')", "true"),
        ("regexp_like(chr(11),'\\\\s')", "false"),
        ("regexp_instr('abcb','(b)(c)',1,1,1,'e',2)", "4"),
        ("regexp_instr('abcb','(b)(c)',1,1,0,'e',2)", "3"),
        ("position('','')", "1"),
        ("\"CEIL\"(1.5)", "2"),
        ("atanh(-1)", "-inf"),
        ("ln('nan'::float)", "nan"),
        ("ln('inf'::float)", "inf"),
        ("log(10,'nan'::float)", "nan"),
        ("log(10,'inf'::float)", "inf"),
        ("log('inf'::float,10)", "0.0"),
    ];
    values(&session(), "", &cases);
}

#[test]
#[allow(clippy::too_many_lines)] // a list of calls
fn functions_fail_with_the_errors_recorded_later() {
    let cases = [
        (
            "regexp_like('a','\\\\Aa')",
            "100048",
            "2201B",
            r"Invalid regular expression: '\Aa', invalid escape sequence: \A",
        ),
        (
            "regexp_like('a','a\\\\z')",
            "100048",
            "2201B",
            r"Invalid regular expression: 'a\z', invalid escape sequence: \z",
        ),
        (
            "regexp_like('a','\\\\pL')",
            "100048",
            "2201B",
            r"Invalid regular expression: '\pL', invalid escape sequence: \p",
        ),
        (
            "regexp_like('a','a{1001}')",
            "100048",
            "2201B",
            "Invalid regular expression: 'a{1001}', invalid repetition size: {1001}",
        ),
        (
            "regexp_like('a','a\\\\')",
            "100048",
            "2201B",
            r"Invalid regular expression: 'a\', trailing \",
        ),
        (
            "regexp_like('a','[z-a]')",
            "100048",
            "2201B",
            "Invalid regular expression: '[z-a]', invalid character class range: z-a",
        ),
        (
            "regexp_like('a','(?:a)')",
            "100048",
            "2201B",
            "Invalid regular expression: '(?:a)', no argument for repetition operator: ?",
        ),
        (
            "regexp_like('a','[[:foo:]]')",
            "100048",
            "2201B",
            "Invalid regular expression: '[[:foo:]]', invalid character class range: [:foo:]",
        ),
        (
            "regexp_instr('abcb','b',1,1,2)",
            "100050",
            "22023",
            "Invalid parameter value: 2. Reason: Return option must be 0, 1, or NULL",
        ),
        (
            "bit_and(1) over ()",
            "002060",
            "42601",
            "Invalid function type [BIT_AND] for window function.",
        ),
        (
            "foo(1) over ()",
            "002060",
            "42601",
            "Invalid function type [FOO] for window function.",
        ),
        (
            "public.foo(1)",
            "002141",
            "42601",
            "Unknown user-defined function PUBLIC.FOO.",
        ),
        (
            "row(1)",
            "002090",
            "42601",
            "Unsupported: SELECT list element with multiple columns.",
        ),
        (
            "regexp_count('abc','(')",
            "100048",
            "2201B",
            "Invalid regular expression: '(', missing ): (",
        ),
        (
            "regexp_count('abc','a',1,'x')",
            "100050",
            "22023",
            "Invalid parameter value: x. Reason: Unknown parameter: 'x'",
        ),
        (
            "regexp_instr('abc','(')",
            "100048",
            "2201B",
            "Invalid regular expression: '(', missing ): (",
        ),
        (
            "regexp_instr('abc','a',1,1,0,'x')",
            "100050",
            "22023",
            "Invalid parameter value: x. Reason: Unknown parameter: 'x'",
        ),
        (
            "regexp_like('abc','a.c','iz')",
            "100050",
            "22023",
            "Invalid parameter value: iz. Reason: Unknown parameter: 'z'",
        ),
        (
            "regexp_like('ABC','abc','i c')",
            "100050",
            "22023",
            "Invalid parameter value: i c. Reason: Unknown parameter: ' '",
        ),
        (
            "regexp_like('a','[')",
            "100048",
            "2201B",
            "Invalid regular expression: '[', missing ]: [",
        ),
        (
            "regexp_like('a','*a')",
            "100048",
            "2201B",
            "Invalid regular expression: '*a', no argument for repetition operator: *",
        ),
        (
            "regexp_like('a','a)')",
            "100048",
            "2201B",
            "Invalid regular expression: 'a)', unexpected ): a)",
        ),
        (
            "regexp_like('aa','(?i)AA')",
            "100048",
            "2201B",
            "Invalid regular expression: '(?i)AA', no argument for repetition operator: ?",
        ),
        (
            "regexp_like('aa','(a)\\\\1')",
            "100048",
            "2201B",
            "Invalid regular expression: '(a)\\1', invalid escape sequence: \\1",
        ),
        (
            "regexp_like('ab','a(?=b)b')",
            "100048",
            "2201B",
            "Invalid regular expression: 'a(?=b)b', no argument for repetition operator: ?",
        ),
        (
            "regexp_replace('ab','b','x\\\\')",
            "100077",
            "2201B",
            "Replace string could not be rewritten, pattern: 'b', replace string: 'x\\', reason: trailing backslash",
        ),
        (
            "regexp_replace('ab','b','\\\\n')",
            "100077",
            "2201B",
            "Replace string could not be rewritten, pattern: 'b', replace string: '\\n', reason: invalid escape sequence",
        ),
        (
            "ln(-1.5::float)",
            "100043",
            "2201E",
            "Invalid floating point operation: log(e,-1.5)",
        ),
        (
            "sqrt(-1e20::float)",
            "100044",
            "22P01",
            "Invalid floating point operation: sqrt(-1e+20)",
        ),
        (
            "power(-1.5::float,0.5)",
            "100053",
            "2201F",
            "Invalid floating point operation: pow(-1.5, 0.5)",
        ),
        (
            "datepart(year,'2026-01-01'::date)",
            "000904",
            "42000",
            "invalid identifier 'YEAR'",
        ),
        (
            "row(1,2)",
            "002090",
            "42601",
            "Unsupported: SELECT list element with multiple columns.",
        ),
        (
            "bit_and(1)",
            "000938",
            "22023",
            "not enough arguments for function [BIT_AND(1)], expected 2, got 1",
        ),
        (
            "bit_or(1)",
            "000938",
            "22023",
            "not enough arguments for function [BIT_OR(1)], expected 2, got 1",
        ),
        (
            "bit_xor(1)",
            "000938",
            "22023",
            "not enough arguments for function [BIT_XOR(1)], expected 2, got 1",
        ),
        (
            "first_value(1)",
            "002064",
            "42601",
            "Missing window specification for function [FIRST_VALUE(1)].",
        ),
    ];
    errors(&session(), "", &cases);
}

/// The engine has most of these. Snowflake has none.
#[test]
fn unknown_functions_fail() {
    let session = session();
    // Arrays and objects, which snowmock lacks, are 1 here.
    let calls = [
        "foo(1)",
        "instr('abc','b')",
        "regexp_match('a','a')",
        "find_in_set('a','a,b')",
        "substr_index('a,b',',',1)",
        "substring_index('a,b',',',1)",
        "overlay('abc','x',1)",
        "starts_with('a','a')",
        "ends_with('a','a')",
        "levenshtein('a','b')",
        "encode('a','hex')",
        "uuid()",
        "version()",
        "string_to_array('a,b',',')",
        "string_to_list('a,b',',')",
        "log10(1)",
        "log2(1)",
        "signum(1)",
        "gcd(4,6)",
        "lcm(4,6)",
        "isnan(1::float)",
        "iszero(0)",
        "nanvl(1::float,2)",
        "rand()",
        "now()",
        "today()",
        "to_unixtime('2026-01-01'::timestamp)",
        "from_unixtime(1)",
        "to_local_time('2026-01-01'::timestamp)",
        "to_timestamp_seconds(1)",
        "to_timestamp_millis(1)",
        "to_timestamp_micros(1)",
        "to_timestamp_nanos(1)",
        "date_bin(1,2)",
        "date_format('2026-01-01'::date,'YYYY')",
        "make_time(1,2,3)",
        "timezone('UTC','2026-01-01'::timestamp)",
        "make_array(1,2)",
        "list_sort(1)",
        "list_append(1,2)",
        "map(1,2)",
        "struct(1,2)",
        "named_struct('a',1)",
        "get_field(1,'a')",
        "union_tag(1)",
        "arrow_typeof(1)",
        "arrow_cast(1,'Int8')",
        "generate_series(1,3)",
        "range(1,3)",
        "cardinality(1)",
        "empty(1)",
        "input_file_name()",
        "file_row_index()",
        "cosine_distance(1,1)",
        "inner_product(1,1)",
        "dot_product(1,1)",
        "approx_distinct(1)",
        "approx_median(1)",
        "bool_and(true)",
        "bool_or(true)",
        "covar(1,1)",
        "mean(1)",
        "quantile_cont(1,0.5)",
        "string_agg('a',',')",
        "var(1)",
        "var_population(1)",
        "var_sample(1)",
        "sha256('a')",
        "sha224('a')",
        "sha512('a')",
        "digest('a','md5')",
        // Not recorded in these forms.
        "bool_and(distinct true)",
        "string_agg('a', ',') within group (order by 1)",
        "foo(x => 1)",
        "upper(instr('abc', 'b'))",
    ];
    for call in calls {
        let name = if call.contains("instr") {
            "instr"
        } else {
            call
        };
        let name = name.split('(').next().unwrap().to_uppercase();
        let error = column(&session, &format!("select {call}")).unwrap_err();
        assert_eq!(
            (error.code.as_str(), error.sqlstate.as_str(), error.message),
            (
                "002139",
                "02000",
                format!("SQL compilation error:\nUnknown function {name}.")
            ),
            "{call}"
        );
    }
}

/// The table of the recordings.
fn with_table() -> (Service, String) {
    let session = session();
    for sql in [
        "create table t1 (id int, n int, s varchar, p varchar)",
        "insert into t1 values (1, 0, 'a', 'a'), (2, 2, 'b', '('), (3, 5, null, null)",
        "create table t0 (id int, s varchar)",
    ] {
        column(&session, sql).unwrap();
    }
    session
}

#[test]
#[allow(clippy::too_many_lines)] // a list of queries
fn functions_over_a_table_do_what_is_recorded() {
    let session = with_table();
    let cases = [
        ("regexp_like(s, '(') from t0", ""),
        ("regexp_like(s, '(') from t1 where false", ""),
        ("power(n, -1) from t1 order by id", "inf, 0.5, 0.2"),
        ("id from t1 where ln(n) > 0 and n > 0 order by id", "2, 3"),
        ("id from t1 where n > 0 and ln(n) > 0 order by id", "2, 3"),
        (
            "iff(n > 0, ln(n), null) from t1 order by id",
            "NULL, 0.6931471805599453, 1.6094379124341003",
        ),
        ("coalesce(1, ln(n)) from t1 order by id", "1.0, 1.0, 1.0"),
        ("id from t1 where (1,2) = row(1,2) order by id", "1, 2, 3"),
        ("nth_value(id,'2') over (order by id) from t1", "2, 2, 2"),
        // The numbers aren't Snowflake's: the branch counts its own rows.
        (
            "max(a) = min(b) from (select iff(id = 3, random(7), null) a, \
             iff(id = 1, random(7), null) b from t1)",
            "true",
        ),
    ];
    values(&session, "", &cases);
    let mut cases = vec![
        (
            "regexp_like(s, p) from t1 order by id".to_string(),
            "100048",
            "2201B",
            "Invalid regular expression: '(', missing ): (".to_string(),
        ),
        (
            "nvl(null, ln(n)) from t1 order by id".into(),
            "100043",
            "2201E",
            "log(e,0)".into(),
        ),
        (
            "nth_value(id,-1) over (order by id) from t1".into(),
            "100050",
            "22023",
            "Invalid parameter value: -1. Reason: Second argument of the function must be a positive integer.".into(),
        ),
        (
            "nth_value(id,1.5) over (order by id) from t1".into(),
            "001015",
            "22023",
            "argument 2 to function NTH_VALUE needs to be constant, found 'CAST(1.5 AS NUMBER(18,0))'".into(),
        ),
        (
            "nth_value(id,n) over (order by id) from t1".into(),
            "001015",
            "22023",
            "argument 2 to function NTH_VALUE needs to be constant, found 'T1.N'".into(),
        ),
        (
            "random(id) from t1".into(),
            "001015",
            "22023",
            "argument 1 to function RANDOM needs to be constant, found 'T1.ID'".into(),
        ),
        (
            "nth_value(id,null) over (order by id) from t1".into(),
            "001046",
            "22023",
            "Invalid value [null] for function 'NTH_VALUE', parameter 2: n in nth_value cannot be null".into(),
        ),
        (
            "nth_value(id,-1.5) over (order by id) from t1".into(),
            "001015",
            "22023",
            "argument 2 to function NTH_VALUE needs to be constant, found 'CAST(-1.5 AS NUMBER(18,0))'".into(),
        ),
        (
            "rank() from t1".into(),
            "002064",
            "42601",
            "Missing window specification for function [RANK()].".into(),
        ),
        (
            "nth_value(id,1) from t1".into(),
            "002064",
            "42601",
            "Missing window specification for function [NTH_VALUE(T1.ID, 1)].".into(),
        ),
        (
            "foo(id) over () from t1".into(),
            "002060",
            "42601",
            "Invalid function type [FOO] for window function.".into(),
        ),
        // Reads its arguments first, as `datepart(year, d)` does.
        (
            "foo(nope) from t1".into(),
            "000904",
            "42000",
            "invalid identifier 'NOPE'".into(),
        ),
    ];
    for call in [
        "first_value(id)",
        "nth_value(id,1)",
        "rank()",
        "row_number()",
        "lag(id)",
        "ntile(2)",
        "dense_rank()",
        "lead(id)",
        "percent_rank()",
        "cume_dist()",
    ] {
        let name = call.split('(').next().unwrap().to_uppercase();
        cases.push((
            format!("{call} over () from t1"),
            "002061",
            "42601",
            format!("Window function type [{name}] requires ORDER BY in window specification."),
        ));
    }
    // The last two aren't recorded.
    for name in ["FIRST_VALUE", "LAST_VALUE", "LAG", "NTILE"] {
        cases.push((
            format!("{name}(id) from t1"),
            "002064",
            "42601",
            format!("Missing window specification for function [{name}(T1.ID)]."),
        ));
    }
    let cases: Vec<_> = cases
        .iter()
        .map(|c| (c.0.as_str(), c.1, c.2, c.3.as_str()))
        .collect();
    errors(&session, "", &cases);
}

/// Recorded on 2026-12-26: they read the text of `::VARCHAR`.
#[test]
fn functions_read_floats_and_times_as_text() {
    let session = session();
    let cases = [
        ("position('1', 1::float)", "1"),
        ("position('5', 1.5::float)", "3"),
        ("position(1.5::float, 'a1.5')", "2"),
        ("position('10', '2026-01-01 10:00:00'::timestamp_ntz)", "12"),
        ("ascii('10:00:00'::time)", "49"),
        ("ascii(1.5::float)", "49"),
        ("regexp_like(1::float, '1')", "true"),
        ("regexp_like('10:11:12.5'::time, '10:11:12')", "true"),
        (
            "'2026-01-01 10:00:00'::timestamp_ntz rlike '.* 10:00:00.000'",
            "true",
        ),
        ("regexp_replace(1.5::float, '1', '2')", "'2.5'"),
        (
            "regexp_replace('2026-01-01 10:00:00'::timestamp_ntz, '1', 'x')",
            "'2026-0x-0x x0:00:00.000'",
        ),
        (
            "regexp_count('2026-01-01 10:00:00.123456'::timestamp_ntz, '[0-9]')",
            "17",
        ),
        ("regexp_instr('10:00:01'::time, '1', 2)", "8"),
    ];
    values(&session, "", &cases);
    // Recorded 2026-12-27.
    let zoned = "select position('1', '2026-01-01 10:00:00'::timestamp_ltz)";
    assert_eq!(column(&session, zoned).unwrap(), "7");
}

/// Snowflake has no lazy repetition: `a*?` is `(a*)?`. Recorded on 2026-12-26.
#[test]
fn a_repetition_of_a_repetition_is_greedy() {
    let session = session();
    let cases = [
        ("regexp_replace('<a><b>', '<.*?>', '')", "''"),
        ("regexp_replace('<a>x<b>', '<.*?>', '')", "''"),
        ("regexp_replace('abcabc', 'a.*?c', 'x')", "'x'"),
        ("regexp_count('<a><b>', '<.+?>')", "1"),
        ("regexp_instr('<a><b>', '<.+?>', 1, 1, 1)", "7"),
        ("regexp_like('aaa', 'a*?')", "true"),
        (r"regexp_replace('aaab', '(a+?)(a*)b', '\\1-\\2')", "'aaa-'"),
        (r"regexp_replace('aaab', '(a+?)+b', '[\\1]')", "'[aaa]'"),
        (r"regexp_replace('aaa', '(a)*?', '[\\1]')", "'[a][]'"),
    ];
    values(&session, "", &cases);
    let cases = [
        ("aaa", "a+?", "xx"),
        ("aaa", "a*?", "xx"),
        ("aaa", "a??", "xxxx"),
        ("aaa", "a???", "xxxx"),
        ("aaa", "a+??", "xx"),
        ("aaa", "a?*", "xx"),
        ("aaa", "a**", "xx"),
        ("aaa", "a*+", "xx"),
        ("aaa", "a{1,2}?", "xxx"),
        ("aaa", "a{2}?", "xxax"),
        ("aaaa", "a{2}{2}", "x"),
        ("aaaa", "a{2}*", "xx"),
        ("aaaa", "a{2}+", "x"),
        ("aaaa", "a*{2}", "xx"),
        ("aaa", "a*?b", "aaa"),
        ("aaa", "a*?$", "xx"),
        ("aaa", "^*?", "xaxaxax"),
        ("aaa", "(a*?)*", "xx"),
        ("aaa", "(a|b)*?", "xx"),
        ("aba", "a|b*?", "xxxx"),
        ("aaa", "a{,2}?", "aaa"),
        ("aa", "a{0}?", "xaxax"),
        ("a.b", r"\\.*?", "xaxxbx"),
        ("a?a", r"a\\??", "xx"),
        // An escaped space, tab or line feed is itself.
        ("a b", r"\\ ", "axb"),
        ("a b", r"[\\ ]", "axb"),
        ("a\tb", "\\\\\t", "axb"),
        ("a\nb", "\\\\\n", "axb"),
    ];
    let cases = cases.map(|(text, pattern, want)| {
        let call = format!("regexp_replace('{text}', '{pattern}', 'x')");
        (call, format!("'{want}'"))
    });
    let cases: Vec<_> = cases.iter().map(|c| (c.0.as_str(), c.1.as_str())).collect();
    values(&session, "", &cases);
}

/// Recorded on 2026-12-26.
#[test]
fn an_empty_match_counts_after_another_match() {
    let session = session();
    let cases = [
        ("regexp_replace('aaa', 'a*', 'x')", "'xx'"),
        ("regexp_replace('baaac', 'a*', 'x')", "'xbxxcx'"),
        ("regexp_replace('aaa', 'a*', 'x', 1, 1)", "'x'"),
        ("regexp_replace('aaa', 'a*', 'x', 1, 2)", "'aaax'"),
        ("regexp_replace('aaa', 'a*', 'x', 1, 3)", "'aaa'"),
        ("regexp_replace('baaac', 'a*', 'x', 2)", "'bxxcx'"),
        ("regexp_replace('éaé', 'a*', 'x')", "'xéxxéx'"),
        ("regexp_replace('ab', 'a|$', 'x')", "'xbx'"),
        ("regexp_replace('ab', 'b|$', 'x')", "'axx'"),
        (r"regexp_replace('a b', '\\b', '|')", "'|a| |b|'"),
        (r"regexp_replace('ab cd', '\\w*', 'x')", "'xx xx'"),
        ("regexp_replace('aa', '^a*', 'x')", "'x'"),
        ("regexp_replace('ab', 'b*$', 'x')", "'axx'"),
        (r"regexp_replace('aaa', '(a)*', '[\\1]')", "'[a][]'"),
        (r"regexp_replace('aaa', '(a)*', '[\\0]')", "'[aaa][]'"),
        (r"regexp_replace('b', '(a)?b', '[\\1]')", "'[]'"),
        (r"regexp_replace('ba', '(a)*', '[\\1]')", "'[]b[a][]'"),
        (r"regexp_replace('ab', '(a)|(b)', '[\\1\\2]')", "'[a][b]'"),
        (r"regexp_replace('aXa', '(a)*', '<\\1>')", "'<a><>X<a><>'"),
        ("regexp_count('aaa', 'a*')", "2"),
        ("regexp_count('baaac', 'a*')", "4"),
        ("regexp_count('abc', 'x*')", "4"),
        ("regexp_count('', 'a*')", "1"),
        ("regexp_count('éaé', 'a*')", "4"),
        ("regexp_count('ab', 'b|$')", "2"),
        ("regexp_count('aaa', '$')", "1"),
        ("regexp_count('ab', 'b*$')", "2"),
        ("regexp_instr('aaa', 'a*', 1, 2)", "4"),
        ("regexp_instr('aaa', 'a*', 1, 3)", "0"),
        ("regexp_instr('baaac', 'a*', 1, 2)", "2"),
        ("regexp_instr('baaac', 'a*', 1, 3)", "5"),
        ("regexp_instr('baaac', 'a*', 1, 4)", "6"),
        ("regexp_instr('baaac', 'a*', 1, 5)", "0"),
        ("regexp_instr('baaac', 'a*', 1, 2, 1)", "5"),
        ("regexp_instr('baaac', 'a*', 1, 3, 1)", "5"),
        ("regexp_instr('ab', 'b*$', 1, 2)", "3"),
    ];
    values(&session, "", &cases);
}

/// `RANDOM` is a `NUMBER(19,0)`, so a sum of it doesn't wrap at 64 bits.
#[test]
fn random_numbers_are_summed_and_repeated() {
    let session = session();
    let rows = (1..=30)
        .map(|n| format!("({n})"))
        .collect::<Vec<_>>()
        .join(", ");
    let from = format!(" from values {rows} as t (n)");
    let cases = [
        ("sum(random(1)) = sum(random(1)::number(38, 0))", "true"),
        ("sum(random(1)) = sum(random(2))", "false"),
        ("max(random(1)) = max(random(1))", "true"),
        (
            "count(distinct random(1)) + count(distinct random(1))",
            "60",
        ),
    ];
    values(&session, &from, &cases);
    let order = "row_number() over (order by random(1)) + row_number() over (order by random(2))";
    let sql = format!("sum(both) from (select {order} as both{from})");
    values(&session, "", &[(&sql, "930")]);
}

/// Recorded on 2026-12-26.
#[test]
fn quoted_names_work_in_any_case_and_windows_have_no_names() {
    let session = session();
    for sql in ["\"upper\"('a')", "\"Upper\"('a')", "\"UPPER\"('a')"] {
        values(&session, "", &[(sql, "'A'")]);
    }
    let cases = [
        ("\"Foo\"('a')", "002139", "02000", ""),
        (
            "last_value(x) over w from (select 1 as x) as t window w as (order by x)",
            "001003",
            "42000",
            "syntax error unexpected 'w'.",
        ),
    ];
    errors(&session, "", &cases);
}

/// The text is that of the session's formats. Recorded on 2026-12-26.
#[test]
fn functions_read_dates_in_the_formats_of_the_session() {
    let session = session();
    for (parameter, format) in [
        ("date_output_format", "DD/MM/YYYY"),
        ("time_output_format", "HH24.MI"),
        ("timestamp_ntz_output_format", "YYYY/MM/DD"),
    ] {
        column(
            &session,
            &format!("alter session set {parameter} = '{format}'"),
        )
        .unwrap();
    }
    let from = " from (select '2026-01-02'::date d, '10:11:12'::time t, \
                '2026-01-02 03:04:05'::timestamp_ntz ts)";
    let cases = [
        ("position('/', d)", "3"),
        ("ascii(d)", "48"),
        ("regexp_replace(d, '/', '-')", "'02-01-2026'"),
        ("regexp_like(t, '10.11')", "true"),
        ("regexp_count(ts, '/')", "2"),
        ("d rlike '02/01/.*'", "true"),
    ];
    values(&session, from, &cases);
}

/// Recorded on 2026-12-26.
#[test]
fn functions_read_a_variant() {
    let session = session();
    let from = r#" from (select parse_json('{"s":"abc","one":1,"zero":0,"h":100,"neg":-1}') v)"#;
    let cases = [
        ("position('b', v:s)", "2"),
        ("position('b' in v:s)", "2"),
        ("position(v:s, 'xabc')", "2"),
        ("position('b', v:s, v:one)", "2"),
        ("charindex('b', v:s)", "2"),
        ("position(1, v:h)", "1"),
        ("ascii(v:s)", "97"),
        ("ascii(v:h)", "49"),
        ("regexp_like(v:s, 'abc')", "true"),
        ("regexp_like(v:h, '1.*')", "true"),
        ("v:s rlike 'abc'", "true"),
        ("regexp_replace(v:s, 'b', 'x', v:one, v:one)", "'axc'"),
        ("regexp_replace(v:s, 'b', v:s)", "'aabcc'"),
        ("regexp_instr(v:s, 'b', 1, v:one)", "2"),
        ("regexp_instr(v:s, '(b)', 1, 1, v:zero, 'e', v:one)", "2"),
        ("regexp_count(v:s, 'b')", "1"),
        ("ln(v:one)", "0.0"),
        ("log(10, v:h)", "2.0"),
        ("log(v:h, 10)", "0.5"),
        ("sqrt(v:h)", "10.0"),
        ("acos(v:one)", "0.0"),
        ("acosh(v:one)", "0.0"),
        ("asinh(v:zero)", "0.0"),
        ("atanh(v:zero)", "0.0"),
        ("sinh(v:zero)", "0.0"),
        ("cosh(v:zero)", "1.0"),
        ("tanh(v:zero)", "0.0"),
        ("power(v:h, 2)", "10000.0"),
        ("factorial(v:one)", "1"),
        ("iff(v:zero > 0 and ln(v:zero) > 0, 1, 0)", "0"),
    ];
    values(&session, from, &cases);
    let cases = [
        ("ln(v:zero)", "100043", "2201E", "log(e,0)"),
        ("sqrt(v:neg)", "100044", "22P01", "sqrt(-1)"),
        ("asin(v:h)", "100044", "22P01", "asin(100)"),
        ("atanh(v:h)", "100044", "22P01", "atanh(100)"),
        (
            "ln(v:s)",
            "100071",
            "22000",
            "Failed to cast variant value \"abc\" to REAL",
        ),
    ];
    errors(&session, from, &cases);
}

#[test]
fn a_default_can_not_call_an_unknown_function() {
    let session = session();
    for default in ["now()", "1 + instr('a', 'a')", "\"now\"()"] {
        let sql = format!("create table t9 (a timestamp default {default})");
        let error = column(&session, &sql).unwrap_err();
        assert_eq!(error.code.as_str(), "002139", "{default}");
        assert_eq!(error.sqlstate.as_str(), "02000", "{default}");
    }
    column(&session, "create table t8 (a int)").unwrap();
    let error = column(
        &session,
        "alter table t8 add column b timestamp default now()",
    );
    assert_eq!(error.unwrap_err().code.as_str(), "002139");
    for (ty, default) in [
        ("timestamp_ltz", "current_timestamp()"),
        ("timestamp_ltz", "\"CURRENT_TIMESTAMP\"()"),
        ("varchar", "'x' || trim(' a ')"),
    ] {
        let sql = format!("create or replace table t9 (a {ty} default {default})");
        column(&session, &sql).unwrap();
    }
}

/// `t` with rows of which the later ones are bad input for most functions.
fn with_bad_rows() -> (Service, String) {
    let session = session();
    for sql in [
        "create table t (id int, n int, s varchar, v variant)",
        r#"insert into t select column1, column2, column3, parse_json(column4) from values
           (1, 1, '{"a":1}', '{"n":5,"z":1,"l":[1,2]}'),
           (2, 0, '2024-05-01', '{"n":"abc","z":0,"l":[0,3]}'),
           (3, 0, 'zzz', '{"n":"q","z":-1}')"#,
    ] {
        column(&session, sql).unwrap();
    }
    session
}

/// Recorded on 2026-12-26.
#[test]
fn conditions_guard_formats_variants_and_flatten() {
    let session = with_bad_rows();
    let cases = [
        ("sum(iff(id = 1 and parse_json(s):a = 1, 1, 0)) from t", "1"),
        ("count(*) from t where id = 1 and parse_json(s):a = 1", "1"),
        (
            "sum(iff(id = 2 and to_date(s, 'YYYY-MM-DD') > '2020-01-01', 1, 0)) from t",
            "1",
        ),
        (
            "count(*) from t where id = 2 and to_date(s, 'YYYY-MM-DD') > '2020-01-01'",
            "1",
        ),
        ("count(*) from t where id = 1 and v:n::int = 5", "1"),
        ("count(*) from t where n > 0 and ln(v:z) > 0", "0"),
        ("sum(iff(n > 0 and ln(v:z) > 0, 1, 0)) from t", "0"),
        ("sum(iff(v:z > 0 and ln(v:z) > 0, 1, 0)) from t", "0"),
        ("sum(iff(v:z > 0 and ln(n) >= 0, 1, 0)) from t", "1"),
        (
            "count(*) from t where is_integer(v:n) and v:n::int = 5",
            "1",
        ),
        (
            "count(*) from t, lateral flatten(v:l) f where f.value > 0 and ln(f.value) > 0",
            "2",
        ),
        (
            "sum(iff(f.value > 0 and ln(f.value) > 0, 1, 0)) from t, lateral flatten(v:l) f",
            "2",
        ),
        (
            "iff(n > 0 and ln(n) >= (select min(id) - 1 from t b where b.id = t.id), 1, 0) \
             from t order by id",
            "1, 0, 0",
        ),
        (
            "count(*) from t where n > 0 \
             and ln(n) >= (select min(id) - 1 from t b where b.id = t.id)",
            "1",
        ),
        (
            "sum(iff(n > 0 and array_size(v:l) > 0 and ln(n) >= 0, 1, 0)) from t",
            "1",
        ),
        (
            "id from t group by id having sum(n) > 0 and ln(sum(n)) >= 0",
            "1",
        ),
        (
            "sum(x) from (select case when n > 0 and ln(n) >= 0 then 1 else 0 end x from t \
             qualify row_number() over (order by id) < 3)",
            "1",
        ),
        (
            "sum(iff(n > 0 and v:x:y is null and ln(n) >= 0, 1, 0)) from t",
            "1",
        ),
    ];
    values(&session, "", &cases);
    let cases = [
        (
            "sum(iff(parse_json(s):a = 1 and id = 1, 1, 0)) from t",
            "100069",
            "22P02",
            "",
        ),
        (
            "sum(iff(to_date(s, 'YYYY-MM-DD') > '2020-01-01' and id = 2, 1, 0)) from t",
            "100097",
            "22007",
            "",
        ),
        (
            "sum(iff(v:n::int = 5 and id = 1, 1, 0)) from t",
            "100071",
            "22000",
            "",
        ),
    ];
    errors(&session, "", &cases);
}

/// A comparison of a path can't fail, so it goes before what can. The checks of a type
/// keep their place. Recorded on 2026-12-26.
#[test]
fn a_path_guards_a_condition_written_before_it() {
    let session = with_bad_rows();
    let count = "count(*) from t where ";
    let runs = [
        ("1/n > 0 and v:z = 1", "1"),
        ("1/n > 0 and v:z::varchar = '1'", "1"),
        ("1/n > 0 and v:z in (1, 7)", "1"),
        ("1/n > 0 and v:l[0] = 1", "1"),
        ("1/n > 0 and get_path(v, 'l[1]') = 2", "1"),
        ("1/n > 0 and v:x is null and id = 1", "1"),
        ("1/n > 0 and array_size(v:l) = 2 and id = 1", "1"),
        ("ln(n) >= 0 and v:z = 1", "1"),
        ("s::int > 0 and v:z = 7", "0"),
        ("v:n::int = 5 and v:z = 1", "1"),
        ("v:n::int = 5 and id = 1", "1"),
        ("parse_json(s):a = 1 and v:z = 1", "1"),
    ];
    let runs = runs.map(|(condition, rows)| (format!("{count}{condition}"), rows));
    let runs: Vec<_> = runs
        .iter()
        .map(|(sql, rows)| (sql.as_str(), *rows))
        .collect();
    values(&session, "", &runs);
    for condition in [
        "is_integer(v:n)",
        "typeof(v:n) = 'INTEGER'",
        "as_integer(v:n) = 5",
        "try_parse_json(s) is not null",
        "to_json(v:z) = '1'",
        "array_contains(1::variant, v:l)",
    ] {
        let sql = format!("{count}1/n > 0 and {condition}");
        errors(
            &session,
            "",
            &[(&sql, "100051", "22012", "Division by zero")],
        );
    }
}

/// Recorded on 2026-12-26.
#[test]
fn conditions_guard_in_changes_and_names_are_checked() {
    let session = with_bad_rows();
    let ok = |rows: &str| Ok::<_, &str>(rows.to_string());
    for (sql, want) in [
        ("update t2 set n = 9 where n > 0 and ln(n) >= 0", ok("1")),
        ("update t2 set n = 9 where ln(n) >= 0 and n > 0", ok("1")),
        ("update t2 set n = iff(n > 0 and ln(n) >= 0, 5, n)", ok("3")),
        ("delete from t2 where n > 0 and ln(n) > 100", ok("0")),
        (
            "merge into t2 using t on t2.id = t.id \
             when matched and t.n > 0 and ln(t.n) >= 0 then update set n = 3",
            ok("1"),
        ),
        (
            "merge into t2 using t on t2.id = t.id and t.n > 0 and ln(t.n) >= 0 \
             when matched then update set n = 4",
            ok("1"),
        ),
        (
            "insert into t2 select id, iff(n > 0 and ln(n) >= 0, 1, 0) from t",
            ok("3"),
        ),
        (
            "merge into t2 using t on t2.id = t.id \
             when matched then update set n = strpos(t.s, 'a')",
            Err("002139"),
        ),
        ("insert into t2 values (1, now())", Err("002139")),
        (
            "insert into t2 (id) select instr(s, 'a') from t",
            Err("002139"),
        ),
        ("update t2 set n = log10(n)", Err("002139")),
        ("delete from t2 where bool_and(true)", Err("002139")),
        ("select unnest(array_construct(1))", Err("002139")),
        (
            "alter table t2 add column z timestamp default now()",
            Err("002139"),
        ),
        (
            "alter table t2 add column z binary default foo(1)",
            Err("002139"),
        ),
        (
            "alter table t2 add column z int default abs(1)",
            Err("002263"),
        ),
        ("create table t3 (z binary default foo(1))", Err("002139")),
    ] {
        column(&session, "create or replace table t2 (id int, n int)").unwrap();
        column(&session, "insert into t2 select id, n from t").unwrap();
        let first = service_first(&session, sql);
        assert_eq!(
            first.as_ref().map_err(|e| e.code.as_str()),
            want.as_ref().map_err(|e| *e),
            "{sql}"
        );
    }
}

/// The pattern of a `LIKE` keeps its type, though its backslashes are doubled.
#[test]
fn a_pattern_of_another_type_is_refused_as_itself() {
    let session = session();
    column(&session, "create table p (b binary, s varchar, t varchar)").unwrap();
    column(&session, r"insert into p (s, t) values ('a\\b', 'a\\%')").unwrap();
    values(
        &session,
        " from p",
        &[("s like t", "true"), ("b is null", "true")],
    );
    // One from a `VARIANT` is read as text (recorded 2026-12-26).
    let from = r#" from (select s, parse_json('{"p":"a\\\\%"}') v from p)"#;
    values(
        &session,
        from,
        &[("s like v:p", "true"), ("v:p like s", "false")],
    );
    for (like, types) in [
        ("s like b", "(VARCHAR(16777216), BINARY(8388608))"),
        ("b like s", "(BINARY(8388608), VARCHAR(16777216))"),
    ] {
        let message = format!("Invalid argument types for function 'LIKE': {types}");
        errors(&session, " from p", &[(like, "001044", "42P13", &message)]);
    }
}

/// The first value of the result of `sql`, such as the number of changed rows.
fn service_first((service, token): &(Service, String), sql: &str) -> Result<String, SfError> {
    let result = service.execute(token, sql).map_err(|e| e.error)?;
    Ok(shown(&result.rows[0][0]))
}

/// Recorded on 2026-12-26: a `FLOAT` divided by zero is no infinity.
#[test]
fn a_float_divided_by_zero_fails() {
    let session = session();
    let from = " from (select '0'::varchar(5) s0, 7::number(10,0) n, 0::number(10,0) z, \
                7::float f, 0::float fz, parse_json('0') v)";
    let calls = [
        "f/0",
        "f%0",
        "f/z",
        "f%z",
        "n/fz",
        "n%fz",
        "fz/fz",
        "f/(-0.0::float)",
        "f/(fz*-1)",
        "'nan'::float/0",
        "'inf'::float/0",
        "f/'0'",
        "'7'/fz",
        "f/s0",
        "s0/fz",
        "v/0",
        "f/v",
        "v/v",
        "v%fz",
        "avg(f)/sum(fz)",
        "ln(f)/fz",
        "sqrt(4)/0",
        "f/0.0",
        "-f/fz",
        "1/(f-7)",
        "f/iff(true,0,1)",
        "f/try_cast('0' as float)",
    ];
    let calls = calls.map(|call| (call, "100051", "22012", "Division by zero"));
    errors(&session, from, &calls);
    let cases = [
        ("null::float/0", "NULL"),
        ("null/fz", "NULL"),
        ("f/null", "NULL"),
        ("'inf'::float%2", "nan"),
        ("f%'inf'::float", "nan"),
        ("'nan'::float%2", "nan"),
        ("f/'nan'::float", "nan"),
        ("1e308::float/0.1::float", "inf"),
        ("f/2", "3.5"),
        ("f%4", "3.0"),
        ("2.5::float%0.5", "0.0"),
        ("iff(fz <> 0 and f/fz > 1, 1, 0)", "0"),
        ("case when fz = 0 then 0 else f/fz end", "0.0"),
        ("coalesce(1::float, f/fz)", "1.0"),
        ("nullif(f/nullif(fz,0),1)", "NULL"),
        ("iff(false, f/0, 1)", "1.0"),
        ("try_cast('0' as float)/f", "0.0"),
    ];
    values(&session, from, &cases);
    for sql in [
        "create table fl (id int, f float, z float, s varchar)",
        "insert into fl values (1, 6, 2, '1'), (2, 5, 0, 'x'), (3, null, 0, 'y')",
    ] {
        column(&session, sql).unwrap();
    }
    let cases = [
        ("count(*) from fl where z <> 0 and f/z > 1", "1"),
        ("count(*) from fl where f/z > 1 and z <> 0", "1"),
        ("count(*) from fl where f/z > 1 or z = 0", "3"),
        ("count(*) from fl where z = 0 or f/z > 1", "3"),
        ("count(*) from fl where f%z = 0 and id = 1", "1"),
        ("count(*) from fl where id = 3 and f/z > 1", "0"),
        (
            "count(*) from fl a join fl b on a.id = b.id where a.z > 0 and a.f/a.z > 1",
            "1",
        ),
    ];
    values(&session, "", &cases);
    let cases = [
        (
            "count(*) from fl where f/z > 1 and s::int = 1",
            "100051",
            "22012",
            "",
        ),
        (
            "count(*) from fl where s::int = 1 and f/z > 1",
            "100038",
            "22018",
            "",
        ),
        (
            "count(*) from fl where f/z > 1 and ln(z) > 0",
            "100051",
            "22012",
            "",
        ),
        ("count(*) from fl where f/z > 1", "100051", "22012", ""),
    ];
    errors(&session, "", &cases);
}

/// Recorded on 2026-12-26, but the last three of `cases` and the one of `bad`.
#[test]
fn functions_about_zero_are_guarded() {
    let session = with_bad_rows();
    for sql in [
        "create table zt (id int, n number(38,0), f float, s varchar)",
        "insert into zt values (1, 5, 1.5, '7'), (2, 0, 0, 'bad'), (3, null, null, null), \
         (4, 3, 2, '8')",
    ] {
        column(&session, sql).unwrap();
    }
    for (condition, want) in [
        ("div0(10, f) > 1", "1, 4"),
        ("div0(10, n) > 1", "1, 4"),
        ("div0null(10, n) > 1", "1, 4"),
        ("zeroifnull(n) > 1", "1, 4"),
        ("nullifzero(n) > 1", "1, 4"),
        ("10 / nullifzero(n) > 1", "100038"),
        ("mod(10, nullifzero(n)) >= 0", "100038"),
    ] {
        let sql = format!("select id from zt where s::int > 1 and {condition} order by id");
        let got = column(&session, &sql).unwrap_or_else(|e| e.code);
        assert_eq!(got, want, "{condition}");
    }
    let cases = [
        ("nullifzero(parse_json('\"0\"')) is null", "false"),
        ("id from t where nullifzero(s) = 7 and id > 3", ""),
        ("sum(iff(n <> 0 and mod(5, n) = 0, 1, 0)) from t", "1"),
        (
            "count(*) from t a join t b on a.id = b.id where div0(a.n, b.n) = 1",
            "1",
        ),
    ];
    values(&session, "", &cases);
    let bad = [(
        "sum(iff(mod(5, n) = 0 and n <> 0, 1, 0)) from t",
        "100051",
        "22012",
        "",
    )];
    errors(&session, "", &bad);
}

/// `describe()` of Snowpark averages a bare NULL for each column of text.
#[test]
fn a_bare_null_adds_and_averages_as_a_number_of_18_digits() {
    let s = session();
    for from in ["", " from (select null a union all select null)"] {
        let arg = if from.is_empty() { "null" } else { "a" };
        for (call, precision, scale) in [
            ("sum(@)", 30, 0),
            ("avg(@)", 36, 6),
            ("sum(distinct @)", 30, 0),
            ("avg(distinct @)", 33, 3),
            ("sum(@) over ()", 30, 0),
            ("avg(@) over ()", 33, 3),
        ] {
            let sql = format!("select {}{from}", call.replace('@', arg));
            let result = s.0.execute(&s.1, &sql).unwrap();
            assert_eq!(result.rows[0], [Value::Null], "{sql}");
            assert_eq!(
                result.columns[0].ty,
                snowmock_core::SfType::Number { precision, scale },
                "{sql}"
            );
        }
    }
}

/// `TYPEOF` and the `IS_…` functions read a `VARIANT`: Snowflake converts a
/// number or a boolean to one for them, but no string, date, time, timestamp or
/// binary value (recorded 2027-01-01, #1716).
#[test]
fn typeof_takes_no_string_date_time_or_binary_value() {
    let session = session();
    let refused = [
        "'a'",
        "''",
        "'2024-02-29'::date",
        "'10:00'::time",
        "'2024-02-29'::timestamp_ntz",
        "'2024-02-29'::timestamp_ltz",
        "'2024-02-29'::timestamp_tz",
        "x'ab'",
        "null || 'a'",
    ];
    let functions = [
        "typeof",
        "is_array",
        "is_binary",
        "is_boolean",
        "is_char",
        "is_date",
        "is_date_value",
        "is_decimal",
        "is_double",
        "is_integer",
        "is_null_value",
        "is_object",
        "is_real",
        "is_time",
        "is_timestamp_ltz",
        "is_timestamp_ntz",
        "is_timestamp_tz",
        "is_varchar",
    ];
    for function in functions {
        for arg in refused {
            let got = column(&session, &format!("select {function}({arg})"));
            let upper = function.to_ascii_uppercase();
            assert!(
                got.as_ref().is_err_and(|e| e.code == "001044"
                    && e.sqlstate == "42P13"
                    && e.message.contains(&format!("'{upper}'"))),
                "{function}({arg}): {got:?}"
            );
        }
    }
    let cases = [
        ("typeof(1)", "'INTEGER'"),
        ("typeof(1.5)", "'DECIMAL'"),
        ("typeof(1.5::float)", "'DOUBLE'"),
        ("typeof(true)", "'BOOLEAN'"),
        ("typeof(null)", "NULL"),
        ("typeof('a'::variant)", "'VARCHAR'"),
        ("typeof(to_variant('2024-02-29'::date))", "'DATE'"),
        ("typeof(parse_json('{\"a\":\"x\"}'):a)", "'VARCHAR'"),
        ("typeof(object_construct('a','x'):a)", "'VARCHAR'"),
        ("typeof(object_construct('a','x')['a'])", "'VARCHAR'"),
        ("typeof(get(array_construct('x'),0))", "'VARCHAR'"),
        (
            "typeof(coalesce(parse_json('1'),parse_json('2')))",
            "'INTEGER'",
        ),
        ("typeof(iff(true,to_variant('a'),null))", "'VARCHAR'"),
        ("typeof(uuid_string()::uuid)", "'UUID'"),
        ("is_varchar(to_variant('a'))", "true"),
        ("is_integer(3)", "true"),
    ];
    values(&session, "", &cases);
    let over_rows = [
        ("typeof(max(value))", "'VARCHAR'"),
        ("typeof(any_value(value))", "'VARCHAR'"),
    ];
    values(
        &session,
        " from table(flatten(array_construct('x')))",
        &over_rows,
    );
    values(
        &session,
        " from table(flatten(array_construct('x')))",
        &[("typeof(value)", "'VARCHAR'")],
    );
    values(
        &session,
        "",
        &[(
            "transform(array_construct('x'), a -> typeof(a))::varchar",
            "'[\"VARCHAR\"]'",
        )],
    );
}

/// A number or a boolean is a value to these functions as it is; `TRY_PARSE_JSON`
/// reads any other value as its text (recorded 2027-01-01, #1716).
#[test]
fn numbers_and_booleans_are_read_without_a_cast() {
    let session = session();
    let cases = [
        ("typeof(try_parse_json(3))", "'INTEGER'"),
        ("typeof(try_parse_json(0.5::float))", "'DECIMAL'"),
        ("typeof(try_parse_json(true))", "'BOOLEAN'"),
        ("try_parse_json('2024-02-29'::date)", "NULL"),
        ("typeof(try_parse_json(to_variant('[1]')))", "'ARRAY'"),
        ("array_size(3)", "NULL"),
        ("array_size(true)", "NULL"),
        ("array_size(1.5::float)", "NULL"),
        ("typeof(strip_null_value(3))", "'INTEGER'"),
        ("typeof(strip_null_value(1.5))", "'DECIMAL'"),
        ("typeof(strip_null_value(false))", "'BOOLEAN'"),
    ];
    values(&session, "", &cases);
    for (expr, function) in [
        ("try_parse_json(x'ab')", "TRY_PARSE_JSON"),
        ("try_parse_json(object_construct())", "TRY_PARSE_JSON"),
        ("try_parse_json(array_construct())", "TRY_PARSE_JSON"),
        ("array_size('[1]')", "ARRAY_SIZE"),
        ("array_size('2024-02-29'::date)", "ARRAY_SIZE"),
        ("strip_null_value('a')", "STRIP_NULL_VALUE"),
        ("strip_null_value('2024-02-29'::date)", "STRIP_NULL_VALUE"),
    ] {
        let got = column(&session, &format!("select {expr}"));
        assert!(
            got.as_ref()
                .is_err_and(|e| e.code == "001044" && e.message.contains(function)),
            "{expr}: {got:?}"
        );
    }
}

/// The functions of a `FLOAT` read a string as a number, and refuse any other type
/// that isn't a number (recorded 2027-01-01, #1716).
#[test]
fn functions_of_floats_read_strings_and_refuse_other_types() {
    let session = session();
    let cases = [
        ("round(sin('  1  '), 6)", "0.841471"),
        ("round(atan2(1, '2'), 6)", "0.463648"),
        ("round(degrees(to_variant(1)), 6)", "57.29578"),
        ("exp(null)", "NULL"),
    ];
    values(&session, "", &cases);
    for function in [
        "acos",
        "acosh",
        "asin",
        "asinh",
        "atan",
        "atanh",
        "cbrt",
        "cos",
        "cosh",
        "cot",
        "degrees",
        "exp",
        "factorial",
        "ln",
        "radians",
        "sin",
        "sinh",
        "sqrt",
        "tan",
        "tanh",
    ] {
        for arg in ["true", "'2024-02-29'::date", "x'ab'", "object_construct()"] {
            let got = column(&session, &format!("select {function}({arg})"));
            assert!(
                got.as_ref()
                    .is_err_and(|e| e.code == "001044" && e.sqlstate == "42P13"),
                "{function}({arg}): {got:?}"
            );
        }
    }
    for (expr, code) in [
        ("sin('a')", "100038"),
        ("atan2(1, true)", "001044"),
        ("sin()", "000938"),
        ("sin(1, 2)", "000939"),
        ("ln()", "000938"),
    ] {
        let got = column(&session, &format!("select {expr}"));
        assert!(
            got.as_ref().is_err_and(|e| e.code == code),
            "{expr}: {got:?}"
        );
    }
}

/// A colon behind a document is garbage, but for one that a value and more text
/// follow (recorded 2027-01-01, #1716).
#[test]
fn check_json_names_a_colon_that_more_follows() {
    let session = session();
    let cases: Vec<(String, String)> = [
        ("13:45:06", "misplaced colon, pos 3"),
        ("1:45:06", "misplaced colon, pos 2"),
        ("13 :45 :06", "misplaced colon, pos 4"),
        ("\"a\":1:2", "misplaced colon, pos 4"),
        ("13:45:", "misplaced colon, pos 3"),
        ("1:2}", "misplaced colon, pos 2"),
        ("1:2,3", "misplaced colon, pos 2"),
        ("1:x:", "misplaced colon, pos 2"),
        ("1:{\"a\":2}:3", "misplaced colon, pos 2"),
        ("13:45:06.123", "misplaced colon, pos 3"),
        ("01:02:03", "misplaced colon, pos 3"),
        ("1:true x", "misplaced colon, pos 2"),
        ("1:2", "garbage after valid input document"),
        ("1:2.5", "garbage after valid input document"),
        ("1:1e+5", "garbage after valid input document"),
        ("1:2a", "garbage after valid input document"),
        ("13:x", "garbage after valid input document"),
        ("1::", "garbage after valid input document"),
        ("1:,", "garbage after valid input document"),
        ("{}:", "garbage after valid input document"),
    ]
    .iter()
    .map(|(text, want)| (format!("check_json('{text}')"), format!("'{want}'")))
    .collect();
    let cases: Vec<(&str, &str)> = cases.iter().map(|(e, w)| (&**e, &**w)).collect();
    values(&session, "", &cases);
}

/// `DATE` reads the text of a value that is no date or timestamp, and `TIME` casts
/// most as a `VARIANT` (recorded 2027-01-01, #1716).
#[test]
fn date_and_time_read_other_values_than_to_date_and_to_time() {
    let session = session();
    let cases = [
        ("date(31536000)::varchar", "'1971-01-01'"),
        ("date(-2)::varchar", "'1969-12-31'"),
        ("date(to_variant('2024-03-04'))::varchar", "'2024-03-04'"),
        (
            "date(to_variant('2024-03-04'::date))::varchar",
            "'2024-03-04'",
        ),
        ("date('2024-03-04'::date)::varchar", "'2024-03-04'"),
        ("time('2024-03-04'::date)::varchar", "'00:00:00'"),
        ("time(to_variant('01:02:03'))::varchar", "'01:02:03'"),
        ("time('12')::varchar", "'00:00:12'"),
        ("date(null)", "NULL"),
        ("time(null)", "NULL"),
    ];
    values(&session, "", &cases);
    for (expr, code) in [
        ("date(1.5)", "100040"),
        ("date(1.5::float)", "100040"),
        ("date(true)", "100040"),
        ("date('1'::time)", "001010"),
        ("date(x'ab')", "001044"),
        ("date(object_construct())", "001044"),
        ("date(array_construct())", "001044"),
        ("time(1)", "100071"),
        ("time(1.5::float)", "100071"),
        ("time(object_construct())", "100071"),
        ("time(true)", "100108"),
        ("time('1'::time)", "001010"),
        ("time(x'ab')", "001044"),
        ("to_date(1)", "001007"),
        ("to_time('2024-03-04'::date)", "001007"),
    ] {
        let got = column(&session, &format!("select {expr}"));
        assert!(
            got.as_ref().is_err_and(|e| e.code == code),
            "{expr}: {got:?}"
        );
    }
}

/// `AS_BINARY` has the greatest length of bytes (recorded 2027-01-01, #1716).
#[test]
fn as_binary_has_the_greatest_length() {
    let session = session();
    let cases = [(
        "system$typeof(as_binary(to_variant(1)))",
        "'BINARY(67108864)[LOB]'",
    )];
    values(&session, "", &cases);
}
