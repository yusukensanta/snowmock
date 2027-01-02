//! The casts to `DECFLOAT` that the type of the argument alone refuses (recorded
//! 2027-01-02, #1716). The type itself is missing (#1819).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn a_cast_to_decfloat_fails_as_snowflake_does_where_the_type_decides() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let login = svc.login(
        &Credentials {
            account: Some("acme".into()),
            user: Some("tester".into()),
        },
        &RequestedContext::default(),
    );
    let token = login.unwrap().session_token;
    let from = "from (select current_date d, '1:00'::time t, '2024-01-01'::timestamp_ntz n, \
                '2024-01-01'::timestamp_ltz l, '2024-01-01 +01:00'::timestamp_tz z, \
                to_binary('00') y, object_construct() o, array_construct() a, 1 i, \
                1.5::number(5,2) u, 1.5::float f, true b, parse_json('1') v, '1' s)";
    let mut wrong = Vec::new();
    let mut expect = |sql: String, code: &str| {
        let got = match svc.execute(&token, &sql) {
            Ok(_) => "answered".into(),
            Err(e) => e.error.code,
        };
        if got != code {
            wrong.push(format!("{got}, not {code}: {sql}"));
        }
    };
    for column in ["d", "t", "n", "l", "z", "y", "o", "a"] {
        expect(
            format!("select cast({column} as decfloat) {from}"),
            "001007",
        );
        expect(
            format!("select try_cast({column} as decfloat) {from}"),
            "001007",
        );
    }
    for column in ["i", "u", "f", "b", "v"] {
        expect(
            format!("select try_cast({column} as decfloat) {from}"),
            "001065",
        );
        // A value is what is missing.
        expect(format!("select {column}::decfloat {from}"), "SNOWMOCK-0001");
    }
    expect(
        format!("select cast(s as decfloat) {from}"),
        "SNOWMOCK-0001",
    );
    expect(
        format!("select try_cast(s as decfloat) {from}"),
        "SNOWMOCK-0001",
    );
    expect("select cast(null as decfloat)".into(), "SNOWMOCK-0001");
    // The engine drops the sort of a subquery without asking for its types, so a cast
    // there fails as it did, and doesn't run.
    for sql in [
        "select * from (select 1 i order by cast(current_date as decfloat)) q",
        "select count(*) from (select 1 i order by 1::decfloat)",
        "select cast(current_date as decfloat(10))",
    ] {
        expect(sql.into(), "SNOWMOCK-0001");
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
