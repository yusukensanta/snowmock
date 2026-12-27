//! Long chains of arithmetic: the time to plan one (#868, #893), and that it gives what
//! a short one does.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

/// A session with the table `t` of two rows.
struct Session {
    svc: Service,
    token: String,
}

impl Session {
    fn new() -> Self {
        let clock = VirtualClock::starting_at(Timestamp::from_micros(1_798_200_000_000_000));
        let svc = Service::new(Arc::new(clock));
        let credentials = Credentials {
            account: None,
            user: Some("tester".into()),
        };
        let login = svc.login(&credentials, &RequestedContext::default());
        let token = login.unwrap().session_token;
        let session = Self { svc, token };
        for sql in [
            "create database d",
            "use schema d.public",
            "create table t (a int, n number(5,2), z int, s varchar)",
            "insert into t values (3, 1.25, 0, 'x'), (4, null, 2, '5')",
            "create table u (a int, m int)",
            "insert into u values (3, 30), (4, 40)",
        ] {
            session.run(sql);
        }
        session
    }

    /// The rows of `sql`, or the code and message of its error.
    fn run(&self, sql: &str) -> String {
        match self.svc.execute(&self.token, sql) {
            Ok(out) => format!("{:?}", out.rows),
            Err(e) => format!("{} {}", e.error.code, e.error.message),
        }
    }

    /// Runs `sql`, which has to succeed within `most`.
    fn within(&self, most: Duration, sql: &str) -> String {
        // The test measures the time itself, which no clock of the server's can.
        #[allow(clippy::disallowed_methods)]
        let started = std::time::Instant::now();
        let out = self.svc.execute(&self.token, sql);
        let took = started.elapsed();
        let out = out.unwrap_or_else(|e| panic!("{}: {}", e.error, &sql[..80]));
        assert!(took < most, "{took:?}: {}", &sql[..80]);
        format!("{:?}", out.rows)
    }
}

/// `count` terms joined by `op`.
fn chain(term: &str, op: &str, count: usize) -> String {
    vec![term; count].join(op)
}

/// About as many as a statement can have (the limit is 1,000 levels). They
/// take a second or two in a test build. With one call in another 300 took five and 1,000
/// some minutes, so the bound is far from both.
#[test]
fn hundreds_of_terms_are_planned_in_seconds() {
    let session = Session::new();
    let most = Duration::from_secs(25);
    for sql in [
        format!("select {}", chain("1", " + ", 990)),
        format!("select {} from t", chain("a", " - ", 990)),
        format!("select a from t where {} > 0", chain("a", " + ", 990)),
        format!("select {} from t", chain("a::float", " + ", 800)),
        format!("select {} from t", chain("s || a || n", " || ", 300)),
        format!(
            "select {0}, count(*) from t group by {0}",
            chain("a || '-'", " || ", 300)
        ),
        format!(
            "select a from t where {} > 0",
            chain("n::float", " * ", 800)
        ),
        format!(
            "select {0}, count(*) from t group by {0}",
            chain("a", " + ", 400)
        ),
    ] {
        session.within(most, &sql);
    }
}

/// Values, types and errors recorded on Snowflake 2026-12-27.
#[test]
fn a_long_chain_answers_as_snowflake_does() {
    let session = Session::new();
    let sum = format!(
        "n + 1 - 2 * 3 + a - 0.5 + {} - a / 7",
        chain("n", " + ", 13)
    );
    let product = "n * 2 * 3 / 4 * 5 / a * 7 / 3 * 2 / 3 * 2 / 3 * 2 / 3 * 2 / 3 * 2 % 5";
    for (expr, value, ty) in [
        (sum.as_str(), "14.571429", "NUMBER(38,6)"),
        (product, "2.880658436214", "NUMBER(24,12)"),
    ] {
        let sql = format!("select ({expr})::varchar, system$typeof({expr}) from t where a = 3");
        let out = session.run(&sql);
        assert!(out.contains(&format!("\"{value}\"")), "{sql}: {out}");
        assert!(out.contains(ty), "{sql}: {out}");
    }
    // The first step that fails, before the text after it is read.
    let product = format!("{} * b * b * b * s::int", chain("1", " * ", 16));
    let out = session.run(&format!(
        "select {product} from (select 10000000000000000000::number(38,0) b, s from t)"
    ));
    assert!(out.starts_with("100046 "), "{out}");
    assert!(out.ends_with("value 1e+57"), "{out}");
}

/// `FLOAT`s are added in the order of the chain, beside numbers too, and there is one
/// `NaN` (recorded on Snowflake 2026-12-27). A literal `NULL` makes the chain `NULL`
/// without a look at the rest, as in a short one.
#[test]
fn a_long_chain_of_floats_answers_as_snowflake_does() {
    let session = Session::new();
    let floats = chain("f", " + ", 17);
    let from = "(select 0.1::float f, 3::number(38,0) a, 1.25::number(5,2) n, 'x' s)";
    let run = |expr: String| session.run(&format!("select {expr} from {from}"));
    let sum = format!("{floats} + a * 2 - n");
    assert_eq!(run(sum.clone()), "[[Float(6.45)]]");
    assert!(run(format!("system$typeof({sum})")).contains("FLOAT"));
    assert_eq!(
        run(format!("({floats} + 'NaN'::float)::varchar")),
        run("'NaN'".into())
    );
    assert_eq!(
        run(format!("{floats} + s::float + null")),
        run("f + s::float + null".into())
    );
}

/// A column of numbers and texts is a number only after the chain is planned.
#[test]
fn a_long_chain_reads_a_mixed_set_operation() {
    let session = Session::new();
    for (chained, union) in [
        (
            chain("x", " + ", 20),
            "select 1.5::float x union all select '1.5'",
        ),
        (
            format!("1e0 + {}", chain("x", " + ", 20)),
            "select 1 x union all select '1'",
        ),
    ] {
        let few = format!("({0}) + ({0})", chain("x", " + ", 10));
        let run = |expr: &str| session.run(&format!("select ({expr})::int from ({union})"));
        let (long, short) = (run(&chained), run(&few));
        assert!(long.starts_with('['), "{union}: {long}");
        if union.contains("1.5") {
            assert_eq!(long, short, "{union}");
        }
    }
}

/// Brackets around every ten terms on the right side keep the chains short.
#[test]
fn a_long_chain_is_a_short_one_everywhere() {
    let session = Session::new();
    // The sums of these `FLOAT`s are exact, so brackets don't change them.
    for term in ["n", "n::float"] {
        let long = format!("a + {}", chain(term, " + ", 30));
        let short = format!("a + ({0}) + ({0}) + ({0})", chain(term, " + ", 10));
        for shape in [
            "select {} from t order by a",
            "select {} x from t order by x nulls first",
            "select a from t order by {} desc nulls last",
            "select a from t where {} > 40",
            "select sum({}), max({}), count({}) from t",
            "select {}, count(*) from t group by {} order by 1",
            "select {} + 1, count(*) from t group by {} order by 1",
            "select count(*) from t group by rollup({}, a) order by 1",
            "select a, count(*) from t group by a having sum({}) > 40",
            "select a, sum(a) over (partition by {} order by {}) from t order by a",
            "select a, row_number() over (order by {} nulls first) r from t qualify r = 1",
            "select t.a, m from t join u on u.m > {0t} order by 1, 2",
            "select t.a, (select max(m) from u where u.a = t.a + 0 * ({0t})) from t order by 1",
            "select distinct {} from t order by 1",
            "select {} from t union all select 1.5 from t order by 1 nulls first",
            "select iff({} > 40, 'big', 'small') from t order by 1",
            "select a, case when a = 3 then {} else 0 end from t order by a",
            "with c as (select {} x from t) select x, x + 1 from c order by 1",
            "select {} + avg(a) from t group by a, n order by 1",
        ] {
            let sql = |expr: &str| {
                let of_t = expr.replace("a +", "t.a +").replace('n', "t.n");
                shape.replace("{0t}", &of_t).replace("{}", expr)
            };
            let (long, short) = (session.run(&sql(&long)), session.run(&sql(&short)));
            assert!(long.starts_with('['), "{shape}: {long}");
            assert_eq!(long, short, "{shape}");
        }
    }
}

/// What a condition guards isn't evaluated, and a divisor of 0 is still an error.
#[test]
fn a_long_chain_that_can_fail_is_guarded() {
    let session = Session::new();
    let tail = chain("1", " + ", 20);
    let by_z = format!("10 / z + {tail}");
    for (sql, expected) in [
        (format!("select {by_z} from t"), "100051 Division by zero"),
        (
            format!("select t.a from t join u on u.a = t.a where t.z <> 0 and {by_z} > 1"),
            "4",
        ),
        // The NULL after the division doesn't hide its error.
        (
            format!(
                "select t.a from t join u on u.a = t.a where t.a / (t.z - 2) + {tail} + t.n > 1"
            ),
            "100051 Division by zero",
        ),
        // The division keeps its copy below the join, so the text of the other row isn't read.
        (
            format!(
                "select t.a from t join u on u.a = t.a where t.s::int < 40 and t.a / t.a + {} > 1.5",
                chain("t.z", " + ", 30)
            ),
            "4",
        ),
        (
            format!("select a from t where z <> 0 and s::int + {tail} > 1"),
            "4",
        ),
        (
            format!("select iff(z = 0, -1, {by_z})::int from t order by a"),
            "-1; 25",
        ),
        (
            format!("select coalesce(nullif(a, 4), {by_z})::int from t order by a"),
            "3; 25",
        ),
    ] {
        let expected = if expected.starts_with("100051") {
            expected.to_string()
        } else {
            let row = |n: &str| format!("[Number {{ unscaled: {n}, scale: 0 }}]");
            let rows: Vec<_> = expected.split("; ").map(row).collect();
            format!("[{}]", rows.join(", "))
        };
        assert_eq!(session.run(&sql), expected, "{sql}");
    }
}

/// Parts of a `||` that aren't strings, recorded on Snowflake 2026-12-27 (#398).
#[test]
fn other_types_are_joined_as_their_text() {
    let session = Session::new();
    for (expr, expected) in [
        ("7::number(38,0) || 1.5::number(5,2)", "71.50"),
        ("1 || 2", "12"),
        ("'x' || 1.50", "x1.5"),
        ("'x' || true || '2020-01-02'::date", "xtrue2020-01-02"),
        ("'2020-01-02'::date || 7", "2020-01-027"),
        (
            "'x' || '2020-01-02 03:04:05.678'::timestamp_ntz(3)",
            "x2020-01-02 03:04:05.678",
        ),
    ] {
        let out = session.run(&format!("select {expr}"));
        assert_eq!(out, format!("[[Text({expected:?})]]"), "{expr}");
        let ty = session.run(&format!("select system$typeof({expr})"));
        assert!(ty.contains("VARCHAR(134217728)"), "{expr}: {ty}");
    }
    assert_eq!(session.run("select 7 || null"), "[[Null]]");
    let out = session.run("select 1 || to_binary('41', 'hex')");
    assert!(out.starts_with("001044 "), "{out}");
    assert!(out.contains("'||': (NUMBER(1,0), BINARY("), "{out}");
    let out = session.run("select length(repeat('a', 134217728) || 1::number(38,0))");
    assert!(out.starts_with("100078 "), "{out}");
}
