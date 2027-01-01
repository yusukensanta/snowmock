//! What the key of a `GET` finds, by its type, and what `GET` and `GET_PATH`
//! find in a number (recorded 2027-01-01, #1716).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

const TABLE: &str = r#"create table t as select
    parse_json('["x","y","z"]')::array a,
    parse_json('{"1":"k1","1.00":"k100","1.5":"k15","true":"kt","2024-02-29":"kd","x":"kx"}')::object o,
    1::number(10,2) n1, 1.5::number(10,2) n15, 1::float f1, 1.5::float f15, 0.5::float f05,
    true bo, '1'::varchar t1, '2024-02-29'::date d, parse_json('1') v1, parse_json('"1"') vs,
    parse_json('1.0') v10, parse_json('1.5') v15, parse_json('"x"') vx, parse_json('true') vt,
    parse_json('null') vn, null::int ni, null::varchar nt"#;

struct Session(Service, String);

impl Session {
    fn new() -> Self {
        let clock = VirtualClock::starting_at(Timestamp::from_micros(0));
        let svc = Service::new(Arc::new(clock));
        let credentials = Credentials {
            account: None,
            user: Some("keys".into()),
        };
        let login = svc.login(&credentials, &RequestedContext::default());
        let session = Self(svc, login.unwrap().session_token);
        session.0.execute(&session.1, "create database d").unwrap();
        session.0.execute(&session.1, TABLE).unwrap();
        session
    }

    /// The value of `expression` over the table's row, or the code of its error.
    fn answer(&self, expression: &str) -> String {
        let sql = format!("select {expression} from t");
        match self.0.execute(&self.1, &sql) {
            Ok(out) => match &out.rows[0][0] {
                Value::Null => "null".into(),
                Value::Text(text) => text.clone(),
                other => format!("{other:?}"),
            },
            Err(e) => e.error.code,
        }
    }
}

#[test]
fn a_number_is_an_index_and_any_other_key_a_name() {
    let s = Session::new();
    for (key, element, attribute) in [
        ("1", "y", "null"),
        ("n1", "y", "null"),
        ("n15", "z", "null"),
        ("f1", "null", "k1"),
        ("f15", "null", "k15"),
        ("f05", "null", "null"),
        ("-1.5::float", "null", "null"),
        ("bo", "null", "kt"),
        ("true", "null", "kt"),
        ("t1", "null", "k1"),
        ("'1'", "null", "k1"),
        ("d", "null", "kd"),
        ("v1", "null", "k1"),
        ("vs", "null", "k1"),
        ("v10", "null", "k1"),
        ("v15", "null", "k15"),
        ("vx", "null", "kx"),
        ("vt", "null", "kt"),
        ("vn", "null", "null"),
        ("ni", "null", "null"),
        ("nt", "null", "null"),
        ("-1", "001852", "001852"),
        ("a", "001044", "001044"),
        ("o", "001044", "001044"),
        ("to_binary('78', 'HEX')", "001044", "001044"),
    ] {
        for cast in ["", "::variant"] {
            let of = |value: &str| s.answer(&format!("get({value}{cast}, {key})::varchar"));
            assert_eq!(of("a"), element, "a{cast}, {key}");
            assert_eq!(of("o"), attribute, "o{cast}, {key}");
        }
    }
    for (expression, expected) in [
        ("a[n1]::varchar", "y"),
        ("a[f1]::varchar", "null"),
        ("a[v1]::varchar", "null"),
        ("a[bo]::varchar", "null"),
        ("o[vx]::varchar", "kx"),
        ("o[v1]::varchar", "k1"),
        ("o[n1]::varchar", "null"),
        (
            "get(object_construct('13:45:06', 1), '13:45:06'::time)::varchar",
            "1",
        ),
        (
            "get(object_construct('2024-02-29 13:45:06.789', 1), \
             '2024-02-29 13:45:06.789'::timestamp_ntz)::varchar",
            "1",
        ),
    ] {
        assert_eq!(s.answer(expression), expected, "{expression}");
    }
}

#[test]
fn a_path_into_a_number_or_a_boolean_leads_nowhere() {
    let s = Session::new();
    for expression in [
        "get(5, 1)",
        "get(n1, 'a')",
        "get(f1, f1)",
        "get(bo, d)",
        "get(ni, 1)",
        "get(5, null)",
        "get_path(5, 'a')",
        "get_path(bo, '[0]')",
        "n1[0]",
        "n1['a']",
        "n1:a",
    ] {
        assert_eq!(
            s.answer(&format!("{expression}::varchar")),
            "null",
            "{expression}"
        );
    }
    assert_eq!(s.answer("system$typeof(get(5, 1))"), "VARIANT[LOB]");
    for (expression, code) in [
        ("get(5, -1)", "001852"),
        ("get(5, a)", "001044"),
        ("get('x', 1)", "001044"),
        ("get(t1, 1)", "001044"),
        ("get(d, 1)", "001044"),
        ("get_path(5, 'a..b')", "001842"),
        ("get_path(t1, 'a')", "001044"),
    ] {
        assert_eq!(s.answer(expression), code, "{expression}");
    }
}
