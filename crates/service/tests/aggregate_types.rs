//! `AVG`, `SUM`, `MEDIAN`, `PERCENTILE_CONT`, `VAR_POP` and `VAR_SAMP` as Snowflake
//! answered them (recorded 2026-12-26, #569): values and types.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

const SETUP: [&str; 3] = [
    "create database d",
    "create table d.public.t (n int, n2 number(10,2), n30 number(30,5), f float, s varchar, \
     n38 number(38,0), one int, n1 number(10,1))",
    "insert into d.public.t values (1, 1.25, 1.12345, 1.5, '1', 1, 1, 1), \
     (2, 2.5, 2.5, 2.25, '2.5', 2, null, 2), (4, 3.33, 7, 9, '4', 4, null, 4), \
     (null, null, null, null, null, null, null, null), (7, 0.01, 3, 1000, '7', 7, null, null)",
];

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
    for sql in SETUP {
        assert!(svc.execute(&token, sql).is_ok(), "{sql}");
    }
    (svc, token)
}

/// The value as Snowflake's SQL API writes it.
fn text(value: &Value) -> String {
    match value {
        Value::Null => "NULL".into(),
        Value::Float(f) => f.to_string(),
        Value::Text(t) => t.clone(),
        Value::Number { unscaled, scale } => {
            let scale = usize::from(*scale);
            let digits = format!("{:0>width$}", unscaled.unsigned_abs(), width = scale + 1);
            let (whole, rest) = digits.split_at(digits.len() - scale);
            let sign = if *unscaled < 0 { "-" } else { "" };
            let point = if scale == 0 { "" } else { "." };
            format!("{sign}{whole}{point}{rest}")
        }
        other => panic!("{other:?}"),
    }
}

fn check(cases: &[(&str, &str)]) {
    let (svc, token) = session();
    let mut wrong = Vec::new();
    for (select, expected) in cases {
        let sql = if select.starts_with("select ") {
            (*select).to_owned()
        } else {
            format!("select {select} from d.public.t")
        };
        let got = match svc.execute(&token, &sql) {
            Ok(out) => {
                let rows = out.rows.iter().map(|row| {
                    let cells = row.iter().zip(&out.columns);
                    let cells = cells.map(|(v, c)| format!("{} {}", text(v), c.ty));
                    cells.collect::<Vec<_>>().join(", ")
                });
                rows.collect::<Vec<_>>().join("; ")
            }
            Err(e) => format!("ERR {} {}", e.error.code, e.error.message),
        };
        if got != *expected {
            wrong.push(format!("{select}\n  expected {expected}\n  got      {got}"));
        }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

#[test]
fn averages_and_sums() {
    check(&[
        ("avg(n)", "3.500000 NUMBER(38,6)"),
        ("avg(n2)", "1.77250000 NUMBER(28,8)"),
        ("avg(n30)", "3.40586250000 NUMBER(38,11)"),
        ("avg(f)", "253.1875 FLOAT"),
        ("avg(s)", "3.625 FLOAT"),
        ("sum(n)", "14 NUMBER(38,0)"),
        ("sum(n2)", "7.09 NUMBER(22,2)"),
        ("sum(s)", "14.5 FLOAT"),
        (
            "select sum(x), avg(x) from values (' 1 '), ('2.5'), (null), ('1e1') as v (x)",
            "13.5 FLOAT, 4.5 FLOAT",
        ),
        (
            "select sum(s) over () from d.public.t limit 1",
            "14.5 FLOAT",
        ),
        (
            "select sum(x) from values ('abc') as v (x)",
            "ERR 100038 Numeric value 'abc' is not recognized",
        ),
    ]);
}

#[test]
fn medians_and_percentiles() {
    check(&[
        ("median(n)", "3.000 NUMBER(38,3)"),
        ("median(n2)", "1.87500 NUMBER(13,5)"),
        ("median(n30)", "2.75000000 NUMBER(33,8)"),
        ("median(f)", "5.625 FLOAT"),
        ("median(s)", "3.500 NUMBER(12,3)"),
        (
            "select median(x), percentile_cont(0.25) within group (order by x) \
             from values ('100'), ('20'), ('3'), ('4') as v (x)",
            "11.500 NUMBER(12,3), 40.000 NUMBER(12,3)",
        ),
        (
            "select median(x) from values ('2.5'), ('-2.5'), ('1234567890.5') as v (x)",
            "ERR 100039 Numeric value '1234567890.5' is out of range",
        ),
        (
            "percentile_cont(0.5) within group (order by n)",
            "3.000 NUMBER(38,3)",
        ),
        (
            "percentile_cont(0.25) within group (order by n)",
            "1.750 NUMBER(38,3)",
        ),
        (
            "percentile_cont(0.333) within group (order by n)",
            "1.999 NUMBER(38,3)",
        ),
        (
            "percentile_cont(0.5) within group (order by n2)",
            "1.87500 NUMBER(13,5)",
        ),
        (
            "percentile_cont(0.5) within group (order by f)",
            "5.625 FLOAT",
        ),
        (
            "percentile_cont(0.5) within group (order by n desc)",
            "3.000 NUMBER(38,3)",
        ),
        (
            "percentile_cont(0) within group (order by n)",
            "1.000 NUMBER(38,3)",
        ),
        (
            "percentile_cont(1) within group (order by n desc)",
            "1.000 NUMBER(38,3)",
        ),
        (
            "select percentile_cont(0.3333333) within group (order by x desc), \
             percentile_cont(0.1666666) within group (order by x), \
             percentile_cont(0.3333333) within group (order by -x) from values (1), (2) as v (x)",
            // Snowflake types a column of `VALUES` by its values, so it has (4,3).
            "1.667 NUMBER(38,3), 1.167 NUMBER(38,3), -1.667 NUMBER(38,3)",
        ),
        (
            "select percentile_cont(0.1234567890123) within group (order by x) \
             from values (0), (1000000000000) as v (x)",
            "123456789012.300 NUMBER(38,3)",
        ),
        (
            "select percentile_cont(2) within group (order by x) from (select 1 x) where false",
            "ERR 100050 Invalid parameter value: 2. Reason: percentile must be between 0 and 1",
        ),
        (
            "select n, median(n) over (partition by n > 1) from d.public.t where n < 3 order by n",
            "1 NUMBER(38,0), 1.000 NUMBER(38,3); 2 NUMBER(38,0), 2.000 NUMBER(38,3)",
        ),
    ]);
}

#[test]
fn variances() {
    check(&[
        ("var_pop(n)", "5.250000 NUMBER(38,6)"),
        ("var_samp(n)", "7.000000 NUMBER(38,6)"),
        ("variance(n)", "7.000000 NUMBER(38,6)"),
        ("variance_samp(n)", "7.000000 NUMBER(38,6)"),
        ("variance_pop(n)", "5.250000 NUMBER(38,6)"),
        ("var_pop(n2)", "1.5836187500 NUMBER(38,10)"),
        ("var_samp(n2)", "2.1114916667 NUMBER(38,10)"),
        ("var_pop(n30)", "4.778135606719 NUMBER(38,12)"),
        ("var_pop(n1)", "1.55555556 NUMBER(38,8)"),
        ("var_samp(n38)", "7.000000 NUMBER(38,6)"),
        ("var_samp(s)", "6.5625 FLOAT"),
        ("var_pop(s)", "4.921875 FLOAT"),
        ("var_pop(f)", "185918.16796875 FLOAT"),
        ("var_samp(one)", "NULL NUMBER(38,6)"),
        ("var_pop(one)", "0.000000 NUMBER(38,6)"),
        (
            "select var_pop(x) over (order by x), var_samp(x) over (order by x rows between 1 \
             preceding and current row) from values (1), (2), (4), (7) as v (x) order by x",
            "0.000000 NUMBER(38,6), NULL NUMBER(38,6); 0.250000 NUMBER(38,6), 0.500000 \
             NUMBER(38,6); 1.555556 NUMBER(38,6), 2.000000 NUMBER(38,6); 5.250000 NUMBER(38,6), \
             4.500000 NUMBER(38,6)",
        ),
    ]);
}

/// Over groups the parts of an aggregate are put together, also of distinct values.
#[test]
fn a_distinct_variance_over_groups() {
    check(&[
        (
            "select var_pop(distinct x), count(*) from values (1, 1), (1, 4), (2, 7) as v (k, x) \
             group by k order by k",
            "2.250000 NUMBER(38,6), 2 NUMBER(38,0); 0.000000 NUMBER(38,6), 1 NUMBER(38,0)",
        ),
        (
            "select var_pop(distinct x), count(distinct y) from values (1, 1), (1, 2), (3, 3) \
             as v (x, y)",
            "1.000000 NUMBER(38,6), 3 NUMBER(38,0)",
        ),
        (
            "select var_pop(x) from values (0), (30000000000000000) as v (x)",
            "ERR 100046 Number out of representable range",
        ),
    ]);
    let (svc, token) = session();
    for call in [
        "var_pop(true)",
        "percentile_cont(0.5) within group (order by true)",
    ] {
        assert!(
            svc.execute(&token, &format!("select {call}")).is_err(),
            "{call}"
        );
    }
}
