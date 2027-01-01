//! A `NUMBER` as a text argument has the digits of its scale (recorded
//! 2027-01-01, #1716, `recorded_bulk/binary.txt` and `more.txt`; the keys, the
//! separators and the literals with a statement of their own).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn a_number_is_written_with_its_scale() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("numbers".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for (expression, expected) in [
        ("split(n, '.')::varchar", r#"["12","50"]"#),
        ("split(n * 2, '.')::varchar", r#"["25","00"]"#),
        ("split('a12.50b', n)::varchar", r#"["a","b"]"#),
        ("split('a12.5b', n)::varchar", r#"["a12.5b"]"#),
        ("strtok_to_array(n)::varchar", r#"["12.50"]"#),
        ("strtok(100::number(10,3), '.', 2)", "000"),
        (
            "object_insert(object_construct(), n, 1)::varchar",
            r#"{"12.50":1}"#,
        ),
        ("array_to_string(array_construct('a', 'b'), n)", "a12.50b"),
        (
            "object_delete(object_construct('12.50', 1, '12.5', 2), n)::varchar",
            r#"{"12.5":2}"#,
        ),
        (
            "object_pick(object_construct('12.50', 1, '12.5', 2), n)::varchar",
            r#"{"12.50":1}"#,
        ),
        (
            r#"get_ignore_case(parse_json('{"12.50": 1, "12.5": 2}'), n)::varchar"#,
            "1",
        ),
        // A whole number, a float and a literal have no zeros to keep.
        ("split(i, '.')::varchar", r#"["3"]"#),
        ("split(f, '.')::varchar", r#"["0","5"]"#),
        ("split(12.50, '.')::varchar", r#"["12","5"]"#),
        ("split(1.0, '.')::varchar", r#"["1"]"#),
        // In a VARIANT a number has no scale.
        ("split(n::variant, '.')::varchar", r#"["12","5"]"#),
        ("array_construct(n)::varchar", "[12.5]"),
    ] {
        let sql = format!(
            "select {expression} from (select 12.5::number(10,2) n, 3::int i, 0.5::float f)"
        );
        let out = svc.execute(&token, &sql);
        let out = out.unwrap_or_else(|e| panic!("{expression}: {}", e.error));
        assert_eq!(out.rows[0][0], Value::text(expected), "{expression}");
    }
}
