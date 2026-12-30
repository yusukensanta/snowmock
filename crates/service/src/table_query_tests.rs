//! `TABLE <name>` as a query, compared with answers recorded from a real
//! Snowflake account (#1464, recorded 2026-12-30).

use crate::pivot_tests::{Session, check, errors, session, table};

fn two() -> Session {
    session(&[
        "create table t (a int, b varchar(5))",
        "insert into t values (1, 'x'), (3, null)",
    ])
}

#[test]
fn a_table_query_answers_as_the_select_of_all_columns() {
    let s = two();
    for sql in [
        "create view w as table t",
        "create table c as table t",
        "insert into c table t",
        "create table d (a int, b varchar(5))",
        "insert into d (a, b) table t",
        "insert overwrite into d table w",
    ] {
        table(&s, sql);
    }
    let both = ["1 x", "3 -"];
    for sql in [
        "table t",
        "table w",
        "table d",
        "table identifier('t')",
        "(table t) order by a",
        "select * from (table t) order by 1",
        "with c as (table t) select * from c order by 1",
        "with c as (select 1) table t order by a",
        "table t ->> select * from $1",
    ] {
        check(&s, sql, "A|B", &both);
    }
    check(&s, "table t order by a desc limit 1", "A|B", &["3 -"]);
    check(&s, "table t minus select 1, 'x'", "A|B", &["3 -"]);
    check(
        &s,
        "select a from t union all select a from (table t) order by 1",
        "A",
        &["1", "1", "3", "3"],
    );
    check(&s, "select count(*) n from c", "N", &["4"]);
    check(&s, "select exists (table t) e", "E", &["true"]);
}

#[test]
fn what_snowflake_refuses_behind_the_name_stays_refused() {
    let s = two();
    for sql in [
        "table t where a = 1",
        "table t x",
        "table t sample (1 rows)",
        "table t, t",
        "table",
    ] {
        errors(&s, &[(sql, "001003", "42000", "")]);
    }
    errors(
        &s,
        &[(
            "table nope",
            "002003",
            "42S02",
            "does not exist or not authorized.",
        )],
    );
}

#[test]
fn blocks_and_stored_text() {
    let s = two();
    table(&s, "create view w as table t");
    check(
        &s,
        "select get_ddl('view', 'w') d",
        "D",
        &["create or replace view W(\n\tA,\n\tB\n) as table t;"],
    );
    for sql in [
        "execute immediate $$ declare r resultset default (table t); begin return table(r); end $$",
        "execute immediate $$ declare r resultset; begin r := (table t order by a); return table(r); end $$",
    ] {
        check(&s, sql, "A|B", &["1 x", "3 -"]);
    }
    check(
        &s,
        "execute immediate $$ begin table t; return 1; end $$",
        "anonymous block",
        &["1"],
    );
    check(&s, "execute immediate 'table t'", "A|B", &["1 x", "3 -"]);
    check(
        &s,
        "execute immediate $$ declare c cursor for table t; begin open c; return table(resultset_from_cursor(c)); end $$",
        "A|B",
        &["1 x", "3 -"],
    );
    table(&s, "set (p, q) = (table t order by a limit 1)");
    check(&s, "select $p, $q", "$P|$Q", &["1 x"]);
}
