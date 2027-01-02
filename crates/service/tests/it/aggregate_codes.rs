//! An aggregate that adds or squares refuses a type that is no number with `001044`
//! (recorded 2027-01-02, #1716).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn an_aggregate_over_a_type_it_doesnt_take_is_001044() {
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
    let from = "from (select true b, current_date d, '1:00'::time t, '2024-01-01'::timestamp_ntz \
                n, '2024-01-01'::timestamp_ltz l, '2024-01-01 +01:00'::timestamp_tz z, \
                to_binary('00') y, object_construct() o, array_construct() a, 1 i)";
    let mut wrong = Vec::new();
    for column in ["b", "d", "t", "n", "l", "z", "y", "o", "a"] {
        for call in [
            "sum({c})",
            "sum(distinct {c})",
            "sum({c}) over ()",
            "avg({c})",
            "stddev({c})",
            "stddev_pop({c})",
            "variance({c})",
            "var_samp({c})",
            "var_pop({c})",
            "regr_r2({c}, i)",
            "regr_r2(i, {c})",
        ] {
            let sql = format!("select {} {from}", call.replace("{c}", column));
            match svc.execute(&token, &sql) {
                Err(e) if e.error.code == "001044" => {
                    // A type of the engine's is never in the message.
                    let engine = ["Date32", "Boolean", "Utf8", "Binary.", "NTZ.", "Struct"];
                    if engine.iter().any(|name| e.error.message.contains(name)) {
                        wrong.push(format!("{}: {call} of {column}", e.error.message));
                    }
                }
                Err(e) => wrong.push(format!("{}: {call} of {column}", e.error.code)),
                Ok(_) => wrong.push(format!("answered: {call} of {column}")),
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    let refused = svc
        .execute(&token, &format!("select regr_count(distinct i, i) {from}"))
        .unwrap_err();
    assert_eq!(refused.error.code, "001014");
}
