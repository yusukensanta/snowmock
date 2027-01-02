//! Which types the functions of numbers and texts take (`argument_types.rs` in
//! `snowmock-exec`). Every call that is refused here was refused by Snowflake on
//! 2027-01-01 (#1716), with the message that is given; the calls that run gave
//! these values there.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

const TABLE: &str = "create table t as select true bo, '2024-01-31'::date d, '13:45:06'::time t, \
    '2024-01-31'::timestamp_ntz ntz, '2024-01-31'::timestamp_ltz ltz, \
    '2024-01-31'::timestamp_tz tz, to_binary('4141', 'HEX') bi, \
    to_uuid('3f2504e0-4f89-41d3-9a0c-0305e82c3301') u, array_construct(1) a, \
    object_construct('k', 1) o, '12'::varchar s, 2::int i, 1.5::float f, 2::variant v";

/// What a number can't be.
const NO_NUMBER: [&str; 10] = ["bo", "d", "t", "ntz", "ltz", "tz", "bi", "u", "a", "o"];
/// What a text can't be.
const NO_TEXT: [&str; 3] = ["bi", "a", "o"];

/// What a text that can be a binary can't be.
const NO_BYTES: [&str; 2] = ["a", "o"];

struct Session(Service, String);

impl Session {
    fn new() -> Self {
        let clock = VirtualClock::starting_at(Timestamp::from_micros(0));
        let svc = Service::new(Arc::new(clock));
        let credentials = Credentials {
            account: None,
            user: Some("arguments".into()),
        };
        let login = svc.login(&credentials, &RequestedContext::default());
        let token = login.unwrap().session_token;
        svc.execute(&token, "create database d").unwrap();
        svc.execute(&token, TABLE).unwrap();
        Self(svc, token)
    }

    fn error(&self, call: &str) -> (String, String) {
        let out = self.0.execute(&self.1, &format!("select {call} from t"));
        match out {
            Ok(out) => ("ran".into(), format!("{:?}", out.rows)),
            Err(e) => (e.error.code, e.error.message),
        }
    }

    /// `call` with each of `types` for its `?` is refused.
    fn refuses(&self, call: &str, types: &[&str]) {
        for ty in types {
            let call = call.replace('?', ty);
            let (code, message) = self.error(&call);
            assert_eq!(code, "001044", "{call}: {message}");
        }
    }

    fn runs(&self, calls: &[(&str, &str)]) {
        for (call, expected) in calls {
            let sql = format!("select ({call})::varchar from t");
            let out = self.0.execute(&self.1, &sql);
            let out = out.unwrap_or_else(|e| panic!("{call}: {}", e.error));
            let got = match &out.rows[0][0] {
                Value::Null => "null".to_string(),
                Value::Text(text) => text.clone(),
                other => format!("{other:?}"),
            };
            assert_eq!(got, *expected, "{call}");
        }
    }
}

#[test]
fn rounding_takes_numbers() {
    let s = Session::new();
    for function in ["round", "ceil", "floor"] {
        for arguments in ["(?)", "(?, 1)", "(1.5, ?)"] {
            s.refuses(&format!("{function}{arguments}"), &NO_NUMBER);
        }
    }
    s.refuses("round(?, 1, 'HALF_TO_EVEN')", &NO_NUMBER);
    s.refuses("round(1.5, ?, 'HALF_TO_EVEN')", &NO_NUMBER);
    s.refuses("round(1.5, 1, ?)", &NO_TEXT);
    s.refuses("round(?, null)", &["bo", "d", "ntz", "a"]);
    s.runs(&[
        ("round(s)", "12"),
        ("round(v, 1)", "2"),
        ("round(15, '-1')", "20"),
        ("round(1.5, null)", "null"),
        ("ceil(s)", "12"),
        ("ceil(f)", "2"),
        ("floor(v)", "2"),
        ("floor(15, i - 3)", "10"),
    ]);
}

#[test]
fn powers_and_logarithms_take_numbers() {
    let s = Session::new();
    for call in [
        "atan2(?, 1)",
        "atan2(1, ?)",
        "log(?, 4)",
        "log(2, ?)",
        "power(?, 2)",
        "power(2, ?)",
    ] {
        s.refuses(call, &NO_NUMBER);
    }
    s.runs(&[
        ("power(s, i)", "144"),
        ("power(v, v)", "4"),
        ("power(2, null)", "null"),
        ("log('2', 4)", "2"),
        ("atan2(0, f)", "0"),
    ]);
}

#[test]
fn a_date_and_a_time_are_made_from_numbers() {
    let s = Session::new();
    for name in ["date_from_parts", "datefromparts"] {
        for arguments in ["?, 1, 1", "2024, ?, 1", "2024, 1, ?"] {
            s.refuses(&format!("{name}({arguments})"), &NO_NUMBER);
        }
    }
    for name in ["time_from_parts", "timefromparts"] {
        for arguments in ["?, 1, 1", "1, ?, 1", "1, 1, ?", "1, 1, 1, ?"] {
            s.refuses(&format!("{name}({arguments})"), &NO_NUMBER);
        }
    }
    s.runs(&[
        ("date_from_parts('2024', f, v)", "2024-02-02"),
        ("date_from_parts(2024, null, 1)", "null"),
        ("time_from_parts('1', i, v)", "01:02:02"),
    ]);
}

#[test]
fn repeat_takes_a_text_and_a_number() {
    let s = Session::new();
    s.refuses("repeat('ab', ?)", &NO_NUMBER);
    s.refuses("repeat(?, 2)", &NO_TEXT);
    s.runs(&[
        ("repeat('a', '2')", "aa"),
        ("repeat('a', v)", "aa"),
        ("repeat(bo, 2)", "truetrue"),
        ("repeat(d, 2)", "2024-01-312024-01-31"),
        ("repeat('a', null)", "null"),
    ]);
}

#[test]
fn texts_take_no_array_and_some_no_binary() {
    let s = Session::new();
    for call in [
        "left(?, 1)",
        "right(?, 1)",
        "substr(?, 1, 1)",
        "lpad(?, 3, 'x')",
        "lpad('ab', 3, ?)",
        "rpad(?, 3, 'x')",
        "rpad('ab', 3, ?)",
        "position(?, 'ab', 1)",
        "position('a', ?, 1)",
        "concat(?)",
        "concat(?, 'b')",
        "concat('a', ?)",
        "concat_ws(?, 'a', 'b')",
        "concat_ws('-', ?, 'b')",
        "concat_ws('-', 'a', ?)",
    ] {
        s.refuses(call, &NO_BYTES);
    }
    for call in [
        "replace(?, 'a', 'c')",
        "replace('ab', ?, 'c')",
        "replace('ab', 'a', ?)",
        "translate(?, 'a', 'c')",
        "translate('ab', ?, 'c')",
        "translate('ab', 'a', ?)",
        "split_part(?, '.', 1)",
        "split_part('a.b', ?, 1)",
    ] {
        s.refuses(call, &NO_TEXT);
    }
    for call in [
        "left('ab', ?)",
        "right('ab', ?)",
        "substr('ab', ?, 1)",
        "substr('ab', 1, ?)",
        "substring('ab', ?)",
        "lpad('ab', ?, 'x')",
        "rpad('ab', ?, 'x')",
        "position('a', 'ab', ?)",
        "split_part('a.b', '.', ?)",
    ] {
        s.refuses(call, &NO_NUMBER);
    }
}

#[test]
fn patterns_take_texts_and_numbers() {
    let s = Session::new();
    for call in [
        "regexp_like(?, 'a', 'i')",
        "regexp_like('ab', ?, 'i')",
        "regexp_like('ab', 'a', ?)",
        "regexp_count(?, 'a', 1, 'i')",
        "regexp_count('ab', ?, 1, 'i')",
        "regexp_count('ab', 'a', 1, ?)",
        "regexp_replace(?, 'a', 'c', 1, 1, 'i')",
        "regexp_replace('ab', ?, 'c', 1, 1, 'i')",
        "regexp_replace('ab', 'a', ?, 1, 1, 'i')",
        "regexp_replace('ab', 'a', 'c', 1, 1, ?)",
        "regexp_substr(?, 'a', 1, 1, 'i', 1)",
        "regexp_substr('ab', ?, 1, 1, 'i', 1)",
        "regexp_substr('ab', 'a', 1, 1, ?, 1)",
        "regexp_instr(?, 'a', 1, 1, 0, 'i', 1)",
        "regexp_instr('ab', ?, 1, 1, 0, 'i', 1)",
        "regexp_instr('ab', 'a', 1, 1, 0, ?, 1)",
    ] {
        s.refuses(call, &NO_TEXT);
    }
    for call in [
        "regexp_count('ab', 'a', ?, 'i')",
        "regexp_replace('ab', 'a', 'c', ?, 1, 'i')",
        "regexp_replace('ab', 'a', 'c', 1, ?, 'i')",
        "regexp_substr('ab', 'a', ?, 1, 'i', 1)",
        "regexp_substr('ab', 'a', 1, ?, 'i', 1)",
        "regexp_substr('ab', 'a', 1, 1, 'i', ?)",
        "regexp_instr('ab', 'a', ?, 1, 0, 'i', 1)",
        "regexp_instr('ab', 'a', 1, ?, 0, 'i', 1)",
        "regexp_instr('ab', 'a', 1, 1, ?, 'i', 1)",
        "regexp_instr('ab', 'a', 1, 1, 0, 'i', ?)",
    ] {
        s.refuses(call, &NO_NUMBER);
    }
}

#[test]
fn trunc_and_add_months_have_rules_of_their_own() {
    let s = Session::new();
    s.refuses("trunc(?, 1)", &["bo", "bi", "u", "a", "o"]);
    s.refuses("trunc(1.5, ?)", &NO_NUMBER);
    for value in ["d", "'x'", "v"] {
        s.refuses(&format!("trunc({value}, ?)"), &["a", "o"]);
    }
    s.refuses("add_months(?, 1)", &["i", "f", "bo", "bi", "a", "o"]);
    s.refuses("add_months(d, ?)", &NO_NUMBER);
    for (call, code) in [
        ("trunc(d, i)", "002150"),
        ("trunc(d, bo)", "002150"),
        ("trunc(d, nothing)", "000904"),
    ] {
        assert_eq!(s.error(call).0, code, "{call}");
    }
    s.runs(&[
        ("trunc(null, a)", "null"),
        ("trunc(null, bo)", "null"),
        ("trunc(a, null)", "null"),
        ("trunc(bo, null)", "null"),
        ("trunc(d, 'month')", "2024-01-01"),
        ("trunc(1.55, 1)", "1.5"),
        ("trunc(s)", "12"),
        ("add_months(null, bo)", "null"),
        ("add_months(null, a)", "null"),
        ("add_months(1, null)", "null"),
        ("add_months(a, null)", "null"),
        ("add_months(d, null)", "null"),
        ("add_months(t, null)", "null"),
        ("add_months(d, 1)", "2024-02-29"),
        ("add_months(d, '1')", "2024-02-29"),
        ("add_months(d, v)", "2024-03-31"),
    ]);
}

#[test]
fn what_a_text_takes_goes_on_running() {
    let s = Session::new();
    s.runs(&[
        ("concat(bi, bi)", "41414141"),
        ("concat(bi)", "4141"),
        ("concat(i, d, bo, v)", "22024-01-31true2"),
        ("concat_ws(bi, bi, bi)", "414141414141"),
        ("left(bi, 1)", "41"),
        ("right(bi, 1)", "41"),
        ("substr(bi, 1, 1)", "41"),
        ("lpad(bi, 3, bi)", "414141"),
        ("left(u, 2)", "3f"),
        ("substr(u, 1, 2)", "3f"),
        ("substr('abcd', '2')", "bcd"),
        ("substr('abcd', f)", "bcd"),
        ("substr('abcd', v, i)", "bc"),
        ("substring('abcd', 2, 2)", "bc"),
        ("lpad(i, 3, 0)", "002"),
        ("lpad('x', 3, bo)", "trx"),
        ("replace(i, 2, bo)", "true"),
        ("split_part(f, '.', '2')", "5"),
        ("regexp_replace(i, '[0-9]', d)", "2024-01-31"),
    ]);
}

#[test]
fn the_message_names_what_snowflake_names() {
    let s = Session::new();
    for (call, function) in [
        ("round(bo)", "'ROUND': (BOOLEAN)"),
        ("ceil(bo, 1)", "'CEIL': (BOOLEAN, NUMBER(1,0))"),
        ("floor(1.5, bo)", "'FLOOR': (NUMBER(2,1), BOOLEAN)"),
        ("power(2, bo)", "'POWER': (NUMBER(1,0), BOOLEAN)"),
        (
            "date_from_parts(2024, bo, 1)",
            "'DATE_FROM_PARTS': (NUMBER(4,0), BOOLEAN, NUMBER(1,0))",
        ),
        ("repeat('ab', bo)", "'*': (BOOLEAN, NUMBER(18,0))"),
        ("repeat(a, 2)", "'LENGTH': (ARRAY)"),
        (
            "repeat(bi, 2)",
            "'LPAD': (VARCHAR(1), NUMBER(19,0), BINARY(8388608))",
        ),
        ("left(a, 1)", "'SUBSTR': (ARRAY, NUMBER(1,0), NUMBER(1,0))"),
        ("right(a, 1)", "'RIGHT2': (ARRAY, NUMBER(1,0))"),
        ("replace('x', a)", "'REPLACE': (VARCHAR(1), ARRAY)"),
        ("concat_ws('-', a)", "'CONCAT': (ARRAY)"),
        (
            "concat_ws(a, 'a', 'b')",
            "'CONCAT': (VARCHAR(1), ARRAY, VARCHAR(1))",
        ),
        ("trunc(d, a)", "'TRUNC': (DATE, ARRAY)"),
        (
            "add_months(d, bo)",
            "'DATE_ADDMONTHSEOMTODATE': (BOOLEAN, DATE)",
        ),
        (
            "add_months(v, bo)",
            "'DATE_ADDMONTHSEOMTOTIMESTAMP': (BOOLEAN, VARIANT)",
        ),
        // Two arguments are wrong, and a call in another one.
        ("repeat(v, bo)", "'*': (BOOLEAN, NUMBER(18,0))"),
        ("repeat(bi, bo)", "'*': (BOOLEAN, NUMBER(18,0))"),
        ("repeat(a, bo)", "'LENGTH': (ARRAY)"),
        ("max(round(bo))", "'ROUND': (BOOLEAN)"),
    ] {
        let (_, message) = s.error(call);
        let text = format!("Invalid argument types for function {function}");
        assert!(message.ends_with(&text), "{call}: {message}");
    }
}

/// What isn't read beside a NULL still makes the query one of an aggregate, but a
/// column doesn't have to be in the `GROUP BY` (asked on Snowflake on 2027-01-01).
#[test]
fn an_aggregate_beside_a_null_stays_one() {
    let s = Session::new();
    let run = |sql: &str| s.0.execute(&s.1, sql);
    run("insert into t select * from t").unwrap();
    for call in [
        "add_months(max(i), null)",
        "add_months(max(t), null)",
        "add_months(null, max(bo))",
        "trunc(max(i), null)",
        "trunc(null, max(i))",
        "trunc(max(d), null)",
        "round(max(i), null)",
        "round(null, max(i))",
        "ceil(max(i), null)",
        "ceil(null, max(i))",
        "floor(null, max(i))",
        "power(max(i), null)",
        "left(max(s), null)",
        "repeat(max(s), null)",
        "date_from_parts(max(i), null, 1)",
        "dateadd(day, null, max(d))",
        "dateadd(day, max(i), null)",
        "datediff(day, max(d), null)",
        "date_trunc(null, max(d))",
        "last_day(max(d), null)",
        "abs(round(max(i), null))",
        "abs(max(null))",
        "sign(max(null))",
        "ceil(trunc(max(i), null))",
        "floor(max(null), 1)",
        "nullifzero(zeroifnull(trunc(max(i), null)))",
        "to_date(trunc(max(i), null), 'YYYY')",
        "to_char(last_day(d, null), max(s))",
        "to_timestamp(trunc(max(i), null), 'YYYY')",
        "try_to_date(trunc(max(i), null), 'YYYY')",
    ] {
        for condition in ["", " where false"] {
            let out = run(&format!("select {call} from t{condition}"));
            let out = out.unwrap_or_else(|e| panic!("{call}: {}", e.error));
            assert_eq!(out.rows, [[Value::Null]], "{call}{condition}");
        }
    }
    for call in ["add_months", "round", "trunc"] {
        let out = run(&format!("select {call}(sum(i) over (), null) from t"));
        assert_eq!(out.unwrap().rows, vec![[Value::Null]; 2], "{call}");
    }
    for call in ["add_months", "round", "trunc"] {
        let out = run(&format!(
            "select nvl({call}(max(i), null), 5)::varchar from t"
        ));
        assert_eq!(out.unwrap().rows, [[Value::Text("5".into())]], "{call}");
    }
    for call in [
        "add_months(s, null)",
        "trunc(s, null)",
        "dateadd(day, null, d)",
    ] {
        let out = run(&format!("select {call} from t group by i"));
        assert_eq!(out.unwrap().rows, [[Value::Null]], "{call}");
    }
}

/// The number of arguments is looked at before their types.
#[test]
fn a_wrong_number_of_arguments_comes_first() {
    let s = Session::new();
    for (call, code) in [("repeat(a)", "000938"), ("repeat('a', bo, 1)", "000939")] {
        assert_eq!(s.error(call).0, code, "{call}");
    }
    for call in ["left(s, 1, true)", "concat_ws(a)"] {
        assert_ne!(s.error(call).0, "001044", "{call}");
    }
}
