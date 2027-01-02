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

/// The statistics of two columns read both as numbers, but some of them only ask whether
/// one of the two is there (recorded 2027-01-02, #1716).
#[test]
fn a_statistic_of_two_over_a_type_it_doesnt_read_is_001007() {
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
    // `{c}` is the argument of the type, which the call reads as a number.
    let calls = [
        "corr({c}, i)",
        "corr(i, {c})",
        "corr({c}, 'abc')",
        "corr({c}, i) over ()",
        "covar_pop({c}, i)",
        "covar_samp(i, {c})",
        "regr_slope({c}, i)",
        "regr_intercept(i, {c})",
        "regr_syy({c}, i)",
        "regr_syy(i, {c})",
        "regr_sxx(i, {c})",
        "regr_avgx(i, {c})",
        "regr_avgy({c}, i)",
    ];
    let mut wrong = Vec::new();
    for column in ["b", "d", "t", "n", "l", "z", "y", "o", "a"] {
        for call in calls {
            let call = call.replace("{c}", column);
            match svc.execute(&token, &format!("select {call} {from}")) {
                Err(e) if e.error.code == "001007" && e.error.sqlstate == "22023" => {}
                Err(e) => wrong.push(format!("{}: {call}", e.error.code)),
                Ok(_) => wrong.push(format!("answered: {call}")),
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // With another number of arguments, the count is what is wrong.
    for call in [
        "corr(d)",
        "corr(d, i, i)",
        "regr_slope(d)",
        "stddev(d, i)",
        "regr_r2(d)",
    ] {
        let error = svc
            .execute(&token, &format!("select {call} {from}"))
            .unwrap_err()
            .error;
        assert!(
            !["001007", "001044"].contains(&error.code.as_str()),
            "{call}: {}",
            error.code
        );
    }
}

/// `MEDIAN` and `PERCENTILE_CONT` order numbers (recorded 2027-01-02, #1716).
#[test]
fn a_median_of_a_type_it_doesnt_order_is_001010() {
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
                to_binary('00') y, object_construct() o, array_construct() a, 1 i)";
    let mut wrong = Vec::new();
    for column in ["d", "t", "n", "l", "z", "y", "o", "a"] {
        for call in [
            "median({c})",
            "median({c}) over ()",
            "percentile_cont(0.5) within group (order by {c})",
            "percentile_cont(0.5) within group (order by {c}) over ()",
        ] {
            let call = call.replace("{c}", column);
            match svc.execute(&token, &format!("select {call} {from}")) {
                Err(e) if e.error.code == "001010" && e.error.sqlstate == "42846" => {}
                Err(e) => wrong.push(format!("{}: {call}", e.error.code)),
                Ok(_) => wrong.push(format!("answered: {call}")),
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A `NULL` is read as a whole number where the result has a type of its own (recorded
/// 2027-01-02, #1716).
#[test]
fn a_null_has_the_types_of_a_whole_number() {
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
    let mut wrong = Vec::new();
    for (call, want) in [
        ("variance(null)", "NUMBER(38,6)"),
        ("var_samp(null)", "NUMBER(38,6)"),
        ("var_pop(null)", "NUMBER(38,6)"),
        ("var_pop(distinct null)", "NUMBER(38,6)"),
        ("variance(null) over ()", "NUMBER(38,6)"),
        ("kurtosis(null)", "NUMBER(38,12)"),
        ("kurtosis(null) over ()", "NUMBER(38,12)"),
    ] {
        let sql = format!("select system$typeof({call}), {call} is null");
        let got = match svc.execute(&token, &sql) {
            Ok(result) => format!("{:?}", result.rows[0]),
            Err(e) => e.error.code,
        };
        if !got.contains(want) || !got.contains("true") {
            wrong.push(format!("{call}: {got}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// `MIN` and `MAX` take no `ARRAY` and no `OBJECT`, over a window too (recorded
/// 2027-01-02, #1716).
#[test]
fn an_extreme_of_an_array_or_object_is_002016() {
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
    let from = "from (select array_construct(1) a, object_construct() o, 1 i)";
    let mut wrong = Vec::new();
    for call in [
        "max(a) over ()",
        "min(a) over (partition by i)",
        "max(o) over (order by i)",
        "min(o) over (order by i rows between 1 preceding and current row)",
        "max(a)",
    ] {
        match svc.execute(&token, &format!("select {call} {from}")) {
            Err(e) if e.error.code == "002016" && e.error.sqlstate == "22000" => {}
            Err(e) => wrong.push(format!("{}: {call}", e.error.code)),
            Ok(_) => wrong.push(format!("answered: {call}")),
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // A `VARIANT` that holds one is taken.
    svc.execute(&token, "select max(parse_json('[1]')) over ()")
        .unwrap();
}
