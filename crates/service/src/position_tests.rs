//! `LIMIT`, `OFFSET`, `FETCH` and the positions of `LAG`, `LEAD` and `NTH_VALUE`
//! take no computed number, compared with a real Snowflake account (#1487,
//! recorded 2026-12-30).

use crate::pivot_tests::{check, errors, session, table};

const COMPUTED: [&str; 6] = [
    "1+1",
    "greatest(1,2)",
    "cast(2 as int)",
    "2::number(38,0)",
    "coalesce(2,1)",
    "case when true then 2 end",
];

#[test]
fn a_computed_count_or_position_is_refused() {
    let s = session(&[
        "create table t (a int)",
        "insert into t values (1), (2), (3)",
    ]);
    for computed in COMPUTED {
        for clause in [
            format!("limit {computed}"),
            format!("limit 9 offset {computed}"),
            format!("fetch first {computed} rows only"),
        ] {
            let sql = format!("select a from t order by a {clause}");
            errors(&s, &[(&sql, "001003", "42000", "")]);
        }
        for call in [
            format!("lag(a, {computed})"),
            format!("lead(a, {computed})"),
            format!("nth_value(a, {computed})"),
        ] {
            let sql = format!("select {call} over (order by a) from t");
            errors(&s, &[(&sql, "001015", "22023", "'")]);
        }
    }
    for sql in [
        "select a from t order by a limit (2)",
        "select * from (select a from t limit 1+1)",
        "select lag(a, +1) over (order by a) from t",
    ] {
        let code = if sql.contains("lag") {
            "001015"
        } else {
            "001003"
        };
        let state = if sql.contains("lag") {
            "22023"
        } else {
            "42000"
        };
        errors(&s, &[(sql, code, state, "'")]);
    }
}

#[test]
fn a_written_count_or_position_still_runs() {
    let s = session(&[
        "create table t (a int)",
        "insert into t values (1), (2), (3)",
        "set v = 2",
    ]);
    for count in ["2", "2.0", "$v"] {
        check(
            &s,
            &format!("select a from t order by a limit {count}"),
            "A",
            &["1", "2"],
        );
    }
    for count in ["null", "''", "$$$$"] {
        check(
            &s,
            &format!("select a from t order by a limit {count}"),
            "A",
            &["1", "2", "3"],
        );
    }
    check(
        &s,
        "select a from t order by a fetch first 1 rows only",
        "A",
        &["1"],
    );
    for position in ["1", "1.0", "(1)", "((1))"] {
        check(
            &s,
            &format!("select lag(a, {position}) over (order by a) x from t order by a"),
            "X",
            &["-", "1", "2"],
        );
    }
    for sql in [
        "select lag(a, -1) over (order by a) from t",
        "select lead(a, - 1) over (order by a) from t",
        "select nth_value(a, '2') over (order by a) from t",
        "select nth_value(a, $v) over (order by a) from t",
        "select lag(a, $v) over (order by a) from t",
    ] {
        table(&s, sql);
    }
    check(
        &s,
        "execute immediate $$declare r resultset; n int default 2; begin r := (select a from t order by a limit :n); return table(r); end$$",
        "A",
        &["1", "2"],
    );
}

/// A view made up to v0.23.0 can have one, and is read as before: `NULLIF` too,
/// whose integers become a `NUMBER` everywhere else (#1550).
#[test]
fn a_view_with_a_computed_count_or_position_is_still_read() {
    let s = session(&[
        "create table t (a int)",
        "insert into t values (1), (2), (3)",
    ]);
    for (query, rows) in [
        ("select a from t order by a limit nullif(2, 0)", ["1", "2"]),
        (
            "select a from t order by a limit nullif(2, 100)",
            ["1", "2"],
        ),
        (
            "select a from t order by a limit 9 offset nullif(1, 0)",
            ["2", "3"],
        ),
        (
            "select a from t order by a limit greatest(nullif(2, 0), 1)",
            ["1", "2"],
        ),
        (
            "select a from (select a, lag(a, nullif(1, 100)) over (order by a) b, \
             lead(a, nullif(1, 0)) over (order by a) c, \
             nth_value(a, nullif(2, 0)) over (order by a) d from t) where b = a - 1 and d = 2",
            ["2", "3"],
        ),
    ] {
        table(&s, &format!("create or replace view v as {query}"));
        check(&s, "select a from v order by a", "A", &rows);
    }
}
