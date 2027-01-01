//! The bit functions of a computed constant keep the type that was planned
//! (#1412); the widths are those recorded from Snowflake 2026-12-30.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn a_table_of_computed_constants() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let run = |sql: &str| {
        svc.execute(&token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
    };
    run("create database d");
    run(
        "create table a as select bitand('1' || '', 3) c, bitand('1', 3) lit, \
         bitand('100' || '', 3) d, bitnot('5' || '') g, bitshiftleft('1' || '', 3) h, \
         bitor('1'::varchar, 2) e, getbit('5'::varchar, 0) b",
    );
    let types: Vec<Value> = (run("describe table a").rows.iter())
        .map(|row| row[1].clone())
        .collect();
    let expected = [13, 2, 13, 13, 38, 19, 13].map(|p| Value::text(format!("NUMBER({p},0)")));
    assert_eq!(types, expected);
    run(
        "create table g as select bitand(concat('1', ''), 3) c, bitand(1 + 1, 3) n, \
         bitand(abs(-100000), 3) m, bitor(1 + 1, 3) o, getbit(2 * 8, 4) p",
    );
    run("select * from g");
    // An argument that names a column which folding takes away.
    run("create table s (v varchar)");
    run("insert into s values ('7')");
    run("create table c as select bitand(coalesce('1', v), 3) a, \
         bitand(iff(true, '1', v), 3) b, getbit(case when 1 = 0 then v else '1' end, 0) c from s");
    run("update c set a = bitand(nvl('1', 'x'), 3)");
}

/// A cast to an integer name has 38 digits, also behind a subquery (#1473,
/// recorded 2026-12-30).
#[test]
fn the_digits_of_a_cast_to_an_integer() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let run = |sql: &str| {
        svc.execute(&token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
    };
    run("create database d");
    run(
        "create table t as select bitxor(a, b) direct, bitxor(b, a) other, bitxor(a, a) own, \
         bitand(a, b) c, bitor(a, b) e, bitnot(a) f, bitshiftright(a, 1) g, \
         bitxor('7'::int, b) written, bitxor(-a, b) negated, bitxor(a + a, b) added, \
         bitxor(try_cast('7' as int), b) tried, bitxor(length('ab'), b) counted, \
         bitxor(b, b) narrow from (select '7'::int a, 1::number(5,0) b)",
    );
    run(
        "create table u as select bitxor(max(a), 1::number(5,0)) m, \
         bitxor(sum(a), 1::number(5,0)) s from (select '7'::int a)",
    );
    let types = |table: &str| -> Vec<Value> {
        (run(&format!("describe table {table}")).rows.iter())
            .map(|row| row[1].clone())
            .collect()
    };
    let expected = [38, 38, 38, 38, 38, 38, 38, 38, 38, 38, 38, 18, 5];
    let number = |p: &u8| Value::text(format!("NUMBER({p},0)"));
    assert_eq!(types("t"), expected.iter().map(number).collect::<Vec<_>>());
    assert_eq!(types("u"), [38, 38].iter().map(number).collect::<Vec<_>>());
    run(
        "create table v as select bitxor(k, 1) a, bitxor(x, 1) b from \
         (select k, sum(k) over () x from (select '7'::int k) group by rollup(k))",
    );
    assert_eq!(types("v"), [38, 38].iter().map(number).collect::<Vec<_>>());
    // A recursive CTE runs, with the narrower types (#1473).
    run("with recursive r(i, b) as (select 1, bitxor('7'::int, 0) \
         union all select i + 1, b from r where i < 3) select * from r");
}

/// Arithmetic over a bit function of a cast to an integer name has its 38 digits too
/// (#1530, recorded 2026-12-31).
#[test]
fn arithmetic_over_a_widened_bit_function() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let run = |sql: &str| {
        svc.execute(&token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
    };
    let of = |sql: &str| run(sql).rows[0][0].clone();
    for (expr, scale) in [
        ("bitxor(a, 3) + 1", 0),
        ("bitxor(a, 3) - 1", 0),
        ("bitxor(a, 3) * 1.5", 1),
        ("bitxor(a, 3) / 2", 6),
        ("mod(bitxor(a, 3), 2)", 0),
        ("bitxor(a, 3) % 2", 0),
        ("-bitxor(a, 3) + 1", 0),
        ("bitxor(a, 3) + 1.5", 1),
        ("2 * bitxor(a, 3) * 2", 0),
        ("(bitxor(a, 3) + 1) * 10", 0),
        ("bitxor(a, 3) + '1'", 0),
        ("bitxor(a, 3) * '1.5'", 1),
        // A chain that becomes one call while it is optimized.
        (
            "bitxor(a, 3) + 1 + 1 + 1 + 1 + 1 + 1 + 1 + 1 + 1 + 1 + 1 + 1 + 1 + 1 + 1 + 1 + 1 + 1",
            0,
        ),
    ] {
        let sql = format!("select system$typeof({expr}) from (select '7'::int a)");
        let want = Value::text(format!("NUMBER(38,{scale})"));
        assert_eq!(of(&sql), want, "{expr}");
    }
    let above = of("select system$typeof(x + 1) from \
         (select bitxor(a, 3) x from (select '7'::int a))");
    assert_eq!(above, Value::text("NUMBER(38,0)"));
    let summed =
        of("select system$typeof(sum(bitxor(a, 3) + 1)) from (select '7'::int a) group by a");
    assert_eq!(summed, Value::text("NUMBER(38,0)"));
    // `BITOR`, as the list takes no `BITXOR`.
    // A `VALUES` list takes the wider type too.
    for (sql, want) in [
        ("select * from values (bitor('7'::int, 3) + 1)", "8"),
        (
            "select column1 + 1 from values (bitor('7'::int, 3) + 1, 2)",
            "9",
        ),
        (
            "select sum(column1) from values (-bitor('7'::int, 3) * 2)",
            "-14",
        ),
        ("select * from values (bitor('7'::int, 3))", "7"),
        ("select * from values (bitor('7'::int, 3) + 1), (null)", "8"),
    ] {
        let value = of(&format!("select x::varchar from ({sql}) v(x) limit 1"));
        assert_eq!(value, Value::text(want), "{sql}");
    }
    // The values stay, and a narrow one keeps its digits.
    let value = of("select (bitxor(a, 3) + 1)::varchar from (select '7'::int a)");
    assert_eq!(value, Value::text("5"));
    let narrow = of("select system$typeof(bitxor(a, 3) + 1) from (select 7::number(5,0) a)");
    assert_eq!(narrow, Value::text("NUMBER(6,0)"));
}

/// A conditional that returns such a bit function has its 38 digits too (#1599, recorded
/// 2027-01-01). A cast that the statement wrote keeps its own.
#[test]
fn a_conditional_of_a_widened_bit_function() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let of = |expr: &str| {
        let sql = format!("select system$typeof({expr}) from (select '7'::int a)");
        let result = svc.execute(&token, &sql);
        result.unwrap_or_else(|e| panic!("{sql}: {e:?}")).rows[0][0].clone()
    };
    for (expr, want) in [
        ("iff(true, bitxor(a, 3), 0)", "38,0"),
        ("case when a > 0 then 0 else bitxor(a, 3) end", "38,0"),
        ("coalesce(bitxor(a, 3), 0)", "38,0"),
        ("nvl(0, bitxor(a, 3))", "38,0"),
        ("nvl2(a, bitxor(a, 3), 0)", "38,0"),
        ("decode(a, 7, bitxor(a, 3), 0)", "38,0"),
        ("zeroifnull(bitxor(a, 3))", "38,0"),
        ("nullif(bitxor(a, 3), 0)", "38,0"),
        ("iff(true, bitxor(a, 3), 1.55)", "38,2"),
        ("iff(true, iff(true, bitxor(a, 3), 0), 1)", "38,0"),
        ("iff(true, bitxor(a, 3), 0) + 1", "38,0"),
        (
            "case when a > 0 then bitxor(a, 3)::number(10, 0) else 0 end",
            "10,0",
        ),
        ("iff(true, bitxor(length('abc'), 3), 0)", "18,0"),
    ] {
        assert_eq!(of(expr), Value::text(format!("NUMBER({want})")), "{expr}");
    }
    // What a conditional only tests or compares gives it no digits, beside a bit function
    // that is widened too.
    let from = "(select '7'::int a, 2::number(5,0) b, 1::number(38,0) c)";
    for (expr, want) in [
        ("nvl2(bitxor(a, 3), b, 0)", "5,0"),
        ("nvl2(bitxor(a, 3), 1, 0)", "1,0"),
        ("nvl2(c, b, 0)", "5,0"),
        ("decode(c, 1, b, 0)", "5,0"),
        ("decode(b, c, b, 0)", "5,0"),
        ("case when c > 0 then b else 0 end", "5,0"),
        ("case c when 1 then b else 0 end", "5,0"),
        ("case b when c then b else 0 end", "5,0"),
        ("iff(c > 0, b, 0)", "5,0"),
        // `NULLIF` has the digits of both.
        ("nullif(b, bitxor(a, 3))", "38,0"),
    ] {
        let sql = format!("select bitxor(a, 3), system$typeof({expr}) from {from}");
        let result = svc
            .execute(&token, &sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        let want = Value::text(format!("NUMBER({want})"));
        assert_eq!(result.rows[0][1], want, "{expr}");
    }
    // As a branch of a `UNION`, on either side.
    let widened = "select iff(true, bitxor(a, 3), 0) x from (select '7'::int a)";
    for sql in [
        format!("select system$typeof(x) from ({widened} union all select 1) limit 1"),
        format!("select system$typeof(x) from (select 1 x union all {widened}) limit 1"),
    ] {
        let result = svc
            .execute(&token, &sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        assert_eq!(result.rows[0][0], Value::text("NUMBER(38,0)"), "{sql}");
    }
}

/// So have `ABS` and the functions that round it (recorded 2027-01-01, #1599).
#[test]
fn abs_and_round_of_a_widened_bit_function() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let run = |sql: &str| {
        svc.execute(&token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
    };
    let of = |expr: &str| {
        let sql = format!("select system$typeof({expr}) from (select '7'::int a)");
        run(&sql).rows[0][0].clone()
    };
    for (expr, want) in [
        ("abs(bitxor(a, 3))", "38,0"),
        ("abs(abs(bitxor(a, 3)))", "38,0"),
        ("abs(-bitxor(a, 3))", "38,0"),
        ("abs(bitxor(a, 3)) + 1", "38,0"),
        ("abs(bitxor(a, 3) + 1.5)", "38,1"),
        ("iff(true, abs(bitxor(a, 3)), 0)", "38,0"),
        ("abs(iff(true, bitxor(a, 3), 0))", "38,0"),
        ("round(bitxor(a, 3))", "38,0"),
        ("round(bitxor(a, 3), 1)", "38,0"),
        ("round(bitxor(a, 3), -1)", "38,0"),
        ("round(bitxor(a, 3) + 1.5)", "38,0"),
        ("round(bitxor(a, 3) / 2, 2)", "38,2"),
        ("round(coalesce(bitxor(a, 3), 0), -1)", "38,0"),
        ("trunc(bitxor(a, 3))", "38,0"),
        ("truncate(bitxor(a, 3), 0)", "38,0"),
        ("floor(bitxor(a, 3))", "38,0"),
        ("floor(bitxor(a, 3), -2)", "38,0"),
        ("ceil(bitxor(a, 3), 1)", "38,0"),
        ("ceil(bitxor(a, 3) + 1.55, 1)", "38,1"),
        // The engine's own `FLOOR` has fewer digits the more places its value has.
        ("floor(bitxor(a, 3) + 1.55)", "38,0"),
        ("ceil(bitxor(a, 3) / 2)", "38,0"),
        ("floor(bitxor(a, 3) / 2) + 1", "38,0"),
        ("sign(bitxor(a, 3))", "2,0"),
        ("abs(bitxor(a, 3)::number(10, 0))", "10,0"),
        ("round(bitxor(a, 3)::number(10, 2), 1)", "11,1"),
        ("abs(bitxor(a, 3))::number(12, 0)", "12,0"),
        ("abs(bitxor(length('abc'), 3))", "18,0"),
    ] {
        assert_eq!(of(expr), Value::text(format!("NUMBER({want})")), "{expr}");
    }
    // Beside a widened value, another one keeps its digits.
    let result = run(
        "select bitxor(a, 3), system$typeof(abs(b)), system$typeof(round(b, -1)) \
         from (select '7'::int a, 2::number(5,0) b)",
    );
    let want = ["NUMBER(5,0)", "NUMBER(6,0)"].map(Value::text);
    assert_eq!(result.rows[0][1..], want);
    let result = run(
        "select bitxor(a, 3), system$typeof(round(1::number(36,0), -1)), \
         system$typeof(floor(1.55::number(36,2))) from (select '7'::int a)",
    );
    let want = ["NUMBER(37,0)", "NUMBER(37,0)"].map(Value::text);
    assert_eq!(result.rows[0][1..], want);
    // The values, which have more digits than the narrow type.
    let big = "select abs(bitshiftleft(a, 100))::varchar, round(bitshiftleft(a, 100), -1)::varchar \
         from (select 1::int a)";
    let want = [
        "1267650600228229401496703205376",
        "1267650600228229401496703205380",
    ];
    assert_eq!(run(big).rows[0], want.map(Value::text));
}

/// What marks a conditional's casts for the widening stays out of the plan's types.
#[test]
fn a_conditional_without_a_bit_function_is_as_any_column() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let run = |sql: &str| {
        svc.execute(&token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
    };
    run("create database d");
    run("create table t (a int, b number(5,0))");
    run("insert into t values (7, 3), (null, 4), (1, null)");
    run("create view u as select coalesce(b, 0) x from t union all select b from t");
    for sql in [
        "select x from (select coalesce(b, 0) x from t union select b from t) order by 1",
        "select distinct x from (select iff(true, b, 0) x from t union all select b from t)",
        "select sum(x) from (select b x from t union all select nvl(b, 0) from t)",
        "select x, count(*) from (select zeroifnull(b) x from t union all select 1) group by x",
        "select max(x) from (select nvl2(a, b, 0) x from t union all select 1)",
        "select sum(x) from u",
        "with recursive r(n) as (select coalesce(1, 0) union all \
         select coalesce(n + 1, 0) from r where n < 4) select sum(n) from r",
        "with recursive r(n) as (select 1::number(38,0) union all \
         select iff(true, n + 1, 0) from r where n < 4) select * from r order by 1",
    ] {
        run(sql);
    }
}
