//! `NTH_VALUE … FROM FIRST` and `FROM LAST`, compared with answers recorded from
//! a real Snowflake account (#1461, recorded 2026-12-30).

use crate::pivot_tests::{Session, check, errors, session};

fn four() -> Session {
    session(&[
        "create table t (a int)",
        "insert into t values (1), (null), (3), (5)",
    ])
}

fn column(s: &Session, item: &str, rows: &[&str]) {
    check(s, &format!("select {item} v from t order by a"), "V", rows);
}

#[test]
fn from_first_is_the_function_without_it() {
    let s = four();
    for item in [
        "nth_value(a, 2) from first over (order by a)",
        "nth_value(a, 2) FROM FIRST respect nulls over (order by a)",
        "nth_value(a, 2) from first ignore nulls over (order by a)",
    ] {
        column(&s, item, &["3", "3", "3", "3"]);
    }
    column(
        &s,
        "nth_value(a, '1') from first over (order by a desc)",
        &["-", "-", "-", "-"],
    );
}

#[test]
fn from_last_counts_from_the_end_of_the_partition() {
    let s = four();
    for (item, value) in [
        ("nth_value(a, 2) from last over (order by a)", "5"),
        (
            "nth_value(a, '2') from last respect nulls over (order by a)",
            "5",
        ),
        (
            "nth_value(a, 2) from last ignore nulls over (order by a)",
            "3",
        ),
        (
            "nth_value(a, 1) from last over (order by a nulls first)",
            "5",
        ),
        (
            "nth_value(a, 1) from last over (order by a desc rows between unbounded preceding and unbounded following)",
            "1",
        ),
        (
            "nth_value(a, 2) from last over (order by a range between unbounded preceding and unbounded following)",
            "5",
        ),
        ("nth_value(a, 9) from last over (order by a)", "-"),
    ] {
        column(&s, item, &[value; 4]);
    }
    column(
        &s,
        "nth_value(a, 2) from last ignore nulls over (partition by a is null order by a)",
        &["3", "3", "3", "-"],
    );
    check(
        &s,
        "select nth_value(a, 1) from  last over (order by a) from t where a = 1",
        "NTH_VALUE(A, 1) FROM  LAST OVER (ORDER BY A)",
        &["1"],
    );
}

#[test]
fn from_first_and_last_leave_the_rest_of_the_query_alone() {
    let s = four();
    for from in ["first", "last"] {
        check(
            &s,
            &format!("select nth_value(1, 1) from {from} over (order by 1) v qualify true"),
            "V",
            &["1"],
        );
    }
    for sql in [
        "delete from t where nth_value(a, 1) from last over (order by a) = 1",
        "select nth_value(a, 1) from last over (order by a) as x from t where x = 1",
    ] {
        let message = crate::pivot_tests::message(&s, sql);
        assert!(
            message.contains("NTH_VALUE") || message.contains("nth_value"),
            "{message}"
        );
        assert!(!message.contains("snowmock:"), "{message}");
    }
}

#[test]
fn what_snowflake_refuses_is_refused() {
    let s = four();
    errors(
        &s,
        &[
            (
                "select nth_value(a, 0) from last over (order by a) from t",
                "001046",
                "22023",
                "cannot be zero.",
            ),
            (
                "select nth_value(a, -1) from last over (order by a) from t",
                "100050",
                "22023",
                "must be a positive integer.",
            ),
            (
                "select nth_value(a, 1) from last over (order by a rows between 1 preceding and current row) from t",
                "002312",
                "0A000",
                "Unsupported function modifier 'window order'",
            ),
            (
                "select nth_value(a, 1) from last over (order by a range between unbounded preceding and current row) from t",
                "002312",
                "0A000",
                "Unsupported function modifier 'window order'",
            ),
            (
                "select first_value(a) from last over (order by a) from t",
                "001003",
                "42000",
                "",
            ),
            (
                "select nth_value(a, 1) ignore nulls from last over (order by a) from t",
                "001003",
                "42000",
                "",
            ),
        ],
    );
}
