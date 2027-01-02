//! `EQUAL_NULL` and `IS [NOT] DISTINCT FROM` cast a `VARIANT` on the right of a
//! `BOOLEAN`, an `ARRAY` or an `OBJECT`, as `=` does; `DECODE` doesn't here
//! (recorded 2027-01-02, #1716).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn a_null_safe_comparison_casts_as_a_comparison_does() {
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
            "select equal_null(true, to_variant('yes')), equal_null(false, to_variant('no')), \
             equal_null(true, parse_json('null')), equal_null([1], to_variant(1)), \
             true is distinct from to_variant('yes'), true is not distinct from to_variant('1')"
        ),
        bools(&[true, true, false, true, false, true])
    );
    // What stays: a VARIANT on the left, and DECODE, also beside what makes the
    // engine plan a statement a second time.
    for sql in [
        "select equal_null(to_variant(1), true), decode(true, to_variant(7), false, true)",
        "select equal_null(to_variant(1), true), decode(true, to_variant(7), false, true) \
         from (select to_variant(false) v) where not v",
    ] {
        let want = bools(&[false, true]);
        match svc.execute(&token, sql) {
            Ok(result) if !result.rows.is_empty() => assert_eq!(result.rows[0], want, "{sql}"),
            Ok(_) => {}
            Err(e) => panic!("{sql}: {}", e.error),
        }
    }
    for sql in [
        "select equal_null(true, to_variant('x'))",
        "select true is not distinct from to_variant(7)",
        "select equal_null(object_construct('a', 1), to_variant(5))",
    ] {
        let error = svc.execute(&token, sql).unwrap_err().error;
        assert_eq!(error.code, "100071", "{sql}");
    }
}

/// The mark on a `DECODE`'s search changes nothing else, also in a statement that
/// is planned a second time for its `NOT v`.
#[test]
fn a_decode_planned_twice_keeps_its_answers() {
    let clock = Arc::new(VirtualClock::starting_at(Timestamp::from_micros(0)));
    let svc = Service::new(clock);
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    svc.execute(&token, "create database d").unwrap();
    svc.execute(&token, "create table t (u uuid, d date, v variant)")
        .unwrap();
    svc.execute(
        &token,
        "insert into t select uuid_string(), '2026-01-01', to_variant(false)",
    )
    .unwrap();

    let result = svc.execute(&token, "select decode(u, u, 1, 0), not v from t");
    assert_eq!(result.unwrap().rows.len(), 1);
    let error = svc.execute(&token, "select decode(d, 1, 'a'), not v from t");
    let message = error.unwrap_err().error.message;
    assert!(!message.contains("snowmock_"), "{message}");
}

/// With a column as their value, `DECODE` and `CASE x WHEN` answer as `=` does.
#[test]
fn a_decode_of_a_column_casts_as_a_comparison_does() {
    let clock = Arc::new(VirtualClock::starting_at(Timestamp::from_micros(0)));
    let svc = Service::new(clock);
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let run = |sql: &str| svc.execute(&token, sql);
    run("create database d").unwrap();
    run("create table t (b boolean, v variant)").unwrap();
    run("insert into t select true, to_variant('yes')").unwrap();

    let text = |t: &str| Value::Text(t.into());
    let row = run(
        "select decode(b, v, 'y', 'n'), case b when v then 'y' else 'n' end, \
         decode(b, false, 'f', v, 'y', 'n'), \
         decode(false, to_variant('no'), 'y', 'n'), decode(true, v, 'y', 'n'), \
         case true when v then 'y' else 'n' end from t",
    )
    .unwrap()
    .rows
    .remove(0);
    // The last two have a constant TRUE, whose rule is another one.
    assert_eq!(row, ["y", "y", "y", "y", "n", "n"].map(text));
    // A value that holds a long conditional is evaluated once, and casts too.
    let list = (1..=40)
        .map(|n| n.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let long = format!("case when 1 in ({list}) then b else b end");
    let row = run(&format!(
        "select decode({long}, v, 'y', false, 'f', 'n') from t"
    ))
    .unwrap()
    .rows
    .remove(0);
    assert_eq!(row, [text("y")]);
    run("update t set v = to_variant('x')").unwrap();
    for sql in [
        "select decode(b, v, 'y', 'n') from t",
        "select case b when v then 'y' end from t",
    ] {
        assert_eq!(run(sql).unwrap_err().error.code, "100071", "{sql}");
    }
}
