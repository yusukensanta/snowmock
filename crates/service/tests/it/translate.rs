//! `TRANSLATE`, and the types that `POSITION` and `PARSE_IP` take. Each answer was asked
//! on Snowflake on 2027-01-02 (#1716).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

/// The value of each expression, or the code of its error.
fn check(cases: &[(&str, &str)]) {
    let clock = VirtualClock::starting_at(Timestamp::from_micros(0));
    let svc = Service::new(Arc::new(clock));
    let credentials = Credentials {
        account: None,
        user: Some("texts".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    svc.execute(&token, "create database d").unwrap();
    let table = "create table t as select to_binary('4141', 'HEX') b, 2::int i, \
        2::variant v, '12'::varchar s, '2024-01-31'::date d, true bo, array_construct(1) a, \
        object_construct('k', 1) o";
    svc.execute(&token, table).unwrap();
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
fn translate_writes_other_characters() {
    check(&[
        ("translate('abc', 'ab', 'ba')", "bac"),
        ("translate('abc', 'abc', '')", ""),
        ("translate('日本語', '日語', 'x')", "x本"),
        ("translate('a😀b', '😀', 'z')", "azb"),
        ("translate('ab', 'a', '😀')", "😀b"),
        // The last one counts.
        ("translate('abc', 'bb', 'xy')", "ayc"),
        ("translate('abc', 'bbb', 'xy')", "ac"),
        ("translate('abc', 'bb', 'x')", "ac"),
        // An accent is a character of its own.
        (
            "translate('e' || chr(769), 'e', 'a') = 'a' || chr(769)",
            "true",
        ),
        ("translate('abc', 'b', 'xy')", "100078"),
        ("translate('', 'a', 'xy')", "100078"),
        ("translate('abc', '', 'x')", "100078"),
        ("translate(s, s, s || 'a')", "100078"),
        ("translate('abc', 'a')", "000938"),
        ("translate('abc', 'a', 'b', 'c')", "000939"),
        ("translate(null, 'b', 'xy')", "null"),
        ("translate('abc', null, 'x')", "null"),
        (
            "(select listagg(translate(x, 'b', y)) from \
             (select column1 x, column2 y from values ('b', 'q'), (null, 'xyz')))",
            "q",
        ),
        (
            "(select listagg(translate(x, 'b', y)) from \
             (select column1 x, column2 y from values ('b', 'q'), ('c', 'xyz')))",
            "100078",
        ),
    ]);
}

/// A condition reads only the rows that the ones before it keep.
#[test]
fn translate_in_a_condition_is_read_in_its_turn() {
    let count = |condition: &str| {
        format!(
            "(select count(*) from (select column1 x, column2 y, column3 k from \
             values ('b', 'q', 1), ('c', 'xyz', 3), ('d', '1', 1)) where {condition})"
        )
    };
    check(&[
        (&count("length(y) < 2 and translate(x, 'b', y) = 'q'"), "1"),
        (
            &count("translate(x, 'b', y) = 'q' and length(y) < 2"),
            "100078",
        ),
        (&count("k = 1 and translate(x, 'b', y) = 'q'"), "1"),
        (&count("k = 3 or translate(x, 'b', y) = 'q'"), "2"),
        (&count("iff(k = 1, translate(x, 'b', y), 'q') = 'q'"), "2"),
    ]);
}

#[test]
fn position_takes_two_of_one_kind() {
    check(&[
        ("position(b, b)", "1"),
        ("position(x'41', x'414241', 2)", "3"),
        ("position(x'42', x'414241')", "2"),
        ("position(x'', x'414241')", "1"),
        ("position(x'', x'4142', 3)", "0"),
        ("position(x'42', x'4142', 3)", "0"),
        ("position(x'42', x'4142', -5)", "2"),
        // Not in the middle of a byte.
        ("position(x'1441', x'414241')", "0"),
        ("charindex(x'42', x'4142')", "2"),
        ("position(null::binary, x'4142')", "null"),
        ("position(x'42', x'4142', null)", "null"),
        ("position(b, s)", "001044"),
        ("position(s, b)", "001044"),
        ("position('1', b, 1)", "001044"),
        ("charindex(b, s)", "001044"),
        ("position(b, i)", "001044"),
        ("position(b, v)", "001044"),
        ("position(null, b)", "null"),
        ("position(b, null)", "null"),
        ("position(i, s)", "2"),
    ]);
}

#[test]
fn parse_ip_reads_texts_of_other_types() {
    let host = |call: &str| format!("{call}:host::varchar");
    check(&[
        ("parse_ip(i, 'INET')", "100188"),
        ("parse_ip(1.5, 'INET')", "100188"),
        ("parse_ip(d, 'INET')", "100188"),
        ("parse_ip(bo, 'INET')", "100188"),
        ("parse_ip(v, 'INET')", "100188"),
        ("parse_ip(b, 'INET')", "001044"),
        ("parse_ip(a, 'INET')", "001044"),
        ("parse_ip('1.2.3.4', b)", "001044"),
        ("parse_ip('1.2.3.4', a)", "001044"),
        ("parse_ip('1.2.3.4', d)", "100187"),
        ("parse_ip('1.2.3.4', i)", "100187"),
        ("parse_ip('1.2.3.4', 'INET', true)", "001044"),
        ("parse_ip('1.2.3.4', 'INET', a)", "001044"),
        ("parse_ip('1.2.3.4', 'INET', i)", "001015"),
        ("parse_ip('1.2.3.4', 'INET', 'a')", "100038"),
        ("parse_ip('x', 'INET', 0.4)", "100188"),
        ("parse_ip('x', 'INET', null)", "null"),
        (&host("parse_ip('1.2.3.4', 'INET', -1)"), "1.2.3.4"),
        (&host("parse_ip('1.2.3.4', 'INET', '1')"), "1.2.3.4"),
        (&host("parse_ip('1.2.3.4', 'INET', 1 + 1)"), "1.2.3.4"),
        (&host("parse_ip('1.2.3.4', 'INET', 1.5::float)"), "1.2.3.4"),
    ]);
}
