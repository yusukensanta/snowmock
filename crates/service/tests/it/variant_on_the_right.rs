//! A comparison of a `BOOLEAN`, an `ARRAY` or an `OBJECT` with a `VARIANT` on the
//! right casts the `VARIANT` to it, as on Snowflake (recorded 2027-01-01, #1716).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn a_variant_on_the_right_is_cast_to_the_left_side() {
    let clock = Arc::new(VirtualClock::starting_at(Timestamp::from_micros(0)));
    let svc = Service::new(clock);
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let row = |sql: &str| svc.execute(&token, sql).unwrap().rows.remove(0);
    let bools = |values: &[bool]| {
        values
            .iter()
            .map(|v| Value::Boolean(*v))
            .collect::<Vec<_>>()
    };

    assert_eq!(
        row(
            "select true = to_variant('yes'), true < to_variant('false'), \
             array_construct(3) = to_variant(3), array_construct(3, 1) < to_variant(4), \
             array_construct(3) between to_variant(1) and to_variant(5)"
        ),
        bools(&[true, false, true, true, true])
    );
    // What stays: on the left, the two are compared as `VARIANT` values.
    assert_eq!(
        row("select to_variant(1) = true, to_variant(7) > true, \
             to_variant(3) = array_construct(3), to_variant(1) = 1"),
        bools(&[false, true, false, true])
    );
    // A VARIANT that holds the text "true", on either side.
    assert_eq!(
        row(
            "select true = parse_json('\"true\"'), parse_json('\"true\"') = true, \
             nullif(true, parse_json('\"true\"')) is null"
        ),
        bools(&[true, false, true])
    );
    // `CASE x WHEN` too has the rule of `DECODE`.
    assert_eq!(
        row(
            "select case true when to_variant('x') then 'y' else 'n' end = 'n', \
             case true when to_variant('1') then 'y' else 'n' end = 'n'"
        ),
        bools(&[true, true])
    );
    // `DECODE` compares as before: on Snowflake a text that is no truth value
    // doesn't fail in it.
    assert_eq!(
        row("select decode(true, to_variant('x'), 'y', 'n') = 'n', \
             decode(true, to_variant('yes'), 'y', 'n') = 'n'"),
        bools(&[true, true])
    );
    for sql in [
        "select true <> to_variant(2)",
        "select true = to_variant(7)",
        "select true in (to_variant(7), to_variant(8))",
        "select object_construct('a', 1) = to_variant('abc')",
    ] {
        let error = svc.execute(&token, sql).unwrap_err().error;
        assert_eq!(error.code, "100071", "{sql}");
    }
}
