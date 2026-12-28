//! A text compared with a `NUMBER` (#1237), as recorded on Snowflake
//! 2026-12-28, and against a model of the rule.
//!
//! CI runs one statement of the model in 11. For all of them:
//!
//! ```sh
//! SNOWMOCK_COMPARED=1 cargo test -p snowmock-service --test it text_compared
//! ```

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

fn session() -> (Service, String) {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let token = svc
        .login(&credentials, &RequestedContext::default())
        .unwrap()
        .session_token;
    for sql in ["create database d", "use schema d.public"] {
        svc.execute(&token, sql).unwrap();
    }
    (svc, token)
}

#[test]
fn a_text_is_compared_with_a_number_exactly() {
    let (svc, token) = session();
    for setup in [
        "create table t(k varchar, i int, s7 number(10,7))",
        "insert into t values ('1', 1, 1), ('1.4', 1, 1), ('1.000001', 1, 1), \
         ('1.00001', 1, 1), ('1.0000014', 1, 1.0000014), ('1.6', 2, 1.6)",
    ] {
        svc.execute(&token, setup).unwrap();
    }
    let answer = |sql: &str| {
        let out = svc.execute(&token, sql);
        let out = out.unwrap_or_else(|e| panic!("{sql}: {}", e.error));
        let text = |v: &Value| match v {
            Value::Boolean(true) => "T".to_string(),
            Value::Boolean(false) => "F".to_string(),
            Value::Text(text) => text.clone(),
            other => format!("{other:?}"),
        };
        let row = |r: &Vec<Value>| r.iter().map(text).collect::<String>();
        out.rows.iter().map(row).collect::<Vec<_>>().join(" ")
    };
    // By column of `t`, each row's k = i, k = i + 0, k = 1, k = 1.000001,
    // k = 1 + 0, k = s7, k < 1 + 1, k in (1, 2).
    assert_eq!(
        answer(
            "select k = i, k = i + 0, k = 1, k = 1.000001, k = 1 + 0, k = s7, \
             k < 1 + 1, k in (1, 2) from t order by k"
        ),
        "TTTFTTTT TTTTTFTT TTTTTTTT FFFFFFTF FFFFFFTF FFFFFTTF"
    );
    // A literal, by its own digits.
    for (e, expected) in [
        ("'1.6' = 1 + 1", "F"),
        ("'1.6' = abs(2)", "F"),
        ("'1.6' < 1 + 1", "T"),
        ("'1.6' > 1", "T"),
        ("'2' = 1 + 1", "T"),
        ("1 + 1 = '2.4'", "F"),
        ("'1.6' = 2", "F"),
        ("1 = '1.6'", "F"),
        ("'1.6' in (2)", "F"),
        ("'1.6' in (1 + 1)", "F"),
        ("'2' in (1 + 1)", "T"),
        ("'1.6' between 1 and 1 + 1", "T"),
        ("'1.000001' = 1", "F"),
        ("'1.000001' = 1 + 0", "F"),
        ("'1e2' = 100", "T"),
        ("'12345678901234567.5' = 12345678901234567 + 0", "F"),
        ("case '1.6' when 2 then 'y' else 'n' end", "n"),
        ("'1.6' is not distinct from 2", "F"),
        ("nullif('1.000001', 1)", "1.000001"),
        ("nullif('1.6', 1 + 1)", "1.6"),
        ("'1.6' in (select 1 + 1)", "F"),
        ("'2' in (select 1 + 1)", "T"),
        ("'1.000001' = any (select 1)", "F"),
        ("(select '1.6') = 1 + 1", "F"),
    ] {
        assert_eq!(answer(&format!("select {e}")), expected, "{e}");
    }
    // The text of a column, against what a subquery gives.
    assert_eq!(
        answer("select k in (select i from t), k = any (select i from t) from t order by k"),
        "TT TT TT FF FF FF"
    );
    assert_eq!(
        answer("select i in (select k from t) from t order by k"),
        "T T T T T F"
    );
    // A subquery's column with the name of an outer one is still its own.
    for sql in [
        "select count(*) from t where '1.0' in (select '1' as i)",
        "select count(*) from t where k = any (select '7' as i)",
        "select count(*) from t where '1.6' in (select 1 + 1 as k)",
        "select count(*) from t where k in (select concat('abc', '') as s7)",
    ] {
        assert_eq!(answer(sql), answer("select 0"), "{sql}");
    }
    assert_eq!(
        answer("select count(*) from t where 'abc' in (select 'abc' as i from t)"),
        answer("select count(*) from t")
    );
    assert_eq!(
        answer("select count(*) from t where k = abs(2)"),
        answer("select 0")
    );
    // Beside a literal a column's text is a `NUMBER(18,5)`, which holds 13
    // digits before the point.
    svc.execute(
        &token,
        "insert into t values ('123456789012345', 123456789012345, 1)",
    )
    .unwrap();
    assert_eq!(
        answer("select k = i, k = i + 0 from t where length(k) = 15"),
        "TT"
    );
    let error = svc.execute(&token, "select k = 1 from t where length(k) = 15");
    assert_eq!(error.unwrap_err().error.code, "100039");
    let error = svc.execute(&token, "select 'abc' = 1 + 1").unwrap_err();
    assert_eq!(error.error.code, "100038");
}

/// Texts, with their values at twelve places.
const TEXTS: [(&str, i128); 11] = [
    ("1", 1_000_000_000_000),
    ("2", 2_000_000_000_000),
    ("1.4", 1_400_000_000_000),
    ("1.6", 1_600_000_000_000),
    ("-1.6", -1_600_000_000_000),
    ("0", 0),
    ("1.000001", 1_000_001_000_000),
    ("1.00001", 1_000_010_000_000),
    ("1.0000014", 1_000_001_400_000),
    ("100", 100_000_000_000_000),
    ("1e2", 100_000_000_000_000),
];

/// Numbers as a statement writes them, with their value and places.
const NUMBERS: [(&str, i128, u32); 8] = [
    ("1", 1_000_000_000_000, 0),
    ("2", 2_000_000_000_000, 0),
    ("1 + 0", 1_000_000_000_000, 0),
    ("abs(2)", 2_000_000_000_000, 0),
    ("i", 1_000_000_000_000, 0),
    ("i + 1", 2_000_000_000_000, 0),
    ("s7", 1_000_001_000_000, 7),
    ("1.000001", 1_000_001_000_000, 6),
];

/// `value` rounded to `places`, half away from zero.
fn rounded(value: i128, places: u32) -> i128 {
    let unit = 10_i128.pow(12 - places);
    (value + value.signum() * unit / 2) / unit * unit
}

type Operator = (&'static str, fn(i128, i128) -> bool);

/// A comparison of the text `{t}` with the number `{n}`, and what it gives.
const OPERATORS: [Operator; 14] = [
    ("{t} = {n}", |t, n| t == n),
    ("{n} = {t}", |t, n| t == n),
    ("{t} <> {n}", |t, n| t != n),
    ("{t} < {n}", |t, n| t < n),
    ("{t} <= {n}", |t, n| t <= n),
    ("{t} > {n}", |t, n| t > n),
    ("{n} >= {t}", |t, n| n >= t),
    ("{t} in ({n})", |t, n| t == n),
    ("{t} not in ({n})", |t, n| t != n),
    ("{t} between {n} and {n}", |t, n| t == n),
    ("case {t} when {n} then true else false end", |t, n| t == n),
    ("decode({t}, {n}, true, false)", |t, n| t == n),
    ("{t} is distinct from {n}", |t, n| t != n),
    ("equal_null({t}, {n})", |t, n| t == n),
];

#[test]
fn comparisons_of_texts_with_numbers_are_as_the_model_says() {
    let every = std::env::var("SNOWMOCK_COMPARED").map_or(11, |n| n.parse().unwrap());
    let (svc, token) = session();
    for setup in [
        "create table t(k varchar, i int, s7 number(10,7))",
        "create table one(i int)",
        "insert into one values (1)",
    ] {
        svc.execute(&token, setup).unwrap();
    }
    for (text, _) in TEXTS {
        let row = format!("insert into t values ('{text}', 1, 1.000001)");
        svc.execute(&token, &row).unwrap();
    }
    let mut all = Vec::new();
    for text in 0..TEXTS.len() {
        for number in 0..NUMBERS.len() {
            for operator in 0..OPERATORS.len() {
                for form in 0..4 {
                    all.push((text, number, operator, form));
                }
            }
        }
    }
    let mut wrong = Vec::new();
    for &(text, number, operator, form) in all.iter().step_by(every) {
        let (text, value) = TEXTS[text];
        let (number, n, places) = NUMBERS[number];
        let (operator, holds) = OPERATORS[operator];
        // A literal is exact; a column is read with five places or the number's.
        let literal = form < 2;
        let t = if literal {
            value
        } else {
            rounded(value, places.max(5))
        };
        let written = if literal {
            format!("'{text}'")
        } else {
            "k".to_string()
        };
        let e = operator.replace("{t}", &written).replace("{n}", number);
        let from = format!("from t where k = '{text}'");
        // `equal_null` and `is distinct from` take no `NULL` here.
        let sql = match form {
            0 | 2 => format!("select {e} {from}"),
            _ => format!("select count(*) > 0 {from} and ({e})"),
        };
        // The row is found by comparing two texts.
        let expected = holds(t, n);
        match svc.execute(&token, &sql) {
            Ok(out) if out.rows == [vec![Value::Boolean(expected)]] => {}
            Ok(out) => wrong.push(format!("{sql}: {:?}, want {expected}", out.rows)),
            Err(e) => wrong.push(format!("{sql}: {}", e.error)),
        }
    }
    let count = wrong.len();
    wrong.sort_by_key(String::len);
    wrong.truncate(8);
    assert!(wrong.is_empty(), "{count}:\n{}", wrong.join("\n"));
}
