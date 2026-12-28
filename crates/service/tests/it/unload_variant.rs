//! A `VARIANT` unloaded to Parquet is written as a cast to `VARCHAR` gives it
//! (#1176), and to CSV as its JSON text, as recorded on Snowflake 2026-12-28.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

/// Expressions of a `VARIANT`.
const VALUES: [&str; 30] = [
    "'abc'::variant",
    "''::variant",
    "'a\"b'::variant",
    "'a\\\\b'::variant",
    "'a\\nb'::variant",
    "'null'::variant",
    "'[1]'::variant",
    "parse_json('null')",
    "parse_json('\"x\"')",
    "'2024-01-02'::date::variant",
    "'01:02:03.5'::time::variant",
    "'2024-01-02 03:04:05.123456789'::timestamp_ntz::variant",
    "'2024-01-02 03:04:05'::timestamp_ltz::variant",
    "'2024-01-02 03:04:05 +0530'::timestamp_tz::variant",
    "x'ab'::variant",
    "true::variant",
    "1::variant",
    "1.50::number(5,2)::variant",
    "parse_json('1.50')",
    "12345678901234567890123456789012345678::variant",
    "191.2::float::variant",
    "1e22::float::variant",
    "'NaN'::float::variant",
    "'-inf'::float::variant",
    "parse_json('{\"b\": 1, \"a\": \"x\"}')",
    "parse_json('[1, \"a\", null]')",
    "object_construct('d', '2024-01-02'::date, 'f', 1.5::float)",
    "array_construct('2024-01-02 03:04:05'::timestamp_ltz)",
    "object_construct()",
    "null::variant",
];

#[test]
fn a_variant_in_a_parquet_file_is_its_text() {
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
    let rows = |sql: &str| {
        let out = svc.execute(&token, sql);
        out.unwrap_or_else(|e| panic!("{sql}: {}", e.error)).rows
    };
    for setup in [
        "create database d",
        "use schema d.public",
        "alter session set timezone = 'Asia/Tokyo'",
        "create stage s",
        "create file format p type = parquet",
        "create file format raw type = csv field_delimiter = '|'",
    ] {
        rows(setup);
    }
    let mut wrong = String::new();
    for (i, value) in VALUES.iter().enumerate() {
        rows(&format!(
            "copy into @s/p{i}/ from (select {value} v) file_format = (type = parquet) header = true"
        ));
        let read = rows(&format!(
            "select $1:V::varchar from @s/p{i}/ (file_format => p)"
        ));
        let cast = rows(&format!("select ({value})::varchar"));
        if read != cast {
            wrong = format!("{wrong}\n{value}: {read:?}, cast {cast:?}");
        }
    }
    assert!(wrong.is_empty(), "{wrong}");
    // JSON `null` in a column that is `NOT NULL` fails.
    rows("create table nn(v variant not null)");
    rows("insert into nn select parse_json('null')");
    for source in ["nn", "(select v from nn)"] {
        let sql = format!("copy into @s/nn/ from {source} file_format = (type = parquet)");
        let error = svc.execute(&token, &sql).unwrap_err().error;
        assert_eq!(error.code, "100071", "{sql}: {error}");
    }
    // CSV keeps the quotes and `null`; `OBJECT` and `ARRAY` columns are as before.
    rows(
        "copy into @s/c/ from (select 'abc'::variant, parse_json('null'), x'ab'::variant) \
         file_format = (type = csv compression = none)",
    );
    assert_eq!(
        rows("select $1 from @s/c/ (file_format => raw)"),
        vec![vec![Value::Text("\"abc\",null,\"AB\"".into())]]
    );
}
