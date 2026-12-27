//! Tables with a `TIMESTAMP_TZ` column (#221), beside what is recorded in
//! `recorded/timestamp_tz_columns.txt`: which partitions a filter reads, that rows are
//! told apart by the instant wherever they are compared, and what is still refused.

#![allow(clippy::unwrap_used)]

use std::fmt::Write as _;
use std::sync::Arc;

use snowmock_core::{SfType, Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, QueryOutcome, RequestedContext, Service};

struct Session {
    svc: Service,
    token: String,
}

impl Session {
    /// A session in Los Angeles, after `setup`.
    fn new(setup: &[&str]) -> Self {
        let clock = Arc::new(VirtualClock::starting_at(Timestamp::from_micros(0)));
        let svc = Service::new(clock);
        let credentials = Credentials {
            account: Some("acme".into()),
            user: Some("tester".into()),
        };
        let login = svc.login(&credentials, &RequestedContext::default());
        let token = login.unwrap().session_token;
        let session = Self { svc, token };
        for sql in ["create database d"].iter().chain(setup) {
            session.run(sql);
        }
        session
    }

    fn run(&self, sql: &str) -> QueryOutcome {
        match self.svc.execute(&self.token, sql) {
            Ok(out) => out,
            Err(e) => panic!("{sql}: {}", e.error),
        }
    }

    /// The rows of `sql`: `1 2; 3 -`.
    fn rows(&self, sql: &str) -> String {
        let text = |value: &Value| match value {
            Value::Null => "-".to_string(),
            Value::Text(text) => text.clone(),
            Value::Number { unscaled, scale: 0 } => unscaled.to_string(),
            other => format!("{other:?}"),
        };
        let rows = self.run(sql).rows;
        let rows = rows
            .iter()
            .map(|row| row.iter().map(text).collect::<Vec<_>>().join(" "));
        rows.collect::<Vec<_>>().join("; ")
    }

    fn check(&self, cases: &[(&str, &str)]) {
        let mut wrong = String::new();
        for (sql, expected) in cases {
            let got = self.rows(sql);
            if got != *expected {
                writeln!(wrong, "{sql}: {got}, not {expected}").unwrap();
            }
        }
        assert!(wrong.is_empty(), "{wrong}");
    }
}

/// Each `INSERT` writes a partition. The wall clocks of the first three are in
/// another order than their instants.
#[test]
fn a_filter_skips_partitions_by_the_instant() {
    let s = Session::new(&[
        "create table t (id int, tz timestamp_tz)",
        "insert into t values (1, '2024-01-01 23:00:00 +14:00')", // 09:00Z
        "insert into t values (2, '2024-01-01 02:00:00 -12:00')", // 14:00Z
        "insert into t values (3, '2024-01-01 20:00:00 Z')",
        "insert into t values (4, null)",
        // 1969-12-31 23:59:59.999999999Z, and a NULL.
        "insert into t values (5, '1970-01-01 00:59:59.999999999 +01:00'), (6, null)",
    ]);
    for (filter, ids, scanned) in [
        ("tz = '2024-01-01 14:00:00 Z'", "2", 1),
        ("tz = '2024-01-01 15:00:00 +01:00'::timestamp_tz", "2", 1),
        ("tz < '2024-01-01 14:00:00 Z'", "1; 5", 2),
        ("tz >= '2024-01-01 14:00:00 Z'", "2; 3", 2),
        ("'2024-01-01 14:00:00 Z'::timestamp_ltz < tz", "3", 1),
        // Without an offset it is Los Angeles' clock: 14:00Z.
        ("tz = '2024-01-01 06:00:00'::timestamp_ntz", "2", 1),
        ("tz between '2024-01-01' and '2024-01-02'", "1; 2; 3", 3),
        ("tz < '1970-01-01 00:00:00 Z'", "5", 1),
        ("tz >= '1970-01-01 00:00:00 Z' and id < 3", "1; 2", 2),
        ("tz <> '2024-01-01 14:00:00 Z'", "1; 3; 5", 3),
        (
            "tz in ('2024-01-01 14:00:00 Z'::timestamp_tz, '2024-01-01 21:00:00 +01:00'::timestamp_tz)",
            "2; 3",
            2,
        ),
        ("tz is null", "4; 6", 2),
        ("tz is not null", "1; 2; 3; 5", 4),
        ("tz is null or tz > '2024-01-01 14:00:00 Z'", "3; 4; 6", 3),
        // Says nothing about the instant, so only the other condition prunes.
        ("tz::date = '2024-01-01'", "1; 2; 3", 5),
        ("hour(tz) = 2 and id <= 2", "2", 2),
        (
            "hour(tz) = 20 or tz < '2024-01-01 10:00:00 Z'",
            "1; 3; 5",
            5,
        ),
        (
            "coalesce(tz, '2024-01-01 14:00:00 Z'::timestamp_tz) = '2024-01-01 14:00:00 Z'",
            "2; 4; 6",
            5,
        ),
        ("not (tz < '2024-01-01 14:00:00 Z')", "2; 3", 2),
    ] {
        let sql = format!("select id from t where {filter} order by id");
        assert_eq!(s.rows(&sql), ids, "{filter}");
        let scan = s.run(&sql).scan.unwrap();
        assert_eq!(scan.partitions_scanned, scanned, "{filter}");
    }
    // Statements that write read the same partitions.
    s.run("update t set id = 20 where tz = '2024-01-01 14:00:00 Z'");
    s.run("delete from t where tz < '1970-01-01 00:00:00 Z'");
    s.check(&[("select id from t order by id", "1; 3; 4; 6; 20")]);
}

#[test]
fn rows_are_told_apart_by_the_instant() {
    let s = Session::new(&[
        "create table p (id int, tz timestamp_tz, tz3 timestamp_tz(3))",
        "insert into p values
           (1, '2024-01-02 03:04:05.5 +01:00', '2024-01-02 03:04:05.5 +01:00'),
           (2, '2024-01-02 02:04:05.5 Z', null),
           (3, null, '2024-07-01 00:00:00 +09:00')",
        "insert into p values (4, '2024-07-01 00:00:00 +09:00', '2024-01-01 00:00:00 Z')",
    ]);
    s.check(&[
        ("select count(distinct tz), count(tz) from p", "2 3"),
        ("select count(*) from p group by tz order by 1", "1; 1; 2"),
        ("select count(*) from (select distinct tz from p)", "3"),
        (
            "select count(*) from (select tz from p union select tz3 from p)",
            "4",
        ),
        (
            "select count(*) from (select tz from p intersect select tz3 from p)",
            "3",
        ),
        (
            "select count(*) from (select tz from p except select '2024-01-02 02:04:05.5 Z'::timestamp_tz)",
            "2",
        ),
        (
            "select a.id, b.id from p a join p b using (tz) order by 1, 2",
            "1 1; 1 2; 2 1; 2 2; 4 4",
        ),
        (
            "select id, row_number() over (partition by tz order by id) from p order by id",
            "1 1; 2 2; 3 1; 4 1",
        ),
        (
            "select id, rank() over (order by tz) from p order by id",
            "1 1; 2 1; 3 4; 4 3",
        ),
        (
            "select id from p where tz in (select tz3 from p) order by id",
            "1; 2; 4",
        ),
        (
            "select id from p where tz = (select max(tz) from p)",
            "4",
        ),
    ]);
}

/// The largest scale of the branches, as recorded. With a smaller one drivers and a
/// `CREATE TABLE … AS` would cut the digits of the other branch.
#[test]
fn several_values_have_the_largest_scale() {
    let s = Session::new(&[
        "create table t (id int, z timestamp_tz, z3 timestamp_tz(3), d date)",
        "insert into t values (1, '2024-01-01 00:00:00.123456789 +01:00', '2024-01-01 00:00:00.5 Z', null)",
    ]);
    let mut wrong = String::new();
    for (query, scale) in [
        ("select z3 from t union all select z from t", 9),
        ("select z from t union all select z3 from t", 9),
        ("select z3 from t union select z from t", 9),
        ("select z3 from t union all select z3 from t", 3),
        ("select z3 from t intersect select z from t", 9),
        ("select coalesce(z3, z) from t", 9),
        ("select coalesce(z3, null) from t", 3),
        ("select iff(id = 1, z3, z3) from t", 3),
        ("select case when id = 1 then z3 else z end from t", 9),
        ("select nvl2(id, z3, z) from t", 9),
        ("select lag(z3, 1, z) over (order by id) from t", 9),
        ("select lag(z3, 1) over (order by id) from t", 3),
        ("select max(z3) from t", 3),
        // Named like a column of another scale.
        ("select z as z3 from t", 9),
        ("select z3 as z from t", 3),
        (
            "select * from values ('2024-01-01 00:00:00 Z'::timestamp_tz(0)), ('2024-01-01 00:00:00.5 Z'::timestamp_tz(3))",
            3,
        ),
    ] {
        let ty = s.run(query).columns[0].ty;
        if ty != (SfType::TimestampTz { scale }) {
            writeln!(wrong, "{query}: {ty}, not {scale}").unwrap();
        }
    }
    assert!(wrong.is_empty(), "{wrong}");
    s.run("create table u as select z3 a from t union all select z from t");
    s.check(&[(
        "select to_varchar(a, 'FF9') from u order by a",
        "123456789; 500000000",
    )]);
}

/// Of values of one instant the smallest offset is shown, whatever the order of the rows
/// (recorded 2026-12-26 with three orders).
#[test]
fn a_group_shows_its_smallest_offset() {
    let rows = [
        "'2024-01-01 03:00:00 +03:00'",
        "'2024-01-01 00:00:00 Z'",
        "'2023-12-31 19:00:00 -05:00'",
    ];
    for order in [[0, 1, 2], [2, 1, 0], [1, 2, 0]] {
        let s = Session::new(&["create table g (tz timestamp_tz)"]);
        for at in order {
            s.run(&format!("insert into g values ({})", rows[at]));
        }
        s.run("insert into g values (null)");
        let text = "to_varchar(tz, 'HH24:MI TZHTZM')";
        s.check(&[
            (
                &format!("select {text}, count(*) from g group by tz order by 2 desc"),
                "19:00 -0500 3; - 1",
            ),
            (
                &format!("select {text} from (select distinct tz from g) where tz is not null"),
                "19:00 -0500",
            ),
            (
                "select to_varchar(min(tz), 'HH24:MI TZHTZM'), to_varchar(max(tz), 'HH24:MI TZHTZM') from g",
                "19:00 -0500 03:00 +0300",
            ),
        ]);
    }
}

/// A partition from before the column was added has NULLs, and one from before a
/// column of its name was dropped doesn't show that one's values.
#[test]
fn an_added_column_is_null_in_older_partitions() {
    let s = Session::new(&[
        "create table t (id int, tz timestamp_tz)",
        "insert into t values (1, '2024-01-01 00:00:00 Z')",
        "alter table t drop column tz",
        "alter table t add column tz timestamp_tz(3)",
        "insert into t values (2, '2024-01-01 00:00:00.5555 +01:00')",
    ]);
    s.check(&[
        (
            "select id, tz::varchar from t order by id",
            "1 -; 2 2024-01-01 00:00:00.555 +0100",
        ),
        ("select id from t where tz is null", "1"),
        ("select id from t where tz = '2024-01-01 00:00:00 Z'", ""),
        ("select id from t where tz <= '2024-01-01 00:00:00 Z'", "2"),
    ]);
}

/// Values from before a `ROLLBACK` come back with their offsets.
#[test]
fn a_rollback_restores_the_values() {
    let s = Session::new(&[
        "create table t (id int, tz timestamp_tz)",
        "insert into t values (1, '2024-01-01 00:00:00 +05:45')",
        "begin",
        "update t set tz = dateadd(day, 1, tz)",
    ]);
    let shown = "select tz::varchar from t";
    s.check(&[(shown, "2024-01-02 00:00:00.000 +0545")]);
    s.run("rollback");
    s.check(&[(shown, "2024-01-01 00:00:00.000 +0545")]);
}

/// Beside a date, another timestamp or a string, each value becomes a `TIMESTAMP_TZ` as
/// a cast makes it. Recorded on Snowflake 10.44 on 2026-12-26: the scale is what
/// `SYSTEM$TYPEOF` said.
#[test]
fn conditionals_make_other_values_a_timestamp_tz() {
    let s = Session::new(&[
        "create table mx (id int, tz timestamp_tz, tz3 timestamp_tz(3), \
         l timestamp_ltz, n timestamp_ntz, d date, s string) as \
         select 1, '2024-07-01 10:00:00.123456789 +09:00'::timestamp_tz, null::timestamp_tz(3), \
         '2024-07-01 02:00:00'::timestamp_ltz, '2024-03-10 02:30:00'::timestamp_ntz, \
         '2024-07-01'::date, '2024-07-01 10:00:00 +02:00' union all \
         select 2, null, '2024-01-01 00:00:00.5 Z'::timestamp_tz(3), \
         '2024-01-01 02:00:00'::timestamp_ltz, '2024-01-01 03:00:00'::timestamp_ntz, \
         '2024-01-01'::date, '2024-01-01 10:00:00'",
    ]);
    let tokyo = "2024-07-01 10:00:00.123456789 +0900";
    let z = "2024-01-01 00:00:00.500000000 Z";
    let mut wrong = String::new();
    for (expr, scale, first, second) in [
        (
            "coalesce(tz, l)",
            9,
            tokyo,
            "2024-01-01 02:00:00.000000000 -0800",
        ),
        (
            "coalesce(tz, n)",
            9,
            tokyo,
            "2024-01-01 03:00:00.000000000 -0800",
        ),
        (
            "coalesce(tz, d)",
            9,
            tokyo,
            "2024-01-01 00:00:00.000000000 -0800",
        ),
        (
            "coalesce(tz, s)",
            9,
            tokyo,
            "2024-01-01 10:00:00.000000000 -0800",
        ),
        (
            "iff(id = 1, l, tz3)",
            9,
            "2024-07-01 02:00:00.000000000 -0700",
            z,
        ),
        // The clock skips 02:30 that day.
        (
            "case when id = 1 then n else tz3 end",
            9,
            "2024-03-10 03:30:00.000000000 -0700",
            z,
        ),
        (
            "iff(id = 1, s, tz3)",
            3,
            "2024-07-01 10:00:00.000000000 +0200",
            z,
        ),
        ("nvl(tz3, l)", 9, "2024-07-01 02:00:00.000000000 -0700", z),
        (
            "greatest(coalesce(tz, tz3), l)",
            9,
            "2024-07-01 02:00:00.000000000 -0700",
            "2024-01-01 02:00:00.000000000 -0800",
        ),
        (
            "least(coalesce(tz, tz3), n)",
            9,
            "2024-03-10 03:30:00.000000000 -0700",
            z,
        ),
        (
            "greatest(coalesce(tz, tz3), d)",
            9,
            "2024-07-01 00:00:00.000000000 -0700",
            "2024-01-01 00:00:00.000000000 -0800",
        ),
        (
            "greatest(coalesce(tz, tz3), s)",
            9,
            "2024-07-01 10:00:00.000000000 +0200",
            "2024-01-01 10:00:00.000000000 -0800",
        ),
        // The value is cut to the scale, which isn't recorded for a string.
        ("nvl2(id, tz3, '2024-01-01'::timestamp_ltz(0))", 3, "-", z),
    ] {
        let ty = s.run(&format!("select {expr} from mx")).columns[0].ty;
        if ty != (SfType::TimestampTz { scale }) {
            writeln!(wrong, "{expr}: {ty}, not {scale}").unwrap();
        }
        let shown = format!(
            "select to_varchar({expr}, 'YYYY-MM-DD HH24:MI:SS.FF9 TZHTZM') from mx order by id"
        );
        let got = s.rows(&shown);
        if got != format!("{first}; {second}") {
            writeln!(wrong, "{expr}: {got}").unwrap();
        }
    }
    assert!(wrong.is_empty(), "{wrong}");
    // A number or a time has no common type with one.
    for expr in ["coalesce(tz, 1)", "iff(true, tz, '10:00:00'::time)"] {
        let sql = format!("select {expr} from mx");
        assert!(s.svc.execute(&s.token, &sql).is_err(), "{expr}");
    }
}

/// `NULLIF` of a `TIMESTAMP_TZ` and a `VARIANT`, or a `DATE` that no timestamp of
/// nanoseconds reaches, compares them as `=` does (#918).
#[test]
fn nullif_compares_as_an_equality_does() {
    let s = Session::new(&[
        "create table n (t timestamp_tz, d date)",
        "insert into n select '2024-01-02 00:00:00 +0000', '9999-12-31'",
    ]);
    s.check(&[
        (
            "select iff(nullif(t, to_variant('2024-01-02 00:00:00 +0000')) is null, 'y', 'n') from n",
            "y",
        ),
        ("select iff(nullif(t, d) is null, 'y', 'n') from n", "n"),
        ("select iff(nullif(d, t) is null, 'y', 'n') from n", "n"),
        (
            "select iff(nullif(t, '9999-12-31'::date) is null, 'y', 'n') from n",
            "n",
        ),
    ]);
}

/// The scale that a `DEFAULT` of a timestamp type may have, as recorded on 2026-12-27
/// (#918): `+` is a table that is made, `-` is `002262`. The columns are those of
/// `COLUMNS`.
#[test]
fn a_default_of_a_timestamp_type_has_a_scale_that_the_column_takes() {
    const COLUMNS: [&str; 6] = [
        "timestamp_ntz(9)",
        "timestamp_ntz(3)",
        "timestamp_ltz(9)",
        "timestamp_ltz(3)",
        "timestamp_tz(9)",
        "timestamp_tz(3)",
    ];
    let s = Session::new(&[]);
    let mut wrong = String::new();
    for (default, expected) in [
        ("'2024-01-02'::timestamp_ntz(3)", "++-+-+"),
        ("'2024-01-02'::timestamp_ltz(3)", "-+++-+"),
        ("'2024-01-02'::timestamp_tz(3)", "++++++"),
        ("'2024-01-02'::timestamp_ntz", "+-+-+-"),
        ("'2024-01-02'::timestamp_ltz", "+-+-+-"),
        ("'2024-01-02'::timestamp_tz", "+++++-"),
        ("current_timestamp()", "+-+-+-"),
        ("current_timestamp(3)", "-+++-+"),
        ("current_timestamp(0)", "--++--"),
        ("sysdate()", "+-+-+-"),
        ("localtimestamp()", "+-+-+-"),
        ("getdate()", "+-+-+-"),
        ("current_date()", "++++++"),
        ("null", "++++++"),
        // Functions that give scale 9 whatever they read.
        ("convert_timezone('UTC', current_timestamp(3))", "+++++-"),
        (
            "convert_timezone('UTC', 'Asia/Tokyo', '2024-01-02'::timestamp_ntz(3))",
            "+-+-+-",
        ),
        ("current_timestamp(3) + interval '1 day'", "+-+-+-"),
        ("current_timestamp(3) + interval '1' day", "+-+-+-"),
        ("current_timestamp(3) - interval '1 hour'", "+-+-+-"),
        ("dateadd(day, 1, current_timestamp(3))", "+-+-+-"),
        ("to_timestamp_ltz(current_timestamp(3))", "+-+-+-"),
        ("to_timestamp_ntz(current_timestamp(3))", "+-+-+-"),
        ("to_timestamp_ntz('2024-01-02')", "+-+-+-"),
        ("date_trunc('day', current_timestamp(3))", "+-+-+-"),
        // These keep the scale.
        (
            "coalesce(current_timestamp(3), current_timestamp(3))",
            "-+++-+",
        ),
        (
            "convert_timezone('UTC', current_timestamp())::timestamp_ntz(3)",
            "++-+-+",
        ),
    ] {
        let got: String = COLUMNS
            .iter()
            .map(|column| {
                let sql =
                    format!("create or replace table d.public.df (x {column} default {default})");
                match s.svc.execute(&s.token, &sql) {
                    Ok(_) => '+',
                    Err(e) if e.error.code == "002262" => '-',
                    Err(e) => panic!("{sql}: {}", e.error),
                }
            })
            .collect();
        if got != expected {
            writeln!(wrong, "{default}: {got}, recorded {expected}").unwrap();
        }
    }
    assert!(wrong.is_empty(), "{wrong}");
}

/// The keys of `ROLLUP`, `CUBE` and `GROUPING SETS` have the scale of the column, as
/// those of an ordinary `GROUP BY` do (#918).
#[test]
fn keys_of_subtotals_keep_their_scale() {
    let s = Session::new(&[
        "create table t (id int, tz timestamp_tz(3))",
        "insert into t values (1, '2024-01-01 00:00:00.5 +01:00')",
    ]);
    for by in [
        "tz",
        "rollup(tz)",
        "cube(tz)",
        "grouping sets ((tz), (id))",
        "rollup(id, tz)",
    ] {
        let sql = format!("select tz, count(*) from t group by {by}");
        let ty = s.run(&sql).columns[0].ty;
        assert_eq!(ty, SfType::TimestampTz { scale: 3 }, "{by}");
    }
}

/// A set operation over a `TIMESTAMP_TZ` and a `TIMESTAMP_LTZ`, `TIMESTAMP_NTZ`, `DATE`
/// or string, as recorded on 2026-12-27 (#918). The result is a `TIMESTAMP_TZ` of the
/// largest scale, unless the first timestamp of the branches is one without an offset.
#[test]
fn set_operations_give_a_timestamp_tz() {
    let s = Session::new(&[
        "create table u (tz timestamp_tz(3), ltz timestamp_ltz(9), ntz timestamp_ntz(6), d date, s varchar(30), bad varchar(5))",
        "insert into u select '2024-01-02 03:04:05.123 +0530', '2024-01-02 03:04:05', '2024-01-02 03:04:05', '2024-01-03', '2024-01-04 05:06:07.5', 'x'",
    ]);
    let tz = "2024-01-02 03:04:05.123 +0530";
    let clock = "2024-01-02 03:04:05.000 -0800";
    let date = "2024-01-03 00:00:00.000 -0800";
    let string = "2024-01-04 05:06:07.500 -0800";
    let of = |column: &str| format!("select {column} c from u");
    let union = |columns: &[&str]| {
        let all: Vec<_> = columns.iter().map(|c| of(c)).collect();
        all.join(" union all ")
    };
    for (query, scale, expected) in [
        (union(&["tz", "ltz"]), 9, vec![clock, tz]),
        (union(&["tz", "ntz"]), 6, vec![clock, tz]),
        (union(&["tz", "d"]), 3, vec![tz, date]),
        (union(&["tz", "s"]), 3, vec![tz, string]),
        (union(&["d", "tz"]), 3, vec![tz, date]),
        (union(&["s", "tz"]), 3, vec![tz, string]),
        (union(&["tz", "d", "ltz"]), 9, vec![clock, tz, date]),
        (union(&["d", "tz", "ltz"]), 9, vec![clock, tz, date]),
        (union(&["s", "d", "tz"]), 3, vec![tz, date, string]),
        (union(&["null", "tz"]), 3, vec![tz, "-"]),
        (union(&["null", "null", "tz"]), 3, vec![tz, "-", "-"]),
        (format!("{} union {}", of("d"), of("tz")), 3, vec![tz, date]),
        (format!("{} intersect {}", of("tz"), of("ltz")), 9, vec![]),
        (format!("{} except {}", of("tz"), of("d")), 3, vec![tz]),
        (format!("{} except {}", of("d"), of("tz")), 3, vec![date]),
        (format!("{} minus {}", of("s"), of("tz")), 3, vec![string]),
        (format!("{} except {}", of("tz"), of("ltz")), 9, vec![tz]),
    ] {
        let sql = format!("select c from ({query})");
        let ty = s.run(&sql).columns[0].ty;
        assert_eq!(ty, SfType::TimestampTz { scale }, "{query}");
        let text = format!("select c::varchar from ({query}) order by 1");
        assert_eq!(s.rows(&text), expected.join("; "), "{query}");
    }
    for (query, got) in [
        (union(&["ltz", "tz"]), "TIMESTAMP_LTZ(9)"),
        (union(&["ntz", "tz"]), "TIMESTAMP_NTZ(6)"),
        (union(&["d", "ltz", "tz"]), "TIMESTAMP_LTZ(9)"),
        (
            format!("{} intersect {}", of("ltz"), of("tz")),
            "TIMESTAMP_LTZ(9)",
        ),
        (
            format!("{} except {}", of("ltz"), of("tz")),
            "TIMESTAMP_LTZ(9)",
        ),
    ] {
        let error = s.svc.execute(&s.token, &query).unwrap_err().error;
        assert_eq!(error.code, "001790", "{query}: {error}");
        let expected = format!("expected TIMESTAMP_TZ(3), got {got}");
        assert!(error.message.ends_with(&expected), "{query}: {error}");
    }
    let query = union(&["tz", "bad"]);
    let error = s.svc.execute(&s.token, &query).unwrap_err().error;
    assert_eq!(error.code, "100035", "{error}");
}

/// Which branches are converted together, each as recorded on 2026-12-27 (#918): those of
/// a `UNION ALL` or a `UNION` chain without parentheses. A set operation further in is
/// computed with its own types first, so `s UNION d` there is a `DATE`.
#[test]
fn only_a_chain_of_one_set_operator_is_converted_as_one() {
    let s = Session::new(&[
        "create table u (tz timestamp_tz(3), tzs timestamp_tz(3), ltz timestamp_ltz(9), d date, s varchar(30), t varchar(30))",
        "insert into u select '2024-01-02 03:04:05.123 +0530', '2024-01-04 05:06:07.500 -0800', '2024-01-02 03:04:05', '2024-01-03', '2024-01-04 05:06:07.5', '2024-01-04 05:06:07.500'",
    ]);
    let tz = "2024-01-02 03:04:05.123 +0530";
    let date = "2024-01-03 00:00:00.000 -0800";
    let string = "2024-01-04 05:06:07.500 -0800";
    let midnight = "2024-01-04 00:00:00.000 -0800";
    // `s` is for `select s c from u`, and so on.
    let written = |query: &str| {
        let words = query.split(' ').map(|word| {
            let column = word.trim_matches(['(', ')']);
            match column {
                "tz" | "tzs" | "ltz" | "d" | "s" | "t" => {
                    word.replace(column, &format!("select {column} c from u"))
                }
                _ => word.to_string(),
            }
        });
        words.collect::<Vec<_>>().join(" ")
    };
    for (query, expected) in [
        ("s union t union all tz", vec![tz, string, string]),
        ("s union all t union all tz", vec![tz, string, string]),
        ("(s union all t) union all tz", vec![tz, string, string]),
        ("s union t union tz", vec![tz, string]),
        ("tz union s union t", vec![tz, string]),
        ("s intersect t union all tz", vec![tz]),
        ("tz union all (s except t)", vec![tz, string]),
        ("d union s union tz", vec![tz, date, string]),
        ("d union all s union all tz", vec![tz, date, string]),
        ("d union all tz union all s", vec![tz, date, string]),
        ("tz union all s union all d", vec![tz, date, string]),
        ("d union all (s union all tz)", vec![tz, date, string]),
        ("s union d union all tz", vec![tz, date, midnight]),
        ("s union all d union tz", vec![tz, date, midnight]),
        ("tz union all (d union all s)", vec![tz, date, midnight]),
        ("tz union (d intersect s)", vec![tz]),
        // `INTERSECT` and `EXCEPT` go two at a time.
        ("s intersect t intersect tzs", vec![]),
        ("tzs intersect s intersect t", vec![string]),
        ("s intersect tzs intersect t", vec![string]),
        ("s except t except tzs", vec![]),
        ("d except s except tzs", vec![date]),
        ("s minus t minus tz", vec![string]),
        // A chain on the left of another operator is one still.
        ("s union all d union all tz minus tzs", vec![tz, date]),
        ("s union all d except tz", vec![date, midnight]),
    ] {
        let text = format!("select c::varchar from ({}) order by 1", written(query));
        assert_eq!(s.rows(&text), expected.join("; "), "{query}");
    }
    for (query, expected) in [
        (
            "select s c from u union all select d c from u union all select tz c from u except select tz from u where false",
            vec![tz, date, string],
        ),
        (
            "select s c from u union select d c from u union select tz c from u except select tz from u where false",
            vec![tz, date, string],
        ),
        (
            "select c from (select s c from u union all select t from u) except select tz from u",
            vec![string],
        ),
        (
            "with a as (select d c from u union all select tz from u), b as (select c from a union select c from a) select c from b union all select d from u",
            vec![tz, date, date],
        ),
    ] {
        let text = format!("select c::varchar from ({query}) order by 1");
        assert_eq!(s.rows(&text), expected.join("; "), "{query}");
    }
    for query in [
        "tz union all (ltz union all tz)",
        "d union ltz union all tz",
    ] {
        let sql = written(query);
        let error = s.svc.execute(&s.token, &sql).unwrap_err().error;
        assert_eq!(error.code, "001790", "{query}: {error}");
    }
    // The digits of every branch of a chain are kept, at the scale of the result.
    for operator in ["union all", "union"] {
        let sql = format!(
            "select to_varchar(c, 'SS.FF6') from (select tz c from u {operator} select '2024-01-04 05:06:07.123456' {operator} select ltz from u) order by 1"
        );
        assert_eq!(
            s.rows(&sql),
            "05.000000; 05.123000; 07.123456",
            "{operator}"
        );
    }
    let sql = "select d, d from u union all select tz, tz from u";
    let rows = s.run(&format!(
        "select a::varchar || ',' || b::varchar from ({sql}) x(a, b) order by 1"
    ));
    assert_eq!(rows.rows.len(), 2);
}

/// A parenthesized `d UNION ALL s` on the left is computed first, which gives midnight
/// for `s`, when the statement is planned with its first branches converted.
#[test]
fn parentheses_on_the_left_are_seen() {
    let s = Session::new(&[
        "create table u (tz timestamp_tz(3), d date, s varchar(30))",
        "insert into u select '2024-01-02 03:04:05.123 +0530', '2024-01-03', '2024-01-04 05:06:07.5'",
    ]);
    let sql = "(select d c from u union all select s from u) union all select tz from u";
    let rows = s.rows(&format!("select c::varchar from ({sql}) order by 1"));
    assert!(rows.ends_with("2024-01-04 00:00:00.000 -0800"), "{rows}");
}

/// What reads a set operation is planned for a `TIMESTAMP_TZ`, also when the first branch
/// is a `DATE` or a string (recorded 2026-12-27, #918).
#[test]
fn what_reads_a_set_operation_is_planned_for_its_type() {
    let s = Session::new(&[
        "create table v (tz timestamp_tz(3), d date, s varchar(30))",
        "insert into v select '2024-01-02 03:04:05.123 +0530', '2024-01-03', '2024-01-04 05:06:07.5'",
        "create view w as select d c from v union all select tz from v",
    ]);
    let tz = "2024-01-02 03:04:05.123 +0530";
    let date = "2024-01-03 00:00:00.000 -0800";
    let string = "2024-01-04 05:06:07.500 -0800";
    let later = "2024-01-03 01:00:00.000 -0800";
    let plus = "2024-01-02 04:04:05.123 +0530";
    for (first, value, plus_one, hours, greatest, least) in [
        ("d", date, later, ["0", "3"], [later, later], [tz, date]),
        (
            "s",
            string,
            "2024-01-04 06:06:07.500 -0800",
            ["3", "5"],
            [later, string],
            [tz, later],
        ),
    ] {
        let union = format!("(select {first} c from v union all select tz from v)");
        let same = [tz, value];
        for (expr, expected) in [
            ("dateadd(hour, 1, c)", [plus, plus_one]),
            ("timestampadd(hour, 1, c)", [plus, plus_one]),
            ("c + interval '1 hour'", [plus, plus_one]),
            ("last_day(c)", ["2024-01-31", "2024-01-31"]),
            ("next_day(c, 'mon')", ["2024-01-08", "2024-01-08"]),
            ("hour(c)", hours),
            ("extract(hour from c)", hours),
            ("coalesce(c, '2024-01-03'::date)", same),
            ("nvl(c, '2024-01-03'::date)", same),
            ("ifnull(c, '2024-01-03'::date)", same),
            ("nvl2(c, c, null)", same),
            ("greatest(c, '2024-01-03 01:00:00')", greatest),
            ("least(c, '2024-01-03 01:00:00')", least),
            ("decode(1, 1, c, '2024-01-03'::date)", same),
            ("case when true then c else '2024-01-03'::date end", same),
            ("cast(c as varchar)", same),
        ] {
            let sql = format!("select ({expr})::varchar from {union} order by 1");
            let mut expected = expected.to_vec();
            expected.sort_unstable();
            assert_eq!(s.rows(&sql), expected.join("; "), "{first}: {expr}");
        }
        let sql = format!("select c from {union}");
        let ty = s.run(&sql).columns[0].ty;
        assert_eq!(ty, SfType::TimestampTz { scale: 3 }, "{first}");
        let sql = format!(
            "with a as {union} select c::varchar from (select c from a union all select c from a) order by 1"
        );
        let twice = [tz, tz, value, value].join("; ");
        // Two set operations: each is told from the other.
        assert_eq!(s.rows(&sql), twice, "{first}");
        let sql = format!(
            "select c::varchar from (select c from {union} union all select {first} from v) order by 1"
        );
        assert_eq!(s.rows(&sql), [tz, value, value].join("; "), "{first}");
    }
    let sql = "select dateadd(hour, 1, c)::varchar from w order by 1";
    assert_eq!(s.rows(sql), [plus, later].join("; "));
    s.run("create table made as select d c from v union all select tz from v");
    let sql = "select c::varchar from made order by 1";
    assert_eq!(s.rows(sql), [tz, date].join("; "));
}

/// Branches that can't be told or converted in the text. Not recorded: the values follow
/// from the recorded rules.
#[test]
fn a_set_operation_that_cannot_be_planned_again_is_not_answered_wrong() {
    let s = Session::new(&[
        "create table v (tz timestamp_tz(3), d date)",
        "insert into v select '2024-01-02 03:04:05.123 +0530', '2024-01-03'",
    ]);
    let tz = "2024-01-02 03:04:05.123 +0530";
    let date = "2024-01-03 00:00:00.000 -0800";
    // A `*` branch is converted whole, with the names that its plan tells.
    let plus = "2024-01-02 04:04:05.123 +0530";
    let later = "2024-01-03 01:00:00.000 -0800";
    for first in [
        "select * from (select d from v) x",
        "select * from (select d as c from v order by c limit 5) x",
        "(select * from (select d from v) x order by 1)",
    ] {
        let sql = format!(
            "select dateadd(hour, 1, c)::varchar from ({first} union all select tz from v) y(c) order by 1"
        );
        assert_eq!(s.rows(&sql), [plus, later].join("; "), "{first}");
    }
    let sql = "select * from (select d as a, d as b from v) x union all select tz, tz from v";
    let names: Vec<_> = s.run(sql).columns.iter().map(|c| c.name.clone()).collect();
    assert_eq!(names, ["A", "B"]);
    // Also where both are named alike.
    let sql = "select * from (select d, d from v) x union all select tz, tz from v";
    let names: Vec<_> = s.run(sql).columns.iter().map(|c| c.name.clone()).collect();
    assert_eq!(names, ["D", "D"]);
    let sql = "values ('2024-01-03') union all select tz::varchar from v";
    assert_eq!(s.run(sql).rows.len(), 2);
    // Two columns that become a `TIMESTAMP_TZ` at different times.
    let sql = "select a::varchar, b::varchar from (select d as a, d as b from v union all select tz, c from v, (select d as c from v union all select tz from v) x) order by 1, 2";
    assert_eq!(
        s.rows(sql),
        [
            format!("{tz} {tz}"),
            format!("{tz} {date}"),
            format!("{date} {date}")
        ]
        .join("; ")
    );
    // The branch of a chain further in is not taken for the one around it.
    let sql = "select t from (select * from (select c::varchar as t, c from (select d as k, d as c from v union all select d, d from v) i) o union all select 'zz', tz from v) order by 1";
    assert_eq!(s.rows(sql), "2024-01-03; 2024-01-03; zz");
}

/// `select * from a union all select * from b` over tables, where the columns that
/// aren't a `TIMESTAMP_TZ` are read, filtered, counted and joined (#918).
#[test]
fn a_union_of_whole_tables_is_computed_with() {
    let s = Session::new(&[
        "create table a (id int, c date)",
        "insert into a values (1, '2024-01-03')",
        "create table b (id int, c timestamp_tz)",
        "insert into b select 2, '2024-01-02 03:04:05.123 +0530'",
        "create view w as select * from a union all select * from b",
    ]);
    let union = "select * from a union all select * from b";
    for (sql, expected) in [
        (format!("select count(*)::varchar from ({union})"), "2"),
        (
            format!("select id::varchar from ({union}) where id = 1"),
            "1",
        ),
        (
            format!("select (id + 1)::varchar from ({union}) order by 1"),
            "2; 3",
        ),
        (
            format!(
                "with u as ({union}) select u.id::varchar from u join a on a.id = u.id order by 1"
            ),
            "1",
        ),
        ("select count(*)::varchar from w".to_string(), "2"),
        (
            "select hour(c)::varchar from w order by 1".to_string(),
            "0; 3",
        ),
        (
            format!("select hour(c)::varchar from ({union}) order by 1"),
            "0; 3",
        ),
    ] {
        assert_eq!(s.rows(&sql), expected, "{sql}");
    }
}

/// A `*` over a join repeats names, which stay as they are (#918).
#[test]
fn a_wrapped_branch_keeps_repeated_names() {
    let s = Session::new(&[
        "create table a (c date)",
        "create table b (c date)",
        "create table z (t timestamp_tz)",
        "insert into a values ('2024-01-03')",
        "insert into b values ('2024-01-03')",
        "insert into z values ('2024-01-02 03:04:05 +0530')",
    ]);
    for sql in [
        "select * from a, b union all select t, t from z",
        "select * from a, b except select t, t from z",
        // A second chain that needs no other type.
        "select * from (select * from a, b except select * from b, a) x, (select c from a union all select t from z) y",
    ] {
        let names: Vec<_> = s.run(sql).columns.iter().map(|c| c.name.clone()).collect();
        assert_eq!(&names[..2], ["C", "C"], "{sql}");
    }
}

/// `||`, `LIKE` and the functions of text read a `TIMESTAMP_TZ` as its text, as
/// recorded on 2026-12-27 (#918).
#[test]
fn functions_of_text_read_a_timestamp_tz_as_text() {
    let s = Session::new(&[
        "create table t (tz timestamp_tz(3), l timestamp_ltz(3))",
        "insert into t select '2024-01-02 03:04:05.123 +0530', '2024-01-02 03:04:05.123 +0530'",
    ]);
    let text = "2024-01-02 03:04:05.123 +0530";
    let with_x = format!("{text}x");
    let both = format!("{text}-2024-01-01 13:34:05.123 -0800");
    for (call, expected) in [
        ("upper(tz)", text),
        ("lower(tz)", text),
        ("tz || 'x'", with_x.as_str()),
        ("concat(tz, 'x')", with_x.as_str()),
        ("concat_ws('-', tz, l)", both.as_str()),
        ("left(tz, 30)", text),
        ("length(tz)::varchar", "29"),
        ("iff(tz like '2024%', 'y', 'n')", "y"),
        ("iff(tz like '%+0530', 'y', 'n')", "y"),
    ] {
        let sql = format!("select {call} from t");
        assert_eq!(s.rows(&sql), expected, "{call}");
    }
}

/// The default of a `TIMESTAMP_TZ` in `LAG` and `LEAD` is one too, as recorded on
/// 2026-12-27 (#918).
#[test]
fn lag_and_lead_give_a_timestamp_tz() {
    let s = Session::new(&[
        "create table t (id int, tz timestamp_tz(3), ltz timestamp_ltz(3), ntz timestamp_ntz(3), d date)",
        "insert into t select column1, column2::timestamp_tz(3), column2::timestamp_ltz(3), column2::timestamp_ntz(3), column2::date from values (1, '2024-01-02 03:04:05.123 +05:30'), (2, '2024-01-02 03:04:05.123 -03:00'), (3, '2024-03-02 00:00:00 +00:00')",
    ]);
    let a = "2024-01-02 03:04:05.123 +0530";
    let b = "2024-01-02 03:04:05.123 -0300";
    for (call, expected) in [
        ("lag(tz, 1, ltz)", ["2024-01-01 13:34:05.123 -0800", a, b]),
        ("lag(tz, 1, ntz)", ["2024-01-02 03:04:05.123 -0800", a, b]),
        ("lag(tz, 1, d)", ["2024-01-02 00:00:00.000 -0800", a, b]),
        (
            "lag(tz, 1, '2024-01-01 00:00:00 +0100')",
            ["2024-01-01 00:00:00.000 +0100", a, b],
        ),
    ] {
        let sql = format!("select {call} over (order by id) x from t");
        let ty = s.run(&sql).columns[0].ty;
        assert_eq!(ty, SfType::TimestampTz { scale: 3 }, "{call}");
        let text = format!(
            "select x::varchar from (select id, {call} over (order by id) x from t) order by id"
        );
        let expected = expected.join("; ").replace("+0000", "Z");
        assert_eq!(s.rows(&text), expected, "{call}");
    }
}

/// `COUNT(DISTINCT a, b)` with a `TIMESTAMP_TZ` counts its instants (recorded 2026-12-27,
/// #918).
#[test]
fn distinct_tuples_count_instants() {
    let s = Session::new(&[
        "create table c (g int, id int, tz timestamp_tz, v varchar)",
        "insert into c select column1, column2, column3::timestamp_tz, column4 from values (1,1,'2024-01-02 03:00:00 +0100','a'), (1,1,'2024-01-02 02:00:00 +0000','a'), (1,1,'2024-01-02 03:00:00 +0000','a'), (1,2,'2024-01-02 02:00:00 +0000','b'), (2,null,'2024-01-02 02:00:00 +0000','c'), (2,3,null,'c')",
    ]);
    s.check(&[
        ("select count(distinct id, tz) from c", "3"),
        ("select count(distinct tz, tz) from c", "2"),
        ("select count(distinct v, tz) from c", "4"),
        ("select count(distinct id, tz) from c where false", "0"),
        (
            "select g, count(distinct id, tz), count(*) from c group by g order by g",
            "1 3 4; 2 0 2",
        ),
    ]);
}

/// `MEDIAN` of a date or a timestamp is `001010` (recorded 2026-12-27, #918).
#[test]
fn a_median_of_a_time_is_refused() {
    let s = Session::new(&[
        "create table m (tz timestamp_tz(3), ntz timestamp_ntz(6), ltz timestamp_ltz, d date)",
    ]);
    for (column, ty) in [
        ("tz", "TIMESTAMP_TZ(3)"),
        ("ntz", "TIMESTAMP_NTZ(6)"),
        ("ltz", "TIMESTAMP_LTZ(9)"),
        ("d", "DATE"),
    ] {
        for call in ["median({})", "median({}) over ()"] {
            let sql = format!("select {} from m", call.replace("{}", column));
            let error = s.svc.execute(&s.token, &sql).unwrap_err().error;
            assert_eq!(error.code, "001010", "{sql}: {error}");
            let expected = format!("incompatible types: [{ty}] and [NUMBER(9,0)]");
            assert!(error.message.ends_with(&expected), "{sql}: {error}");
        }
    }
}

/// A cast that the zone changes beside it doesn't hide from the engine that the other
/// one can't fail.
#[test]
fn a_lateral_finds_its_rows_beside_a_cast_that_the_zone_changes() {
    let s = Session::new(&[
        "create table t (id int, d date, ts timestamp_ntz, tl timestamp_ltz)",
        "insert into t select 1, '2024-01-02', '2024-01-02 03:04:05', '2024-01-02 03:04:05'",
    ]);
    s.check(&[(
        "select t.tl::date || ' ' || z.i from t, lateral (select distinct u.id i from t u \
         where u.ts::date is not distinct from t.d and u.id = t.id) z",
        "2024-01-02 1",
    )]);
}
