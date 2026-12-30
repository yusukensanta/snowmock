//! `DIRECTED JOIN`, compared with answers recorded from a real Snowflake
//! account (#1462, recorded 2026-12-30).

use crate::pivot_tests::{check, errors, session};

#[test]
fn a_directed_join_answers_as_the_join() {
    let s = session(&["create table t (a int)", "insert into t values (1), (3)"]);
    for (join, rows) in [
        ("inner directed join t u on t.a = u.a", "2"),
        ("left directed join t u on t.a = u.a", "2"),
        ("LEFT OUTER DIRECTED JOIN t u on t.a = u.a", "2"),
        ("right directed join t u on t.a = u.a", "2"),
        ("full outer directed join t u using (a)", "2"),
        ("cross directed join t u", "4"),
        ("natural left outer directed join t u", "2"),
        ("natural inner directed join t u", "2"),
        // An alias of this name.
        ("directed join t u on directed.a = u.a", "2"),
    ] {
        let left = if join.starts_with("directed") {
            "t"
        } else {
            "t t"
        };
        check(
            &s,
            &format!("select count(*) n from {left} {join}"),
            "N",
            &[rows],
        );
    }
    check(
        &s,
        "select (select count(*) from t x inner directed join t y on x.a = y.a) from t where a = 1",
        "(SELECT COUNT(*) FROM T X INNER DIRECTED JOIN T Y ON X.A = Y.A)",
        &["2"],
    );
}

#[test]
fn a_directed_join_without_a_join_type_stays_a_syntax_error() {
    let s = session(&["create table t (a int)"]);
    for join in [
        "t t directed join t u on t.a = u.a",
        "t t natural directed join t u",
        "t t asof directed join t u match_condition (t.a >= u.a)",
        "t t directed left join t u on t.a = u.a",
        "t t left directed outer join t u on t.a = u.a",
    ] {
        errors(
            &s,
            &[(&format!("select 1 from {join}"), "001003", "42000", "")],
        );
    }
}
