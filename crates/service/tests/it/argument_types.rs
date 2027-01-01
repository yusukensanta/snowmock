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

/// The number of arguments is looked at before their types.
#[test]
fn a_wrong_number_of_arguments_comes_first() {
    let s = Session::new();
    for (call, code) in [("repeat(a)", "000938"), ("repeat('a', bo, 1)", "000939")] {
        assert_eq!(s.error(call).0, code, "{call}");
    }
}
