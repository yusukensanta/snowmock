//! `APPROX_COUNT_DISTINCT`, `HLL`, `APPROX_PERCENTILE`, `APPROX_TOP_K`, the
//! `BIT…_AGG`s, `SKEW`, `KURTOSIS` and `GROUPING_ID` (#652), as recorded on
//! Snowflake 2026-12-26.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

fn session() -> (Service, String) {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for sql in [
        "create database d",
        "use schema d.public",
        "create table a (g int, i int, n number(10,2), f float, s varchar, v variant)",
        "insert into a select column1, column2, column3, column4, column5, parse_json(column6) \
         from values (1,1,1.5,1.5,'1','1'), (1,6,2.25,2,'6','6'), (1,6,-3,9,'x','\"a\"'), \
         (2,null,null,null,null,null), (3,-5,10,1000,'2.5','true')",
    ] {
        assert!(svc.execute(&token, sql).is_ok(), "{sql}");
    }
    (svc, token)
}

/// The rows, their cells with `, ` between and `; ` between rows, or the error's code.
fn answer(svc: &Service, token: &str, sql: &str) -> String {
    match svc.execute(token, sql) {
        Ok(out) => {
            let cell = |v: &Value| match v {
                Value::Null => "NULL".into(),
                Value::Float(f) => f.to_string(),
                Value::Text(text) => text.split_whitespace().collect(),
                Value::Number { unscaled, scale: 0 } => unscaled.to_string(),
                Value::Number { unscaled, scale } => format!("{unscaled}e-{scale}"),
                other => format!("{other:?}"),
            };
            let row = |r: &Vec<Value>| r.iter().map(cell).collect::<Vec<_>>().join(", ");
            out.rows.iter().map(row).collect::<Vec<_>>().join("; ")
        }
        Err(e) => format!("ERR {}", e.error.code),
    }
}

fn check(cases: &[(&str, &str)]) {
    let (svc, token) = session();
    let mut wrong = String::new();
    for (sql, expected) in cases {
        let got = answer(&svc, &token, sql);
        if got != *expected {
            wrong = format!("{wrong}\n{sql}\n  expected {expected}\n  got      {got}");
        }
    }
    assert!(wrong.is_empty(), "{wrong}");
}

#[test]
fn distinct_counts() {
    check(&[
        (
            "select approx_count_distinct(i), approx_count_distinct(s), \
             approx_count_distinct(i, g), hll(i), approx_count_distinct(distinct i) from a",
            "3, 4, 3, 3, 3",
        ),
        (
            "select approx_count_distinct(i), approx_count_distinct(v) from a group by g order \
             by g",
            "2, 3; 0, 0; 1, 1",
        ),
        ("select approx_count_distinct(i) from a where false", "0"),
        // A `NULL` that is written counts no row, alone or beside a column (recorded
        // 2027-01-01, #1716).
        (
            "select approx_count_distinct(null), approx_count_distinct(null, null), \
             approx_count_distinct(i, null), hll(distinct null), \
             approx_count_distinct(nullif(1, 1)) from a",
            "0, 0, 0, 0, 0",
        ),
        // Nor is it among the values of `APPROX_TOP_K`.
        (
            "select to_json(approx_top_k(null)), to_json(approx_top_k(x, 3)) from \
             (select null x union all select null)",
            "[], []",
        ),
    ]);
}

#[test]
fn bits() {
    check(&[
        (
            "select bitand_agg(i), bitor_agg(i), bitxor_agg(i), bitor_agg(n), bitor_agg(f), \
             bitxor_agg(distinct i) from a",
            "0, -1, -6, -1, 1003, -4",
        ),
        (
            "select bit_and_agg(i), bit_or_agg(i), bit_xor_agg(i) from a group by g order by g",
            "0, 7, 1; NULL, NULL, NULL; -5, -5, -5",
        ),
        ("select bitor_agg(s) from a where g = 3", "3"),
        ("select bitor_agg(s) from a", "ERR 100038"),
        ("select bitor_agg(true)", "ERR 001044"),
        ("select bitor_agg(1, 2)", "ERR 000939"),
        ("select bitor_agg(i) from a where false", "NULL"),
    ]);
}

#[test]
fn shapes() {
    check(&[
        (
            "select skew(x), kurtosis(x) from values (1), (2), (null) as t (x)",
            "NULL, NULL",
        ),
        (
            "select skew(x) from values (5), (5), (5), (5) as t (x)",
            "ERR 100051",
        ),
        (
            "select kurtosis(x) from values (5), (5), (5), (5) as t (x)",
            "ERR 100051",
        ),
        ("select skew(true)", "ERR 001044"),
    ]);
}

/// Recorded 2026-12-30 (#1300): a shape of whole numbers is taken from the mean
/// as `AVG` rounds it, which shows from the fifth digit on for a few of them; in
/// a window from the mean as a window `AVG` cuts it, at three places.
#[test]
fn shapes_of_whole_numbers_use_the_mean_as_avg_gives_it() {
    let (svc, token) = session();
    let small = "(1), (1), (1), (2), (2), (3)";
    let primes = "(10), (11), (13), (17), (19), (29), (31)";
    let negative = "(-1), (-1), (-1), (-2), (-2), (-3)";
    let grouped = [
        (small, 0.857_318_929_868_139_9, -0.300_009_216_656),
        (primes, 0.703_045_004_455_850_9, -1.236_060_348_256),
        (negative, -0.857_318_929_868_139_9, -0.300_009_216_656),
    ];
    let windowed = [
        (small, 0.860_994_999_821_752_4, -0.293_458_623_208),
        (primes, 0.703_258_409_820_583_2, -1.235_774_526_645),
    ];
    let cases = (grouped.into_iter().map(|case| ("", case)))
        .chain(windowed.into_iter().map(|case| ("over ()", case)))
        .chain(
            windowed
                .into_iter()
                .map(|case| ("over (partition by 1)", case)),
        );
    for (over, (values, skew, kurtosis)) in cases {
        let sql =
            format!("select skew(column1) {over}, kurtosis(column1) {over} from values {values}");
        let row = &svc.execute(&token, &sql).unwrap().rows[0];
        let [
            Value::Float(s),
            Value::Number {
                unscaled,
                scale: 12,
            },
        ] = row.as_slice()
        else {
            panic!("{sql}: {row:?}");
        };
        #[allow(clippy::cast_precision_loss)]
        let k = *unscaled as f64 / 1e12;
        assert!((s - skew).abs() < 1e-10, "{sql}: {s} != {skew}");
        assert!((k - kurtosis).abs() < 1e-10, "{sql}: {k} != {kurtosis}");
    }
    // Numbers with places are read against their exact mean.
    let sql = "select skew(column1) from values (1.00), (1.00), (1.01)";
    let row = &svc.execute(&token, sql).unwrap().rows[0];
    let [Value::Float(s)] = row.as_slice() else {
        panic!("{sql}: {row:?}");
    };
    assert!((s - 1.732_053_405_648_335_9).abs() < 1e-10, "{sql}: {s}");
}

/// Recorded values; the last digits of a shape follow the order of the sums.
#[test]
fn shapes_of_numbers_and_strings() {
    let (svc, token) = session();
    let strings = "values ('1'), ('2'), ('4'), ('8') as t (x)";
    let cases = [
        (
            "select skew(i), kurtosis(i), kurtosis(n) from a".to_owned(),
            vec![
                -1.007_682_238_104_552_3,
                -0.498_809_914_904,
                1.839_265_717_426,
            ],
        ),
        (
            format!("select skew(x), kurtosis(x) from {strings}"),
            vec![1.137_624_366_958_257_5, 0.757_655_954_629_951_7],
        ),
    ];
    for (sql, expected) in cases {
        let row = &svc.execute(&token, &sql).unwrap().rows[0];
        for (value, expected) in row.iter().zip(expected) {
            #[allow(clippy::cast_precision_loss)]
            let value = match value {
                Value::Float(f) => *f,
                Value::Number {
                    unscaled,
                    scale: 12,
                } => *unscaled as f64 / 1e12,
                other => panic!("{sql}: {other:?}"),
            };
            assert!((value - expected).abs() < 1e-11, "{sql}: {value}");
        }
    }
}

#[test]
fn percentiles_and_top_values() {
    check(&[
        (
            "select approx_percentile(i, 0.5), approx_percentile(i, 0.25), \
             approx_percentile(n, 0.5), approx_percentile(f, 0.9), approx_percentile(i, 0) \
             from a",
            "3.5, -0.5, 1.875, 702.7000000000002, -5",
        ),
        (
            "select approx_percentile(x, 0.5) from values ('1'), ('10'), ('9') as t (x)",
            "9",
        ),
        ("select approx_percentile(1, 2)", "ERR 001046"),
        ("select approx_percentile(1, null)", "ERR 001046"),
        (
            "select approx_percentile(1, x) from values (0.5) as t (x)",
            "ERR 001046",
        ),
        (
            "select approx_top_k(x), approx_top_k(x, 2) from values (1), (2), (2), (3), (3), (3), \
             (null) as t (x)",
            "[[3,3]], [[3,3],[2,2]]",
        ),
        (
            "select approx_top_k(x, 3) from values (1.5), (1.50), (2), (null) as t (x)",
            "[[1.5,2],[2,1]]",
        ),
        ("select approx_top_k(i, 3) from a where false", "[]"),
        ("select approx_top_k(1, 0)", "ERR 001046"),
        ("select approx_top_k(1, 100001)", "ERR 001046"),
    ]);
}

#[test]
fn grouping_ids() {
    check(&[(
        "select g, grouping_id(g), grouping_id(g, i), grouping_id(i, g) from a where g = 1 \
         group by cube(g, i) order by 1, 2, 3, 4",
        "1, 0, 0, 0; 1, 0, 0, 0; 1, 0, 1, 2; NULL, 1, 2, 1; NULL, 1, 2, 1; NULL, 1, 3, 3",
    )]);
}

#[test]
fn values_that_are_hard_for_floats() {
    check(&[
        (
            "select skew(x) from values (0.7::float), (0.7), (0.7), (0.7), (0.7), (0.7) t(x)",
            "ERR 100051",
        ),
        (
            "select kurtosis(x) from values (0.7::float), (0.7), (0.7), (0.7), (0.7), (0.7) t(x)",
            "ERR 100051",
        ),
        (
            "select skew(x), kurtosis(x) from values (1e200::float), (-1e200), (3e200), (0) t(x)",
            "NaN, NaN",
        ),
        (
            "select approx_percentile(x, 0), approx_percentile(x, 0.5), approx_percentile(x, 1) \
             from (select column1::float x from values ('1'), ('inf'))",
            "1, inf, inf",
        ),
        (
            "select approx_percentile(x, 0.5) from (select column1::float x from values ('nan'), \
             ('1'))",
            "ERR SNOWMOCK-0001",
        ),
        (
            "select approx_count_distinct(x) from (select column1::float x from values ('0'), \
             ('-0'), ('nan'), ('nan'))",
            "2",
        ),
        (
            "select approx_count_distinct(x) from (select column1::timestamp_tz x from values \
             ('2024-01-01 00:00:00 +0000'), ('2024-01-01 01:00:00 +0100'))",
            "1",
        ),
        ("select approx_percentile(i, true) from a", "ERR 001046"),
        ("select approx_top_k(i, 2, -5) from a", "ERR 001046"),
        ("select approx_top_k(i, 2, 'zz') from a", "ERR 001046"),
    ]);
}

#[test]
fn variant_arguments_are_read_as_numbers() {
    check(&[
        (
            "select round(skew(x), 6), round(kurtosis(x), 6), approx_percentile(x, 0.5), \
             bitor_agg(x) from (select to_variant(column1) x from values (1), (2), (3), (7))",
            "1.443059, 2.234867, 2.5, 7",
        ),
        (
            "select skew(x) from (select to_variant(column1) x from values ('a'), ('b'), ('c'))",
            "ERR 100071",
        ),
    ]);
}

/// Recorded on Snowflake 2026-12-28 (#1199).
#[test]
fn percentile_states() {
    let dups = "(select column1 c from values (3), (1), (3), (2.5))";
    let state = |pairs: &str| format!("{{\"state\":[{pairs}],\"type\":\"tdigest\",\"version\":1}}");
    let ordered = state(
        "1.000000000000000e+00,1.000000000000000e+00,2.500000000000000e+00,1.000000000000000e+00,\
         3.000000000000000e+00,1.000000000000000e+00,3.000000000000000e+00,1.000000000000000e+00",
    );
    let empty = state("");
    check(&[
        (
            &format!("select to_json(approx_percentile_accumulate(c)) from {dups}"),
            &ordered,
        ),
        (
            "select to_json(approx_percentile_accumulate(i)) from a where false",
            &empty,
        ),
        (
            "select approx_percentile_estimate(approx_percentile_accumulate(column1), 0.5) \
             from values (100.00), (200.00), (300.00), (null)",
            "200",
        ),
        (
            "select approx_percentile_estimate(approx_percentile_accumulate(i), 0.5), \
             approx_percentile_estimate(null, 0.5) from a where false",
            "NULL, NULL",
        ),
        (
            "select approx_percentile_estimate(approx_percentile_accumulate(column1), 0.5) \
             from values (null::int)",
            "NULL",
        ),
        (
            "select approx_percentile_estimate(approx_percentile_combine(s), 0.25) from \
             (select column1 g, approx_percentile_accumulate(column2) s from \
             values (1, 30), (1, 10), (2, 20), (2, 10) group by column1)",
            "10",
        ),
        (
            "select approx_percentile_estimate(parse_json('{\"state\":[20,1,10,1]}'), 0.5)",
            "15",
        ),
        (
            "select approx_percentile_estimate(parse_json('{\"state\":[10,3,20,1]}'), 0.5)",
            "ERR SNOWMOCK-0001",
        ),
        (
            "select approx_percentile_estimate(object_construct('a', 1), 0.5)",
            "ERR 100050",
        ),
        (
            "select approx_percentile_combine(object_construct('a', 1))",
            "ERR 100050",
        ),
        ("select approx_percentile_estimate(1, 0.5)", "ERR 001044"),
        ("select to_json(approx_percentile_combine(null))", &empty),
        (
            "select approx_percentile_estimate(parse_json('null'), 0.5)",
            "NULL",
        ),
        (
            "select to_json(approx_percentile_combine(parse_json('null')))",
            &empty,
        ),
        (
            "select count(*) from (select * from (select g, i from a) pivot \
             (approx_percentile_accumulate(i) for g in (1, 2)))",
            "1",
        ),
        (
            "select approx_percentile_estimate(approx_percentile_accumulate(i), 1.5) from a",
            "ERR 001046",
        ),
        (
            "select approx_percentile_estimate(approx_percentile_accumulate(i), i) from a group by i",
            "ERR 001015",
        ),
    ]);
}

/// `MEDIAN` and `VARIANCE` take no `DISTINCT`; the other names of the variance do
/// (recorded 2027-01-01, #1716).
#[test]
fn median_and_variance_take_no_distinct() {
    check(&[
        ("select median(distinct i) from a", "ERR 001014"),
        ("select median(distinct i) over () from a", "ERR 001014"),
        ("select median(distinct i) from a where false", "ERR 001014"),
        ("select variance(distinct i) from a", "ERR 000002"),
        ("select variance(distinct i) over () from a", "ERR 000002"),
        (
            "create table w as select variance(distinct i) x from a",
            "ERR 000002",
        ),
        (
            "select var_samp(distinct i), var_pop(distinct i), variance_samp(distinct i), \
             variance_pop(distinct i) from a where i in (1, 6)",
            "12500000e-6, 6250000e-6, 12500000e-6, 6250000e-6",
        ),
    ]);
}

/// `CORR`, `COVAR_*` and `REGR_*` read a text as a number, and `REGR_COUNT` has 18 digits
/// (recorded 2027-01-02, #1716).
#[test]
fn statistics_of_two_read_a_text_as_a_number() {
    let from = "from (select 1 x, ' 2 ' z union all select 2, '3e0')";
    check(&[
        (
            &format!(
                "select corr(x, z), covar_pop(x, z), regr_slope(z, x), regr_intercept(x, z), \
                 regr_avgx(x, z) {from}"
            ),
            "1, 0.25, 1, -1, 2.5",
        ),
        (&format!("select corr(x, z) over () {from} limit 1"), "1"),
        (
            &format!(
                "select regr_count(x, z), system$typeof(regr_count(x, z)), \
                 system$typeof(regr_count(x, z) + 1) {from}"
            ),
            "2, NUMBER(18,0), NUMBER(19,0)",
        ),
        (&format!("select corr(x, ',') {from}"), "ERR 100038"),
        // The first argument of `REGR_COUNT` only has to be there, whatever it is.
        (
            "select regr_count(d, i), regr_count(v, i), regr_count(b, i), regr_count(a, i), \
             regr_count(',', i) from (select '2024-01-01'::date d, parse_json('null') v, true b, \
             array_construct() a, 1 i union all select null, null, null, null, 2)",
            "1, 1, 1, 1, 2",
        ),
        (
            "select regr_count(d, i) over () from (select '2024-01-01'::date d, 1 i)",
            "1",
        ),
        // The second is a number, read only where the first is there.
        (
            "select regr_count(i, s) from (select 1 i, '7' s union all select 2, null)",
            "1",
        ),
        (
            "select regr_count(i, s) from (select 1 i, 'abc' s)",
            "ERR 100038",
        ),
        (
            "select regr_count(y, x), regr_count(x, y) from (select null::int y, 'abc' x union \
             all select 1, '2')",
            "1, 1",
        ),
        // A volatile first argument is read once: what is counted is what was there.
        (
            "select regr_count(iff(uniform(0, 1, random()) = 0, null, 1), 1) between 400 and \
             600 from table(generator(rowcount => 1000))",
            "Boolean(true)",
        ),
        // Any text counts as the first argument.
        (
            "select regr_count(s, x) from (select 'abc' s, 1 x union all select '2', 3 union \
             all select null, 4)",
            "2",
        ),
        (
            &format!(
                "select system$typeof(c), system$typeof(c + 1) from \
                 (select regr_count(x, x) over () c {from}) limit 1"
            ),
            "NUMBER(18,0), NUMBER(19,0)",
        ),
    ]);
}

/// A `VARIANT` is read as a number where the statistic reads one, only in the rows where
/// the other argument is there, and where it only asks whether a value is there any type
/// does (recorded 2027-01-02, #1716).
#[test]
fn statistics_of_two_read_a_variant() {
    let from = "from (select parse_json('5') v, 1 i union all select parse_json('\"7\"'), 2)";
    let nulls = "from (select parse_json('5') v, 1 i union all select null, 20 union all \
                 select parse_json('null'), 9 union all select parse_json('7'), 2)";
    check(&[
        (
            &format!(
                "select covar_pop(v, i), covar_pop(i, v), corr(v, i), corr(i, v), \
                 covar_samp(i, v), regr_slope(v, i), regr_avgx(i, v), regr_avgy(v, i) {from}"
            ),
            "0.5, 0.5, 1, 1, 1, 2, 6, 6",
        ),
        (
            &format!("select regr_slope(v, i) over () {from} limit 1"),
            "2",
        ),
        (
            &format!("select corr(v, v), regr_count(i, v) {from}"),
            "1, 2",
        ),
        // A JSON `null` and a `NULL` are left out.
        (
            &format!("select covar_pop(v, i), regr_slope(v, i), regr_count(i, v) {nulls}"),
            "0.5, 2, 2",
        ),
        (
            "select round(regr_avgy(v, i), 4) from (select parse_json('true') v, 1 i union all select \
             parse_json('true'), 2 union all select parse_json('false'), 3) ",
            "0.6667",
        ),
        // Not read in a row where the other argument is `NULL`.
        (
            "select covar_pop(v, i), covar_pop(i, v) from (select parse_json('\"abc\"') v, \
             null::int i union all select parse_json('1'), 1)",
            "0, 0",
        ),
        (
            "select corr(i, s) is null from (select null::int i, 'abc' s union all select 1, '2')",
            "Boolean(true)",
        ),
        ("select covar_pop(parse_json('\"abc\"'), 1)", "ERR 100071"),
        ("select regr_slope(1, parse_json('[1]'))", "ERR 100071"),
        // A `SEQ4` stays where every row reaches it.
        (
            "select regr_avgx(a, seq4()), round(covar_pop(seq4(), a), 4) from (select column1 a from \
             values (1), (2), (3))",
            "1, 0.6667",
        ),
        // `REGR_R2` reads both in every row.
        ("select regr_r2('abc', null)", "ERR 100038"),
        ("select regr_r2(null::int, 'abc')", "ERR 100038"),
        (
            "select regr_r2(s, n) from (select 'abc' s, null::int n union all select '2', 1)",
            "ERR 100038",
        ),
        (
            "select regr_r2(parse_json('\"abc\"'), null::int)",
            "ERR 100071",
        ),
        // So does `REGR_SXY`, unless the other is a written `NULL`.
        (
            "select regr_sxy(s, n) from (select 'abc' s, null::int n union all select '2', 1)",
            "ERR 100038",
        ),
        (
            "select regr_sxy('abc', null) is null, regr_sxy(null::int, 'abc') is null",
            "Boolean(true), Boolean(true)",
        ),
        // Only there or not, whatever it is.
        (
            "select regr_sxx(d, i), regr_avgx(v, i), regr_avgy(i, d) from (select current_date \
             d, parse_json('\"abc\"') v, 1 i)",
            "0, 1, 1",
        ),
    ]);
}
