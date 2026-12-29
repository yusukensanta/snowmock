//! `PERCENTILE_CONT` over a partition (#621), as recorded on Snowflake
//! 2026-12-26.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn over_a_partition() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let t = "from values (1,1),(1,2),(1,4),(2,10),(2,null),(3,null) t(g, v)";
    let mut wrong = String::new();
    for (call, expected) in [
        (
            "percentile_cont(0.5) within group (order by v) over (partition by g)",
            "2000 2000 2000 10000 10000 -",
        ),
        (
            "percentile_cont(0.25) within group (order by v desc) over (partition by g)",
            "3000 3000 3000 10000 10000 -",
        ),
        (
            "percentile_cont((0.25)) within group (order by v desc) over (partition by g)",
            "3000 3000 3000 10000 10000 -",
        ),
        (
            "percentile_cont(0.5) within group (order by v) over ()",
            "3000 3000 3000 3000 3000 3000",
        ),
        (
            "percentile_cont(0.5) within group (order by v) over (order by v)",
            "ERR 002303",
        ),
        (
            "percentile_cont(1.5) within group (order by v) over ()",
            "ERR 100050",
        ),
        (
            "percentile_cont(1.5) within group (order by v desc) over ()",
            "ERR 100050",
        ),
    ] {
        let sql = format!("select {call} {t} order by g, v");
        let got = match svc.execute(&token, &sql) {
            Ok(out) => {
                let cell = |row: &Vec<Value>| match &row[0] {
                    Value::Number { unscaled, .. } => unscaled.to_string(),
                    _ => "-".into(),
                };
                out.rows.iter().map(cell).collect::<Vec<_>>().join(" ")
            }
            Err(e) => format!("ERR {}", e.error.code),
        };
        if got != expected {
            wrong = format!("{wrong}\n{sql}\n  expected {expected}\n  got      {got}");
        }
    }
    assert!(wrong.is_empty(), "{wrong}");
}

/// The percentile is a constant (#621): an expression is `001015`, as recorded on
/// Snowflake 2026-12-27.
#[test]
fn a_percentile_is_a_constant() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let t = "from values (1),(2) t(x)";
    let mut wrong = String::new();
    for function in ["percentile_cont", "percentile_disc"] {
        for (percentile, refused) in [
            ("0.5", false),
            ("(0.5)", false),
            ("5e-1", false),
            ("0.5::number(2,1)", true),
            ("(0.5::float)", true),
            ("'0.5'", true),
            ("+0.5", true),
            ("0.1 + 0.4", true),
            ("abs(0.5)", true),
            ("to_number('0.5', 2, 1)", true),
            ("null", true),
            ("try_cast('0.5' as float)", true),
            ("case when true then 0.5 end", true),
            ("floor(0.5)", true),
            ("ceil(0.5)", true),
            ("(select 0.5)", true),
            ("getvariable('P')", true),
        ] {
            let sql = format!("select {function}({percentile}) within group (order by x) {t}");
            let code = svc.execute(&token, &sql).err().map(|e| e.error.code);
            let expected = refused.then_some("001015");
            if code.as_deref() != expected {
                wrong = format!("{wrong}\n{sql}\n  expected {expected:?}, got {code:?}");
            }
        }
    }
    // A block writes the value of a variable into a statement that takes no binds.
    for sql in [
        "create database d",
        "execute immediate $$ declare p number(2,1) default 0.5; begin \
         create table d.public.t as select percentile_cont(:p) within group (order by x) v \
         from values (1),(2) t(x); return 1; end $$",
        "set p = 0.5",
        "select percentile_cont($p) within group (order by x) from values (1),(2) t(x)",
    ] {
        if let Err(e) = svc.execute(&token, sql) {
            wrong = format!("{wrong}\n{sql}\n  {} {}", e.error.code, e.error.message);
        }
    }
    assert!(wrong.is_empty(), "{wrong}");
}

/// Of a `FLOAT`, as recorded on Snowflake 2026-12-29. The engine's own answer to the
/// first is 0.0999995.
#[test]
#[allow(clippy::float_cmp)]
fn of_floats() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let (inf, nan) = (Some(f64::INFINITY), Some(f64::NAN));
    let mut wrong = String::new();
    for (call, values, expected) in [
        (
            "(0.3) # x",
            "(-1),(0),(0.5),(1.5),(2.5)",
            Some(0.099_999_999_999_999_98),
        ),
        (
            "(0.3) # x",
            "(0.5),(null),(-1),(0)",
            Some(-0.399_999_999_999_999_9),
        ),
        (
            "(0.3) # x desc",
            "(-1),(0),(0.5)",
            Some(0.199_999_999_999_999_96),
        ),
        ("(0.123456789) # x", "(-1),(0),(0.5)", Some(-0.753_086_422)),
        (
            "(0.123456789) # x desc",
            "(-1),(0),(0.5),(1.5),(2.5)",
            Some(2.006_172_844),
        ),
        (
            "(0.123456789) # x",
            "(1e300),(-1e300)",
            Some(-7.530_864_22e299),
        ),
        ("(0) # x", "(1e300),(-1e300)", Some(-1e300)),
        ("(1) # x", "(1e300),(-1e300)", Some(1e300)),
        ("(0.5) # x", "(7)", Some(7.0)),
        ("(0.5) # x", "(null)", None),
        ("(0.3) # x", "(1),('inf'::float)", inf),
        ("(0) # x", "(1),('inf'::float)", Some(1.0)),
        ("(0.3) # x", "('inf'::float),('inf'::float)", inf),
        ("(0.3) # x", "('-inf'::float),('inf'::float)", nan),
        ("(0.5) # x", "('nan'::float),(1),(2)", Some(2.0)),
        ("(0.3) # x desc", "('nan'::float),(1),(2)", nan),
        ("(0.3) # x) over (", "(1),(3)", Some(1.6)),
        ("(0.3) # x desc) over (", "(1),(3)", Some(2.4)),
    ] {
        let call = call.replace('#', "within group (order by");
        let sql = format!(
            "select percentile_cont{call}) from (select column1::float x from values {values}) \
             limit 1"
        );
        let got = match svc.execute(&token, &sql) {
            Ok(out) => match &out.rows[0][0] {
                Value::Float(v) => Ok(Some(*v)),
                Value::Null => Ok(None),
                other => Err(format!("{other:?}")),
            },
            Err(e) => Err(e.error.message),
        };
        let same =
            |a: f64, b: f64| a == b || a.is_nan() && b.is_nan() || (a - b).abs() < 1e-15 * b.abs();
        let right = match (&got, expected) {
            (Ok(Some(got)), Some(expected)) => same(*got, expected),
            (Ok(None), None) => true,
            _ => false,
        };
        if !right {
            wrong = format!("{wrong}\n{sql}\n  expected {expected:?}\n  got      {got:?}");
        }
    }
    // The percentile of each group is a constant, not a column (recorded 2026-12-29).
    for values in ["x::float x, column2::float p", "x, column2 p"] {
        for over in ["", " over (partition by g)"] {
            let sql = format!(
                "select percentile_cont(p) within group (order by x){over} from (select {values}, \
                 1 g from (select column1 x, column2 from values (1, 0.3), \
                 (2, 0.4)))"
            );
            let error = svc.execute(&token, &sql).err().unwrap().error;
            assert_eq!(error.code, "001015", "{sql}: {error}");
            assert!(
                error.message.ends_with("needs to be constant, found 'P'"),
                "{error}"
            );
        }
    }
    assert!(wrong.is_empty(), "{wrong}");
}
