//! A `WITH` query's name means that query only where it can be read; elsewhere
//! it is the table of the name (#769, recorded 2026-12-26).

use crate::pivot_tests::{check, session, table};

#[test]
fn a_name_is_a_table_outside_its_with_query() {
    let s = session(&[
        "create table n (i int)",
        "insert into n values (10), (11), (12)",
        "create view v as with n as (select 1 i) select * from n",
        "create view w as with n as (select * from d.s.n) select * from n",
    ]);
    for (sql, row) in [
        (
            "select (with n as (select 1 i) select max(i) from n), (select count(*) from n)",
            "1 3",
        ),
        (
            "select (select count(*) from n), (with n as (select 1 i) select max(i) from n)",
            "3 1",
        ),
        (
            "select count(*) from (with n as (select 1 i) select * from n) a, n",
            "3",
        ),
        (
            "with a as (with n as (select 1 i) select * from n) select count(*) from n",
            "3",
        ),
        (
            "with a as (select * from n), n as (select 1 i) select count(*) from a",
            "3",
        ),
        (
            "with v as (select 2 i) select (select count(*) from v), (select count(*) from n)",
            "1 3",
        ),
        (
            "select (select count(*) from v), (select count(*) from w)",
            "1 3",
        ),
        ("select count(*) from v, n", "3"),
    ] {
        assert_eq!(table(&s, sql).1, [row], "{sql}");
    }
    check(&s, "select * from w order by 1", "I", &["10", "11", "12"]);
}
