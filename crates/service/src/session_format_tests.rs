//! The `*_INPUT_FORMAT` and `*_OUTPUT_FORMAT` parameters, as recorded on
//! Snowflake 10.44 on 2026-12-25 (#355).

#![allow(clippy::unwrap_used)]

use crate::format_tests::{check_rows, session};

type Session = (crate::Service, String);

fn run(s: &Session, sql: &str) {
    s.0.execute(&s.1, sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

/// Each expression's text, or the code of its error.
fn check(s: &Session, cases: &[(&str, &str)]) {
    for (expr, want) in cases {
        let sql = format!("select ({expr})::varchar");
        match s.0.execute(&s.1, &sql) {
            Ok(_) => check_rows(s, &sql, &[want]),
            Err(e) => assert_eq!(e.error.code, **want, "{expr}: {}", e.error.message),
        }
    }
}

#[test]
fn an_input_format_counts_for_its_own_type() {
    let s = session();
    run(&s, "alter session set date_input_format = 'DD.MM.YYYY'");
    check(
        &s,
        &[
            ("'25.12.2026'::date", "2026-12-25"),
            ("' 25.12.2026 '::date", "2026-12-25"),
            ("'2026-12-25'::date", "100040"),
            ("''::date", "100040"),
            ("'25.12.2026 01:02:03'::date", "100040"),
            ("'1798178400'::date", "100040"),
            ("to_date('25.12.2026')", "2026-12-25"),
            ("try_to_date('2026-12-25')", "NULL"),
            ("try_cast('25.12.2026' as date)", "2026-12-25"),
            ("date '25.12.2026'", "2026-12-25"),
            ("date '2026-12-25'", "100040"),
            ("to_variant('25.12.2026')::date", "2026-12-25"),
            ("to_variant('2026-12-25')::date", "100071"),
            ("'25.12.2026'::varchar::date", "2026-12-25"),
            ("'25.12.2026' = '2026-12-25'::timestamp_ntz::date", "true"),
            // An explicit format comes first, and AUTO reads both.
            ("to_date('2026-12-25', 'YYYY-MM-DD')", "2026-12-25"),
            ("to_date('2026-12-25', 'AUTO')", "2026-12-25"),
            ("to_date('12/25/2026', 'AUTO')", "2026-12-25"),
            ("to_date('25.12.2026', 'AUTO')", "2026-12-25"),
            ("'25.12.2026'::timestamp_ntz", "100035"),
            (
                "'2026-12-25 01:02:03'::timestamp_ntz",
                "2026-12-25 01:02:03.000",
            ),
        ],
    );
    run(
        &s,
        "alter session set timestamp_input_format = 'DD.MM.YYYY HH24:MI', timezone = 'America/Los_Angeles'",
    );
    check(
        &s,
        &[
            (
                "'25.12.2026 06:07'::timestamp_ntz",
                "2026-12-25 06:07:00.000",
            ),
            (
                "'25.12.2026 06:07'::timestamp_ltz",
                "2026-12-25 06:07:00.000 -0800",
            ),
            (
                "to_timestamp_ltz('25.12.2026 06:07')",
                "2026-12-25 06:07:00.000 -0800",
            ),
            ("'2026-12-25 06:07'::timestamp_ntz", "100035"),
            ("'2026-12-25 06:07'::timestamp_ltz", "100035"),
            ("try_cast('2026-12-25 06:07' as timestamp_ltz)", "NULL"),
            ("'25.12.2026'::timestamp_ntz", "100035"),
            ("to_timestamp('1798178400')", "100035"),
            ("to_timestamp(1798178400)", "2026-12-25 06:00:00.000"),
            (
                "to_timestamp('2026-12-25', 'AUTO')",
                "2026-12-25 00:00:00.000",
            ),
            ("timestamp '25.12.2026 06:07'", "2026-12-25 06:07:00.000"),
            ("'25.12.2026 06:07'::date", "100040"),
        ],
    );
    run(&s, "alter session unset date_input_format");
    run(&s, "alter session set time_input_format = 'HH24.MI'");
    check(
        &s,
        &[
            ("'2026-12-25'::date", "2026-12-25"),
            ("'12/25/2026'::date", "2026-12-25"),
            ("'06.07'::time", "06:07:00"),
            ("'06:07:08'::time", "100108"),
            ("'3600'::time", "100108"),
            ("to_time('06:07', 'AUTO')", "06:07:00"),
        ],
    );
}

#[test]
fn an_output_format_counts_wherever_a_value_becomes_text() {
    let s = session();
    run(&s, "set dv = '2026-12-25'::date");
    run(&s, "alter session set timezone = 'America/Los_Angeles'");
    run(
        &s,
        "alter session set date_output_format = 'DD/MM/YY' time_output_format = 'HH24-MI' \
         timestamp_ntz_output_format = 'YY FF' timestamp_output_format = 'DD HH24 TZH'",
    );
    check(
        &s,
        &[
            ("date '2026-12-25'", "25/12/26"),
            ("date '2026-12-25' || ''", "25/12/26"),
            ("to_char(date '2026-12-25')", "25/12/26"),
            ("concat(date '2026-12-25', 'x')", "25/12/26x"),
            ("iff(true, date '2026-12-25'::varchar, 'x')", "25/12/26"),
            ("date '2026-12-25' = '2026-12-25'", "true"),
            ("time '01:02:03'", "01-02"),
            ("'2026-12-25 01:02:03.45'::timestamp_ntz(3)", "26 450"),
            ("'2026-12-25 01:02:03'::timestamp_ltz", "25 01 -08"),
            ("to_char(date '2026-12-25', 'YYYY')", "2026"),
            ("$dv", "25/12/26"),
            ("$dv + 1", "26/12/26"),
            ("getvariable('DV')", "2026-12-25"),
        ],
    );
    run(&s, "alter session set date_input_format = 'DD.MM.YYYY'");
    check(&s, &[("$dv", "25/12/26"), ("$dv + 1", "26/12/26")]);
    // An empty format gives empty text, or for a kind of timestamp the common one.
    run(
        &s,
        "alter session set time_output_format = '' timestamp_ntz_output_format = ''",
    );
    check(
        &s,
        &[
            ("'x' || time '01:02:03' || 'x'", "xx"),
            ("'2026-12-25 01:02:03'::timestamp_ntz", "25 01 Z"),
        ],
    );
}

#[test]
fn stored_values_follow_the_formats() {
    let s = session();
    run(
        &s,
        "create table o (v varchar, k int, d date, t time, n timestamp_ntz, l timestamp_ltz)",
    );
    run(&s, "alter session set timezone = 'America/Los_Angeles'");
    run(
        &s,
        "alter session set date_output_format = 'DD/MM/YY' time_output_format = 'HH24-MI' \
         timestamp_ntz_output_format = 'YY FF' timestamp_output_format = 'DD HH24 TZH'",
    );
    for (k, value) in [
        "'2026-12-25'::date",
        "'01:02:03'::time",
        "'2026-12-25 01:02:03.45'::timestamp_ntz(3)",
        "'2026-12-25 01:02:03'::timestamp_ltz",
    ]
    .iter()
    .enumerate()
    {
        run(&s, &format!("insert into o (v, k) values ({value}, {k})"));
        run(&s, &format!("insert into o (v, k) select {value}, {k}"));
    }
    check_rows(
        &s,
        "select k, v from o order by k",
        &[
            "0|25/12/26",
            "0|25/12/26",
            "1|01-02",
            "1|01-02",
            "2|26 450",
            "2|26 450",
            "3|25 01 -08",
            "3|25 01 -08",
        ],
    );
    run(&s, "delete from o");

    run(
        &s,
        "alter session set date_input_format = 'DD.MM.YYYY' time_input_format = 'HH24.MI' \
         timestamp_input_format = 'DD.MM.YYYY HH24:MI'",
    );
    let texts = "'25.12.2026', '06.07', '25.12.2026 06:07', '25.12.2026 06:07'";
    run(&s, &format!("insert into o (d, t, n, l) values ({texts})"));
    run(&s, &format!("insert into o (d, t, n, l) select {texts}"));
    // Values with a type stay what they are, whatever text passes them on.
    let typed = "to_date('2026-12-25', 'AUTO'), to_time('06:07', 'AUTO'), \
                 to_timestamp('2026-12-25 06:07', 'AUTO'), \
                 to_timestamp_ltz('2026-12-25 06:07', 'AUTO')";
    run(&s, &format!("insert into o (d, t, n, l) values ({typed})"));
    run(&s, &format!("insert into o (d, t, n, l) select {typed}"));
    run(
        &s,
        "insert into o (d, n) values ('25.12.2026', to_date('2026-12-25', 'AUTO'))",
    );
    let error = s.0.execute(&s.1, "insert into o (d) values ('2026-12-25')");
    assert_eq!(error.unwrap_err().error.code, "100040");
    for (condition, count) in [
        ("d = '25.12.2026'", "5"),
        ("d in ('25.12.2026', '26.12.2026')", "5"),
        ("n > '24.12.2026 00:00'", "5"),
        ("t = '06.07'", "4"),
        ("l = '25.12.2026 06:07'", "4"),
    ] {
        check_rows(
            &s,
            &format!("select count(*) from o where {condition}"),
            &[count],
        );
    }
    let error =
        s.0.execute(&s.1, "select count(*) from o where d = '2026-12-25'");
    assert_eq!(error.unwrap_err().error.code, "100040");
    run(&s, "update o set v = d, d = '26.12.2026' where t is null");
    run(&s, "alter session unset date_output_format");
    check_rows(
        &s,
        "select v, d::varchar from o where t is null",
        &["25/12/26|2026-12-26"],
    );
}

#[test]
fn only_an_input_format_can_be_auto() {
    let s = session();
    run(&s, "alter session set date_input_format = 'auto'");
    check(&s, &[("'12/25/2026'::date", "2026-12-25")]);
    for name in [
        "DATE_OUTPUT_FORMAT",
        "TIME_OUTPUT_FORMAT",
        "TIMESTAMP_NTZ_OUTPUT_FORMAT",
    ] {
        let sql = format!("alter session set {name} = 'auto'");
        let error = s.0.execute(&s.1, &sql).unwrap_err().error;
        assert_eq!(
            (error.code.as_str(), error.sqlstate.as_str()),
            ("001008", "22023")
        );
        assert!(
            error
                .message
                .ends_with(&format!("invalid value [auto] for parameter '{name}'")),
            "{}",
            error.message
        );
    }
}
