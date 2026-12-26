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

/// The casts around a `TIMESTAMP_LTZ` are planned earlier than others.
#[test]
fn input_formats_count_beside_a_timestamp_ltz() {
    let s = session();
    run(&s, "alter session set timezone = 'America/Los_Angeles'");
    run(
        &s,
        "create table a (id int, d date, l timestamp_ltz, v varchar)",
    );
    run(
        &s,
        "insert into a values (1, '2026-04-03', '2026-04-03 01:02:03', '03/04/2026')",
    );
    run(&s, "set dv = '2026-04-03'::date");
    run(&s, "set lv = '2026-04-03 01:02:03'::timestamp_ltz");
    run(
        &s,
        "alter session set date_input_format = 'DD/MM/YYYY' time_input_format = 'HH24.MI' \
         timestamp_input_format = 'DD/MM/YYYY HH24:MI'",
    );
    for (query, want) in [
        (
            "select id from a where d = '03/04/2026' and l::date = d",
            "1",
        ),
        ("select id from a where l::date = '03/04/2026'", "1"),
        (
            "select v::date::varchar from a where l::date = v::date",
            "2026-04-03",
        ),
        (
            "select try_to_date('03/04/2026')::varchar || (current_timestamp::date is null)",
            "2026-04-03false",
        ),
        (
            "select '06.07'::time::varchar || l::time::varchar from a",
            "06:07:0001:02:03",
        ),
        (
            "select '03/04/2026 06:07'::timestamp_ntz::varchar || l::date::varchar from a",
            "2026-04-03 06:07:00.0002026-04-03",
        ),
        (
            "select $dv::varchar || $lv::date::varchar",
            "2026-04-032026-04-03",
        ),
        (
            "select parse_json('\"03/04/2026\"')::date::varchar from a where l::date = d",
            "2026-04-03",
        ),
    ] {
        check_rows(&s, query, &[want]);
    }
    let e =
        s.0.execute(&s.1, "select '2026-04-03'::date, l::date from a");
    assert_eq!(e.unwrap_err().error.code, "100040");
    run(&s, "create table w (id int, d date, l timestamp_ltz)");
    run(
        &s,
        "insert into w values (1, '03/04/2026'::date, current_timestamp)",
    );
    run(
        &s,
        "insert into w values (2, $dv, $lv), (3, '03/04/2026'::date, null)",
    );
    run(
        &s,
        "insert into w (id, d) values (4, l_date()), (5, '03/04/2026')"
            .replace("l_date()", "$lv::date")
            .as_str(),
    );
    check_rows(
        &s,
        "select d::varchar, count(*) from w group by 1",
        &["2026-04-03|5"],
    );
}

#[test]
fn a_set_operation_of_a_date_and_a_text_reads_the_format() {
    let s = session();
    run(&s, "create table a (d date, v varchar(10))");
    run(&s, "insert into a values ('2026-04-03', '03/04/2026')");
    run(&s, "alter session set date_input_format = 'DD/MM/YYYY'");
    for query in [
        "select d::varchar from (select d from a union select '03/04/2026')",
        "select d::varchar from (select '03/04/2026' d union select d from a)",
        "select d::varchar from (select d from a union select v from a)",
        "select max(d)::varchar from (select d from a union all select '03/04/2026')",
        "select distinct d::varchar from (select d from a union all select v from a)",
    ] {
        check_rows(&s, query, &["2026-04-03"]);
    }
    // A `%` is refused wherever a value is written.
    run(&s, "alter session set date_output_format = '%Y'");
    for sql in [
        "insert into a (v) select d from a",
        "update a set v = d",
        "select d::varchar from a",
    ] {
        let e = s.0.execute(&s.1, sql).unwrap_err().error;
        assert_eq!(e.code, "SNOWMOCK-0001", "{sql}: {}", e.message);
    }
}

/// Set operations over `a` and `u`, and the texts of `x` in `SS.FF`.
const SET_OPERATIONS: &[(&str, &[&str])] = &[
    (
        "select n3 x from a union all select n0 from a",
        &["03.000", "03.450"],
    ),
    (
        "select n0 x from a union all select n3 from a",
        &["03.000", "03.450"],
    ),
    (
        "select n3 x from a union select n0 from a",
        &["03.000", "03.450"],
    ),
    (
        "select n0 x from a union all select n3 from a union all select n0 from a",
        &["03.000", "03.000", "03.450"],
    ),
    (
        "select l3 x from a union all select l0 from a",
        &["03.000", "03.450"],
    ),
    (
        "select t3 x from a union all select t0 from a",
        &["03.000", "03.450"],
    ),
    (
        "select n3 x from a union all select l0 from a",
        &["03.000", "03.450"],
    ),
    (
        "select l3 x from a union all select d from a",
        &["00.000", "03.450"],
    ),
    (
        "select n6 x from a union all select l3 from a",
        &["03.450000", "03.456789"],
    ),
    (
        "select n3 x from a union all select null",
        &["03.450", "NULL"],
    ),
    (
        "select null x union all select n3 from a",
        &["03.450", "NULL"],
    ),
    (
        "select n3 x from a union all select d from a",
        &["00.000", "03.450"],
    ),
    (
        "select n3 x from a union all select null union all select n0 from a",
        &["03.000", "03.450", "NULL"],
    ),
    (
        "select n3 x from a union all select '2026-04-03 01:02:05'",
        &["03.450", "05.000"],
    ),
    (
        "select v x from u union all select n3 from a",
        &["03.450", "05.000"],
    ),
    (
        "select l3 x from a union all select v from u",
        &["03.450", "05.000"],
    ),
    (
        "select t3 x from a union all select '01:02:05'",
        &["03.450", "05.000"],
    ),
    ("select n3 x from a union select null", &["03.450", "NULL"]),
    (
        "select l3 x from a union all select null",
        &["03.450", "NULL"],
    ),
    (
        "select t3 x from a union all select null",
        &["03.450", "NULL"],
    ),
    (
        "select d::timestamp_ntz x from a union all select n3 from a",
        &["00.000000000", "03.450000000"],
    ),
    ("select n3 x from a", &["03.450"]),
    ("select n0 x from a", &["03."]),
];

#[test]
fn ff_has_the_digits_of_the_largest_scale_of_a_set_operation() {
    let s = session();
    run(&s, "alter session set timezone = 'America/Los_Angeles'");
    run(
        &s,
        "create table a (n3 timestamp_ntz(3), n0 timestamp_ntz(0), n6 timestamp_ntz(6), \
         l3 timestamp_ltz(3), l0 timestamp_ltz(0), t3 time(3), t0 time(0), d date)",
    );
    run(
        &s,
        "insert into a values ('2026-04-03 01:02:03.45', '2026-04-03 01:02:03', \
         '2026-04-03 01:02:03.456789', '2026-04-03 01:02:03.45', '2026-04-03 01:02:03', \
         '01:02:03.45', '01:02:03', '2026-04-03')",
    );
    run(&s, "create table u (v varchar)");
    run(&s, "insert into u values ('2026-04-03 01:02:05')");
    run(&s, "create table w (v varchar)");
    run(
        &s,
        "alter session set timestamp_ntz_output_format = 'SS.FF' \
         timestamp_ltz_output_format = 'SS.FF' time_output_format = 'SS.FF'",
    );
    for (query, want) in SET_OPERATIONS {
        for text in ["x::varchar", "x || ''", "to_char(x)"] {
            check_rows(&s, &format!("select {text} from ({query})"), want);
        }
        run(&s, "delete from w");
        run(
            &s,
            &format!("insert into w select x::varchar from ({query})"),
        );
        check_rows(&s, "select v from w", want);
    }
    check_rows(
        &s,
        "select n3::varchar, grouping(n3::varchar), count(*) from a group by rollup(n3::varchar)",
        &["03.450|0|1", "NULL|1|1"],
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

/// A session with a table `v` of values of each type in a `VARIANT`.
fn typed_values() -> Session {
    let s = session();
    run(&s, "alter session set timezone = 'America/Los_Angeles'");
    run(
        &s,
        "create table v (d variant, n variant, l variant, t variant, z variant, s variant, a array)",
    );
    run(
        &s,
        "insert into v select '2026-04-03'::date::variant, \
         '2026-04-03 06:07:08.123456'::timestamp_ntz::variant, \
         '2026-04-03 06:07:08.123456'::timestamp_ltz::variant, \
         '06:07:08.123456'::time::variant, \
         '2026-04-03 06:07:08 +0200'::timestamp_tz::variant, '2026-04-03'::variant, \
         array_construct('2026-04-03'::date, '06:07:08.5'::time, \
         '2026-04-03 06:07:08.123456'::timestamp_ntz, x'00ff')",
    );
    s
}

/// Recorded 2026-12-26 (queries 01c9516b-c805-aa50-0006-11ba000eb4d2 and
/// 01c9516b-c805-aa50-0006-11ba000eb606).
#[test]
fn a_variant_follows_the_formats_where_it_becomes_text() {
    let s = typed_values();
    let check = |cases: &[(&str, &str)]| {
        for (item, want) in cases {
            check_rows(&s, &format!("select {item} from v"), &[want]);
        }
    };
    run(
        &s,
        "alter session set date_input_format = 'YYYY-DD-MM' time_input_format = 'HH24.MI.SS' \
         timestamp_input_format = 'DD.MM.YYYY HH24:MI:SS'",
    );
    check(&[
        ("d::date::varchar", "2026-04-03"),
        ("t::time::varchar", "06:07:08"),
        ("n::timestamp_ntz::varchar", "2026-04-03 06:07:08.123"),
        ("l::timestamp_ltz::varchar", "2026-04-03 06:07:08.123 -0700"),
        ("n::timestamp_ltz::varchar", "2026-04-03 06:07:08.123 -0700"),
        ("s::date::varchar", "2026-03-04"),
        ("a[0]::date::varchar", "2026-04-03"),
        ("as_date(d)::varchar", "2026-04-03"),
        (
            "1775196428::variant::timestamp_ntz::varchar",
            "2026-04-02 23:07:08.000",
        ),
        ("to_date(d)::varchar", "2026-04-03"),
        ("to_timestamp_ntz(n)::varchar", "2026-04-03 06:07:08.123"),
        ("try_to_date(d::varchar)::varchar", "2026-03-04"),
    ]);
    run(
        &s,
        "alter session set date_output_format = 'DD/MM/YY' time_output_format = 'HH24-MI SS.FF' \
         timestamp_ntz_output_format = 'YY SS.FF' \
         timestamp_ltz_output_format = 'MM SS.FF TZHTZM' timestamp_tz_output_format = 'HH TZH'",
    );
    let list = "[\"03/04/26\",\"06-07 08.500000000\",\"26 08.123456000\",\"00FF\"]";
    check(&[
        ("d::varchar", "03/04/26"),
        ("t::varchar", "06-07 08.123456000"),
        ("n::varchar", "26 08.123456000"),
        ("l::varchar", "04 08.123456000 -0700"),
        ("z::varchar", "06 +02"),
        ("d || ''", "03/04/26"),
        ("to_varchar(n)", "26 08.123456000"),
        ("to_json(d)", "\"03/04/26\""),
        ("to_json(n)", "\"26 08.123456000\""),
        ("to_json(a)", list),
        ("a::varchar", list),
        ("a[2]::varchar", "26 08.123456000"),
        ("a[1]::varchar", "06-07 08.500000000"),
        ("upper(d)", "03/04/26"),
        (
            "to_json(object_construct('d', d, 't', t, 'l', l))",
            "{\"d\":\"03/04/26\",\"l\":\"04 08.123456000 -0700\",\"t\":\"06-07 08.123456000\"}",
        ),
        (
            "array_to_string(a, '|')",
            "03/04/26|06-07 08.500000000|26 08.123456000|00FF",
        ),
        ("as_varchar(d)", "NULL"),
        ("length(d)::varchar", "8"),
        ("iff(d = '03/04/26', 'y', 'n')", "y"),
        ("iff(d = '2026-04-03', 'y', 'n')", "n"),
        ("iff(d in ('2026-04-03'), 'y', 'n')", "n"),
        // The result that a client gets.
        ("d", "\"03/04/26\""),
        ("object_construct('k', d)", "{\n  \"k\": \"03/04/26\"\n}"),
        // The value keeps its type.
        ("typeof(d)", "DATE"),
        ("typeof(array_construct(d)[0])", "DATE"),
    ]);
}

#[test]
fn a_value_of_a_variant_is_stored_as_itself_in_any_format() {
    let s = typed_values();
    run(
        &s,
        "alter session set date_input_format = 'YYYY-DD-MM' date_output_format = 'DD/MM/YY' \
         time_output_format = 'HH24-MI SS.FF' timestamp_ntz_output_format = 'YY SS.FF' \
         timestamp_ltz_output_format = 'MM SS.FF TZHTZM'",
    );
    run(&s, "create table w (d variant, a array)");
    run(&s, "insert into w select d, a from v");
    run(&s, "insert into w select d, a from v");
    // A column of its own type takes the value and not its text.
    run(
        &s,
        "create table c (d date, t time, n timestamp_ntz, l timestamp_ltz, x varchar)",
    );
    run(&s, "alter session set date_output_format = 'YYYY-DD-MM'");
    run(&s, "insert into c select d, t, n, l, d::varchar from v");
    run(&s, "insert into c (d, x) select a[0], 'path' from v");
    run(&s, "update c set d = v.d from v where x = 'path'");
    run(&s, "create table p (d date)");
    run(&s, "insert into p select d from v");
    run(&s, "alter session set date_output_format = 'YYYY/MM/DD'");
    for (item, want) in [
        ("array_size(split(d, '/'))::varchar", "3"),
        ("array_size(strtok_to_array(d, '/'))::varchar", "3"),
        (
            "to_json(object_insert(object_construct(), d, 1))",
            "{\"2026/04/03\":1}",
        ),
        ("array_to_string(array_construct(1, 2), d)", "12026/04/032"),
    ] {
        check_rows(&s, &format!("select {item} from p"), &[want]);
    }
    run(&s, "alter session set date_output_format = 'YYYYMMDD'");
    check_rows(&s, "select parse_json(d)::varchar from p", &["20260403"]);
    run(
        &s,
        "alter session unset date_output_format, time_output_format, \
         timestamp_ntz_output_format, timestamp_ltz_output_format",
    );
    check_rows(
        &s,
        "select d::varchar, t::varchar, n::varchar, l::varchar, x from c",
        &[
            "2026-04-03|06:07:08|2026-04-03 06:07:08.123|2026-04-03 06:07:08.123 -0700|2026-03-04",
            "2026-04-03|NULL|NULL|NULL|path",
        ],
    );
    let stored = "2026-04-03|2026-04-03";
    check_rows(
        &s,
        "select d::varchar, a[0]::varchar from w",
        &[stored, stored],
    );
}

/// Recorded 2026-12-26 (queries 01c9516b-c805-aa50-0006-11ba000eb4d2,
/// 01c95172-c805-afd5-0006-11ba000ed6a6 and 01c95173-c805-af85-0006-11ba000ea7ba).
#[test]
fn the_binary_formats_count_for_casts_and_stored_values() {
    let s = session();
    run(&s, "alter session set binary_output_format = 'Base64'");
    check(
        &s,
        &[
            ("x'00ff'", "AP8="),
            ("x'00ff'::varchar || ''", "AP8="),
            ("x''", ""),
            ("x'00ff'::variant", "AP8="),
            ("to_json(array_construct(x'00ff'))", "[\"AP8=\"]"),
        ],
    );
    run(
        &s,
        "alter session set binary_output_format = 'hex' binary_input_format = 'BASE64'",
    );
    check(
        &s,
        &[
            ("'QUJD'::binary", "414243"),
            ("'4142'::binary", "E35E36"),
            ("x'4142'", "4142"),
            ("x'4142'::binary", "4142"),
            ("'QU I='::binary", "4142"),
            ("'QR=='::binary", "41"),
            ("'+/8='::binary", "FBFF"),
            ("' '::binary", ""),
            ("''::binary", ""),
            // What snowmock marks its own texts with is no such mark here.
            ("(chr(1) || '4142')::binary", "100114"),
            ("'QUJDRA=='::binary(2)", "100145"),
            ("'Q!'::binary", "100114"),
            ("'QUI'::binary", "100114"),
            ("'-_8='::binary", "100114"),
            ("try_cast('Q!' as binary)", "NULL"),
            ("to_binary('QUJD')", "414243"),
            ("to_binary('4142', 'HEX')", "4142"),
            ("to_binary('QUJD'::variant)", "414243"),
            ("try_to_binary('Q!')", "NULL"),
            ("hex_encode('QUJD'::binary)", "414243"),
            ("hex_encode('QUI=\\n'::binary)", "4142"),
            ("'QUJD'::variant::binary", "414243"),
            ("x'4142'::variant::binary", "4142"),
            ("'!!'::variant::binary", "100071"),
            ("iff(x'414243' = 'QUJD'::binary, 'y', 'n')", "y"),
        ],
    );
    run(&s, "set b = x'4142'");
    check(&s, &[("$b", "4142"), ("getvariable('B')", "X'4142'")]);
    run(&s, "create table b (b binary)");
    run(&s, "insert into b values ('QUJD')");
    run(&s, "insert into b select 'QUJD'");
    run(&s, "insert into b values (x'00ff')");
    run(&s, "insert into b select x'00ff'");
    run(&s, "insert into b select 'QUI='::variant::binary");
    check_rows(
        &s,
        "select b::varchar from b",
        &["00FF", "00FF", "4142", "414243", "414243"],
    );
    run(&s, "alter session set binary_input_format = 'utf-8'");
    check(
        &s,
        &[
            ("'QUJD'::binary", "51554A44"),
            ("'é'::binary", "C3A9"),
            ("(chr(1) || 'ab')::binary", "016162"),
            ("'é'::variant::binary", "C3A9"),
            ("$b", "4142"),
        ],
    );
    for (name, choice) in [
        ("BINARY_OUTPUT_FORMAT", "'HEX' or 'BASE64'"),
        ("BINARY_INPUT_FORMAT", "'HEX', 'BASE64', or 'UTF-8'"),
    ] {
        let sql = format!("alter session set {name} = 'foo'");
        let error = s.0.execute(&s.1, &sql).unwrap_err().error;
        assert_eq!(
            (
                error.code.as_str(),
                error.sqlstate.as_str(),
                error.message.as_str()
            ),
            (
                "002104",
                "42601",
                format!(
                    "SQL compilation error:\nInvalid binary format string 'foo': Must be {choice}"
                )
                .as_str()
            )
        );
    }
}
