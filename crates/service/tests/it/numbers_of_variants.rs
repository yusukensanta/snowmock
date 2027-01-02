//! What the functions of numbers and bits make of a `VARIANT` or a text that is no
//! number, and of one beside a NULL. Each answer was asked on Snowflake on
//! 2027-01-01 (#1716).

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
        user: Some("numbers".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    svc.execute(&token, "create database d").unwrap();
    let table = "create table t as select 'abc'::varchar s, parse_json('\"abc\"') v, 2::int i";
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
fn a_function_of_bits_casts_a_variant_to_fixed() {
    check(&[
        ("bitnot(v)", "100071"),
        ("bitand(v, 1)", "100071"),
        ("bitshiftleft(1, v)", "100071"),
        ("getbit(v, 1)", "100071"),
        ("bitmap_bucket_number(v)", "100071"),
        ("bitmap_bit_position(v)", "100071"),
        ("width_bucket(v, 0, 10, 2)", "100071"),
        ("width_bucket(s, 0, 10, 2)", "100038"),
        ("width_bucket(5, 0, 10, v)", "100071"),
        ("width_bucket(5, 0, 10, s)", "100038"),
        ("width_bucket(5, 0, v, 5)", "100071"),
        ("width_bucket(5, 0, parse_json('true'), 5)", "6"),
        ("width_bucket(parse_json('5'), 0, 10, 5)", "3"),
        ("width_bucket(5, 0, parse_json('10'), parse_json('5'))", "3"),
        ("bitand(s, 1)", "100038"),
        ("bitand(parse_json('[1]'), 15)", "100071"),
        ("bitand(parse_json('\"0x0f\"'), 15)", "100071"),
        ("bitand(to_binary('0F')::variant, 15)", "100071"),
        ("bitand(parse_json('1e39'), 15)", "100046"),
        ("bitand(parse_json('\"12\"'), 4)", "4"),
        ("bitand(parse_json('7.5'), 15)", "8"),
        ("bitand(parse_json('true'), 15)", "1"),
        ("bitand(parse_json('\"1e1\"'), 15)", "10"),
        ("bitand(parse_json('null'), 15)", "null"),
        ("getbit(11, parse_json('true'))", "1"),
        (
            "bitand(to_binary('ff'), to_binary('0f0f'), parse_json('\"left\"'))",
            "000F",
        ),
        ("bitmap_absolute_position(parse_json('-1'), 0)", "-32768"),
    ]);
}

/// A `VARIANT` or a `FLOAT` is cast to 18 digits, where a number keeps its 38 (2027-01-02).
#[test]
fn a_variant_or_float_has_eighteen_digits() {
    check(&[
        ("bitand(999999999999999999::variant, 6)", "6"),
        ("bitand(1000000000000000000::variant, 6)", "100046"),
        ("bitand(1e18::float, 6)", "100046"),
        ("bitand(999999999999999000::float, 15)", "0"),
        ("bitand('nan'::float, 6)", "100046"),
        ("bitnot(1e18::float)", "100046"),
        ("getbit(1e18::float, 1)", "100046"),
        ("bitshiftleft(1, 1e18::float)", "100046"),
        ("width_bucket(1, 1, 3, 1e18::float)", "100046"),
        ("bitxor_agg(1e20::float)", "100046"),
        ("bitand_agg(1000000000000000000::variant)", "100046"),
        ("bitand_agg(v)", "100071"),
        ("bitor_agg(parse_json('true'))", "1"),
        ("bitand_agg(parse_json('7.5'))", "8"),
        ("bitand_agg(parse_json('null'))", "null"),
        ("bitand_agg(s)", "100038"),
        ("bitmap_construct_agg(v)", "100071"),
        ("bitand(-9223372036854775808::variant, 6)", "100046"),
        ("bitand(999999999999999999.6::variant, 6)", "100046"),
        ("bitand(1e17::float::variant, 6)", "0"),
        ("bitand(1e18::float::variant, 6)", "100046"),
        ("bitand('999999999999999999'::variant, 6)", "6"),
        ("bitand('1000000000000000000'::variant, 6)", "100071"),
        ("bitand(123456789012345678901234567890, 6)", "2"),
        ("bitnot(1000000000000000000::variant)", "100046"),
        ("bitshiftleft(1, 999999999999999999::variant)", "0"),
        ("bitshiftleft(1, 1000000000000000000::variant)", "100046"),
        ("bitmap_bit_position(3000000000::variant)", "24063"),
        (
            "bitmap_bit_position(1000000000000000000::variant)",
            "100046",
        ),
        ("left('abc', 3000000000::variant)", "abc"),
        ("left('abc', 1000000000000000000::variant)", "100046"),
        (
            "split_part('a.b', '.', 1000000000000000000::variant)",
            "100046",
        ),
        (
            "width_bucket(1, 1, 3, 1000000000000000000::variant)",
            "100046",
        ),
    ]);
}

#[test]
fn beside_a_null_nothing_is_read() {
    check(&[
        ("bitand(v, null)", "null"),
        ("bitand(s, null)", "null"),
        ("round(v, null)", "null"),
        ("haversine(v, null, 1, 1)", "null"),
        ("width_bucket(null, v, 10, 2)", "null"),
        ("bitand(1e18::float, null)", "null"),
        ("bitand(1e18::float, null::int)", "null"),
        ("bitshiftleft(1e18::float, null)", "null"),
        ("getbit(1e18::float, null)", "null"),
        ("width_bucket(null, 1, 3, 1e18::float)", "null"),
        ("atan2(s, null)", "null"),
        ("log(s, null)", "null"),
        ("mod('abc', null)", "null"),
        ("power('abc', null)", "null"),
        ("bitand('abc', null)", "null"),
        // It makes a 0 of the NULL.
        ("div0null(v, null)", "100071"),
    ]);
}

/// What isn't read decides which rows there are all the same.
#[test]
fn an_aggregate_beside_a_null_stays_one() {
    check(&[
        // No row at all would be NULL.
        (
            "(select mod(max(s), null) is null from t where false)",
            "true",
        ),
        (
            "(select bitand(max(v), null) is null from t where false)",
            "true",
        ),
        ("(select mod(s, null) from t group by i)", "001104"),
        ("(select mod((select t.s), null))", "null"),
        ("mod((select 'x'), null)", "null"),
    ]);
}

#[test]
fn a_boolean_that_is_null_is_no_number() {
    // `001044` on Snowflake, as for an integer here.
    check(&[
        ("max(1.5::float) + null::boolean", "SNOWMOCK-0001"),
        ("max(i) + null::boolean", "001044"),
    ]);
}

/// What holds an aggregate is read beside the NULL (2027-01-02).
#[test]
fn an_aggregate_beside_a_null_is_read() {
    for (call, text, variant) in [
        ("mod(?, null)", "100038", "100071"),
        ("mod(null, ?)", "100038", "100071"),
        ("bitand(?, null)", "100038", "100071"),
        ("bitshiftleft(null, ?)", "100038", "100071"),
        ("power(?, null)", "100038", "100071"),
        ("log(null, ?)", "100038", "100071"),
        ("atan2(?, null)", "100038", "100071"),
        ("div0(?, null)", "100038", "100071"),
        ("width_bucket(?, null, 3, 4)", "100038", "100071"),
        ("haversine(?, null, 1, 2)", "100038", "100071"),
        ("round(?, null)", "null", "null"),
        ("trunc(?, null)", "null", "null"),
    ] {
        check(&[
            (&call.replace('?', "max(s)"), text),
            (&call.replace('?', "max(v)"), variant),
        ]);
    }
    check(&[
        ("mod(upper(max(s)), null)", "100038"),
        ("max(s) + null", "100038"),
        ("null - max(s)", "100038"),
        ("max(v) / null", "100071"),
        ("max(s) + null::float", "100038"),
        ("max(s) + null::varchar", "100038"),
        ("max(s) + null::int", "100038"),
        ("max(v) + null::float", "100071"),
        ("max(v) + null::int", "100071"),
        ("bitand(max(1e18::float), null)", "100046"),
        // A number beside a typed number, as `MAX(s) + 1`.
        (
            "split_part(system$typeof(max('1') + null::int), '(', 1)",
            "NUMBER",
        ),
        (
            "split_part(system$typeof(max('1') + null), '[', 1)",
            "FLOAT",
        ),
        ("mod(max(s) over (), null)", "null"),
        ("(select mod(s, null) from t group by s)", "null"),
        (
            "(select mod(max(x), null) from (select s x from t))",
            "100038",
        ),
        (
            "(select mod(x, null) from (select max(s) x from t))",
            "null",
        ),
        ("bitand(max('12'), null)", "null"),
    ]);
}

/// So it is whatever the NULL is: each pair was asked on Snowflake on 2027-01-02.
#[test]
fn an_aggregate_is_read_beside_every_null() {
    let nulls = [
        "null",
        "(select null)",
        "max(null)",
        "nullif(1, 1)",
        "nullif(max(1), 1)",
        "(select null::int)",
        "max(null::int)",
        "max(null::varchar)",
    ];
    let calls = [
        "mod(?, #)",
        "mod(#, ?)",
        "? + #",
        "# * ?",
        "power(?, #)",
        "bitand(?, #)",
        "bitshiftleft(#, ?)",
        "div0(?, #)",
        "div0null(#, ?)",
        "log(#, ?)",
        "atan2(?, #)",
        "width_bucket(?, #, 3, 4)",
    ];
    let mut cases = Vec::new();
    for (call, null) in calls.iter().flat_map(|c| nulls.iter().map(move |n| (c, n))) {
        let call = call.replace('#', null);
        cases.push((call.replace('?', "max(s)"), "100038"));
        cases.push((call.replace('?', "max(v)"), "100071"));
        // A number gives NULL, and so does no row.
        cases.push((call.replace('?', "max('3')"), "null"));
        cases.push((call.replace('?', "max(s) || ''"), "100038"));
        cases.push((call.replace('?', "max('3'::variant)"), "null"));
    }
    let cases: Vec<_> = cases.iter().map(|(c, e)| (c.as_str(), *e)).collect();
    check(&cases);
}

/// The functions that round don't read the value beside a written NULL or one without a
/// type: each pair was asked on Snowflake on 2027-01-02.
#[test]
fn rounding_reads_an_aggregate_beside_some_nulls() {
    let mut cases = Vec::new();
    for call in ["round(?, #)", "trunc(?, #)", "ceil(?, #)", "floor(?, #)"] {
        for (null, read) in [
            ("null", false),
            ("(select null)", false),
            ("max(null)", false),
            ("nullif(1, 1)", true),
            ("nullif(max(1), 1)", true),
            ("max(null::int)", true),
        ] {
            let call = call.replace('#', null);
            let code = |code| if read { code } else { "null" };
            cases.push((call.replace('?', "max(s)"), code("100038")));
            // A `VARIANT` is no number in `TRUNC` on Snowflake (`002150`).
            let cut = call.starts_with("ceil") || call.starts_with("floor");
            if !(call.starts_with("trunc") || cut && null == "nullif(1, 1)") {
                cases.push((call.replace('?', "max(v)"), code("100071")));
            }
            cases.push((call.replace('?', "max('3')"), "null"));
        }
    }
    let cases: Vec<_> = cases.iter().map(|(c, e)| (c.as_str(), *e)).collect();
    check(&cases);
}

#[test]
fn atan2_takes_a_text() {
    check(&[
        ("round(atan2('1', '2'), 6)", "0.463648"),
        ("round(atan2(' 1 ', i), 6)", "0.463648"),
        ("round(atan2('inf', 2), 6)", "1.570796"),
        ("atan2('abc', 1)", "100038"),
    ]);
}
