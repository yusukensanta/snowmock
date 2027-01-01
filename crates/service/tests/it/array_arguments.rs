//! What the functions of arrays make of an argument that is no array or no number
//! (`variant/arrays.rs` in `snowmock-exec`). Each answer was asked on Snowflake on
//! 2027-01-01 (#1716).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

const TABLE: &str = "create table t as select array_construct(3, 1, 2) a, \
    object_construct('k', 1) o, 2::int i, 1.5::float f, true bo, 'abc'::varchar s, \
    '2024-01-31'::date d, 7::variant v, '1'::varchar z";

/// The value of each expression, or the code of its error.
fn check(cases: &[(&str, &str)]) {
    let clock = VirtualClock::starting_at(Timestamp::from_micros(0));
    let svc = Service::new(Arc::new(clock));
    let credentials = Credentials {
        account: None,
        user: Some("arrays".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    svc.execute(&token, "create database d").unwrap();
    svc.execute(&token, TABLE).unwrap();
    for (call, expected) in cases {
        let got = match svc.execute(&token, &format!("select ({call})::varchar from t")) {
            Ok(out) => match &out.rows[0][0] {
                Value::Null => "null".to_string(),
                Value::Text(text) => text.clone(),
                other => format!("{other:?}"),
            },
            Err(e) => e.error.code,
        };
        assert_eq!(got, *expected, "{call}");
    }
}

#[test]
fn what_has_to_hold_an_array() {
    check(&[
        ("array_cat(i, a)", "100098"),
        ("array_cat(a, i)", "100098"),
        ("array_cat(a, o)", "100098"),
        ("array_cat(bo, v)", "100098"),
        ("array_cat(a, s)", "001044"),
        ("array_cat(a, d)", "001044"),
        ("array_cat(i, null)", "null"),
        ("array_cat(null, i)", "null"),
        ("array_cat(o, null)", "null"),
        ("array_compact(i)", "100098"),
        ("array_compact(bo)", "100098"),
        ("array_compact(f)", "100098"),
        ("array_compact(s)", "001044"),
        ("array_compact(d)", "001044"),
        ("array_to_string(i, ',')", "100098"),
        ("array_to_string(o, ',')", "100098"),
        ("array_to_string(v, ',')", "100098"),
        ("array_to_string(s, ',')", "001044"),
        ("array_to_string(a, a)", "001044"),
        ("array_to_string(null, a)", "001044"),
        ("array_to_string(i, null)", "null"),
        ("array_to_string(o, null)", "null"),
    ]);
}

#[test]
fn array_to_string_writes_json_and_no_json_null() {
    check(&[
        ("array_to_string([[1,2], 3], '-')", "[1,2]-3"),
        ("array_to_string([3, [1,2], [4]], '-')", "3-[1,2]-[4]"),
        ("array_to_string([[]], ',')", "[]"),
        ("array_to_string([null, [1]], ',')", ",[1]"),
        (r#"array_to_string(['a', {'b':2}], ',')"#, r#"a,{"b":2}"#),
        (
            "array_to_string(array_construct(1, [2,null]), ',')",
            "1,[2,undefined]",
        ),
        (
            "array_to_string(parse_json('[1,[2,null]]'), ',')",
            "1,[2,null]",
        ),
        ("array_to_string(array_construct(1, null, 2), ',')", "1,,2"),
        ("array_to_string(a, i)", "32122"),
        ("array_to_string(parse_json('[1,null,2]'), ',')", "100071"),
        ("array_to_string([parse_json('null'), 1], ',')", "100071"),
        (
            "array_to_string(parse_json('[1,null]')::array, null)",
            "null",
        ),
    ]);
}

#[test]
fn a_number_can_be_a_text_or_in_a_variant() {
    check(&[
        ("array_remove_at([1,2,3], '1')", "[1,3]"),
        ("array_remove_at([1,2,3], z)", "[1,3]"),
        ("array_remove_at([1,2,3], ' 1 ')", "[1,3]"),
        ("array_remove_at([1,2,3], '1e0')", "[1,3]"),
        ("array_remove_at([1,2,3], '1.5')", "[1,2]"),
        (
            "array_remove_at([1,2,3], '1.49999999999999999999999999')",
            "[1,3]",
        ),
        ("array_remove_at([1,2,3], parse_json('\"1\"'))", "[1,3]"),
        ("array_remove_at([1,2,3], parse_json('true'))", "[1,3]"),
        ("array_remove_at([1,2,3], parse_json('1.5'))", "[1,2]"),
        ("array_remove_at([1,2,3], parse_json('null'))", "null"),
        ("array_slice([1,2,3], '1', '2')", "[2]"),
        ("array_slice([1,2,3], '0', parse_json('\"2\"'))", "[1,2]"),
        ("array_generate_range('0.5', 3)", "[1,2]"),
        ("array_generate_range(0, 3, '1')", "[0,1,2]"),
        ("array_insert([1,2,3], '1', 9)", "[1,9,2,3]"),
        ("array_repeat(1, '2')", "[1,1]"),
        ("strtok('a b c', ' ', '2')", "b"),
        ("array_remove_at([1,2,3], '1e-40')", "[2,3]"),
        ("array_remove_at([1,2,3], '.')", "[2,3]"),
        ("array_remove_at([1,2,3], '1e')", "[1,3]"),
        ("array_slice([1,2,3], 1e8::float, 5)", "[]"),
        ("array_slice([1,2,3], parse_json('999999999'), 5)", "[]"),
        (
            "array_generate_range('3000000000', '3000000002')",
            "[3000000000,3000000001]",
        ),
        // A constant NULL is looked at first.
        ("array_remove_at(null::array, 'x')", "null"),
        ("array_remove_at(null, 'x')", "null"),
        ("array_slice([1,2,3], null, 'x')", "null"),
    ]);
}

#[test]
fn what_is_no_number_fails() {
    check(&[
        ("array_remove_at([1,2,3], 'x')", "100038"),
        ("array_remove_at([1,2,3], s)", "100038"),
        ("array_remove_at([1,2,3], '')", "100038"),
        ("array_slice([1,2,3], 'x', 2)", "100038"),
        ("array_slice([1,2,3], '99999999999999999999', 5)", "100038"),
        ("array_remove_at([1,2,3], parse_json('\"x\"'))", "100071"),
        ("array_remove_at([1,2,3], parse_json('[1]'))", "100071"),
        ("array_remove_at([1,2,3], d::variant)", "100071"),
        ("array_slice([1,2,3], parse_json('\"x\"'), 2)", "100071"),
        ("array_generate_range(0, parse_json('\"x\"'))", "100071"),
        ("array_insert([1,2,3], parse_json('\"x\"'), 9)", "100071"),
        ("array_repeat(1, parse_json('\"x\"'))", "100071"),
        ("strtok('a b c', ' ', parse_json('\"x\"'))", "100071"),
        ("array_remove_at([1,2,3], true)", "001044"),
        ("array_remove_at([1,2,3], d)", "001044"),
        ("array_remove_at([1,2,3], [1])", "001044"),
        ("array_slice([1,2,3], true, 2)", "001044"),
        ("array_generate_range(0, true)", "001044"),
        ("array_insert([1,2,3], true, 9)", "001044"),
        ("array_repeat(1, true)", "001044"),
        ("strtok('a b c', ' ', true)", "001044"),
    ]);
}

#[test]
fn a_place_has_nine_digits_or_32_bits() {
    check(&[
        ("array_slice([1,2,3], 3000000000, 5)", "100039"),
        ("array_slice([1,2,3], -3000000000, 5)", "100039"),
        ("array_slice([1,2], 0, 2147483647)", "[1,2]"),
        ("array_slice([1,2], 0, 2147483648)", "100039"),
        ("array_slice([1,2], -2147483648, 1)", "[1]"),
        ("array_slice([1,2], -2147483649, 1)", "100039"),
        ("array_slice([1,2], 0, 2147483647.4)", "[1,2]"),
        ("array_slice([1,2], 0, '999999999')", "[1,2]"),
        ("array_slice([1,2], 0, '1000000000')", "100039"),
        ("array_slice([1,2], 0, '999999999.5')", "100039"),
        ("array_slice([1,2], 0, 999999999.5::float)", "100046"),
        ("array_slice([1,2], 0, parse_json('999999999.4'))", "[1,2]"),
        ("array_slice([1,2,3], '2000000000', 5)", "100039"),
        ("array_slice([1,2,3], 9223372036854775807, 5)", "100039"),
        ("array_slice([1,2,3], 99999999999999999999, 5)", "100038"),
        ("array_slice([1,2,3], 1e9::float, 5)", "100046"),
        (
            "array_slice([1,2,3], parse_json('1000000000'), 5)",
            "100046",
        ),
        ("array_slice([1,2,3], parse_json('1e30'), 5)", "100046"),
        (
            "array_slice([1,2,3], parse_json('\"3000000000\"'), 5)",
            "100071",
        ),
        ("array_remove_at([1,2,3], 3000000000)", "100039"),
        ("array_remove_at([1,2,3], 'NaN'::float)", "100046"),
        (
            "array_remove_at([1,2,3], to_variant('NaN'::float))",
            "100046",
        ),
        ("array_remove_at([1,2,3], 'NaN')", "100038"),
        ("array_remove_at([1,2,3], 'inf'::float)", "100046"),
        ("array_generate_range(0, 'NaN'::float)", "100046"),
        ("array_generate_range(0, 1e30::float)", "100046"),
        ("array_repeat(1, 'NaN'::float)", "100046"),
        ("array_insert([1,2,3], '3000000000', 5)", "100039"),
        ("strtok('a b', ' ', 3000000000)", "100039"),
        ("array_remove_at([1,2,3], '1\u{3000}')", "100038"),
        (
            "array_remove_at([1,2,3], to_variant('1\u{3000}'))",
            "100071",
        ),
    ]);
}
