//! Which types the functions of numbers and texts take (`argument_types.rs` in
//! `snowmock-exec`). Columns of each type are in `recorded_bulk/binary.txt` and
//! `more.txt`; what is here was asked on the account on 2027-01-01 (#1716), and
//! the calls that have to go on running.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

const TABLE: &str = "create table t as select to_binary('4141', 'HEX') b, '12'::varchar s, 2::int i, \
    1.5::float f, '13:45:06'::time t, '2024-01-31'::timestamp_ltz l, '2024-01-31'::date d, \
    true bo, to_uuid('3f2504e0-4f89-41d3-9a0c-0305e82c3301') u, 2::variant v, \
    array_construct(1) a, object_construct('k', 1) o";

fn session() -> (Service, String) {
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
    (svc, token)
}

#[test]
fn a_type_that_a_parameter_does_not_take_is_001044() {
    let (svc, token) = session();
    for call in [
        // Binary, where a text has to be, also when each argument is binary.
        "replace(b, b)",
        "replace(b, b, b)",
        "translate(b, b, b)",
        "split_part(b, b, 1)",
        "regexp_like(b, b)",
        "regexp_count(b, b)",
        "regexp_substr(b, b)",
        "regexp_instr(b, b)",
        "regexp_replace(b, b)",
        "repeat(b, 2)",
        // A UUID is no number, though a text is.
        "round(u)",
        "substr(s, u)",
        "round(1.55, t)",
        "round(1.55, l)",
        "round(bo)",
        "ceil(bo)",
        "floor(d, 1)",
        "split_part(s, 'a', bo)",
        "split_part(s, 'a', t)",
        "regexp_replace(s, 'a', 'b', true)",
        "substr(s, true, 1)",
        "substr(s, 1, d)",
        "substring(a, 1)",
        "left(o, 1)",
        "trunc(1.5, t)",
        "trunc(b, 1)",
        "trunc(bo, 1)",
        "repeat('a', true)",
        "repeat('a', d)",
        "add_months(1, 1)",
        "add_months(d, d)",
        "add_months(d, true)",
        "concat(s, a)",
        "concat_ws('-', s, o)",
        "date_from_parts(2024, d, 1)",
        "time_from_parts(1, 2, t)",
        "power(2, bo)",
        // In a condition and in an aggregate too.
        "count_if(round(bo) = 1)",
        "max(substr(a, 1))",
    ] {
        let sql = format!("select {call} from t");
        let error = svc.execute(&token, &sql).err().map(|e| e.error.code);
        assert_eq!(error.as_deref(), Some("001044"), "{call}");
    }
}

/// The number of arguments is looked at before their types.
#[test]
fn a_wrong_number_of_arguments_comes_first() {
    let (svc, token) = session();
    for call in ["left(s, 1, true)", "replace(a)", "repeat('a', true, 1)"] {
        let error = svc.execute(&token, &format!("select {call} from t"));
        let code = error.unwrap_err().error.code;
        assert_ne!(code, "001044", "{call}");
    }
}

#[test]
fn what_a_parameter_takes_goes_on_running() {
    let (svc, token) = session();
    for (call, expected) in [
        ("concat(b, b)", "41414141"),
        ("concat(b)", "4141"),
        ("concat_ws(b, b, b)", "414141414141"),
        ("left(b, 1)", "41"),
        ("right(b, 1)", "41"),
        ("substr(b, 1, 1)", "41"),
        ("lpad(b, 3, b)", "414141"),
        ("left(u, 2)", "3f"),
        ("substr(u, 1, 2)", "3f"),
        ("round(1.5, null, null)", "null"),
        ("add_months('2024-01-31', null)", "null"),
        ("add_months(1, null)", "null"),
        ("add_months(a, null)", "null"),
        ("add_months(null, 1)", "null"),
        ("trunc(bo, null)", "null"),
        ("add_months(d, 1)", "2024-02-29"),
        ("add_months(d, '1')", "2024-02-29"),
        ("add_months(d, v)", "2024-03-31"),
        // A text, a FLOAT and a VARIANT are read as the number.
        ("round(s)", "12"),
        ("round(v, 1)", "2"),
        ("substr('abcd', '2')", "bcd"),
        ("substr('abcd', f)", "bcd"),
        ("substr('abcd', v, i)", "bc"),
        ("substring('abcd' from 2 for 2)", "bc"),
        ("repeat('a', '2')", "aa"),
        ("repeat('a', v)", "aa"),
        ("repeat(bo, 2)", "truetrue"),
        ("repeat('a', null)", "null"),
        ("power(s, i)", "144"),
        ("trunc(d, 'month')", "2024-01-01"),
        ("trunc(1.55, 1)", "1.5"),
        ("trunc(s)", "12"),
        ("lpad(i, 3, 0)", "002"),
        ("lpad('x', 3, bo)", "trx"),
        ("replace(i, 2, bo)", "true"),
        ("concat(i, d, bo, v)", "22024-01-31true2"),
        ("split_part(f, '.', '2')", "5"),
        ("regexp_replace(i, '[0-9]', d)", "2024-01-31"),
        ("date_from_parts('2024', f, v)", "2024-02-02"),
    ] {
        let sql = format!("select ({call})::varchar from t");
        let out = svc.execute(&token, &sql);
        let out = out.unwrap_or_else(|e| panic!("{call}: {}", e.error));
        let got = match &out.rows[0][0] {
            Value::Null => "null".to_string(),
            Value::Text(text) => text.clone(),
            other => format!("{other:?}"),
        };
        assert_eq!(got, expected, "{call}");
    }
}
