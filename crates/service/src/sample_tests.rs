//! `SAMPLE` compared with recordings from a real Snowflake account (#655,
//! recorded 2026-12-26). The rows differ there; the counts are the same.

use crate::pivot_tests::{Session, check, errors, session, table};

fn thousand() -> Session {
    session(&[
        "create table n (i int)",
        "insert into n select seq4() from table(generator(rowcount => 1000))",
        "create view nv as select * from n",
    ])
}

fn count(s: &Session, from: &str) -> u64 {
    let rows = table(s, &format!("select count(*) from {from}")).1;
    rows[0].parse().unwrap()
}

#[test]
fn sample_keeps_the_recorded_counts() {
    let s = thousand();
    for (from, want) in [
        ("n sample (0)", 0),
        ("n sample (100)", 1000),
        ("n tablesample bernoulli (100.0)", 1000),
        ("n tablesample row (100) seed (1)", 1000),
        ("n sample system (100)", 1000),
        ("n sample (0 rows)", 0),
        ("n sample (7 rows)", 7),
        ("n sample (5000 rows)", 1000),
        ("n sample (1000000 rows)", 1000),
        ("n sample (1.5 rows)", 1),
        ("n sample (.5 rows)", 0),
        ("n as x sample (100)", 1000),
        ("n x sample (3 rows)", 3),
        ("(select * from n) sample (100)", 1000),
        ("(select * from n) sample (3 rows)", 3),
        ("(values (1), (2)) sample (100)", 2),
        ("nv sample (100)", 1000),
        ("nv sample (5 rows)", 5),
        ("n a join n b sample (100) on a.i = b.i", 1000),
        ("n a join n b sample (0) on a.i = b.i", 0),
        ("n sample (10 rows), (select 1) x", 10),
    ] {
        assert_eq!(count(&s, from), want, "{from}");
    }
    // Around half: 25 standard deviations on each side.
    let half = count(&s, "n sample (50.5)");
    assert!((100..900).contains(&half), "{half}");
    let few = count(&s, "n sample block (10) seed (1)");
    assert!(few < 400, "{few}");
}

#[test]
fn a_sample_is_a_table_in_the_query_around_it() {
    let s = thousand();
    check(
        &s,
        "select * from n sample (100) where i < 3 order by i",
        "I",
        &["0", "1", "2"],
    );
    check(
        &s,
        "select n.i, x.* from n sample (100), (select 1 y) x where n.i = 0",
        "I|Y",
        &["0 1"],
    );
    check(
        &s,
        "with c as (select * from n) select count(*) from c sample (100)",
        "COUNT(*)",
        &["1000"],
    );
    let sum = |s: &Session| table(s, "select sum(i) from n sample (10) seed (5)").1;
    assert_eq!(sum(&s), sum(&s));
}

/// The full name of a sampled table still names its columns (recorded
/// 2026-12-27, #767), where it is the only table of the query.
#[test]
fn a_sampled_table_keeps_its_full_name() {
    let s = session(&[
        "create database fn",
        "create schema fn.s",
        "create schema fn.w",
        "create table fn.s.n (i int)",
        "insert into fn.s.n values (0), (1), (2), (3)",
        "create table fn.w.n (i int)",
        "insert into fn.w.n values (2), (10)",
        "create table fn.w.p (i int, k varchar, v int)",
    ]);
    for sql in [
        "select fn.s.n.i from fn.s.n sample (100) where fn.s.n.i < 3 order by 1",
        "select s.n.i from fn.s.n sample (100) where S.N.I < 3 order by fn.s.n.i",
        "select fn.s.n.* from fn.s.n sample (100) where n.i < 3 order by fn.s.n.i",
    ] {
        check(&s, sql, "I", &["0", "1", "2"]);
    }
    // With another table, the short name could mean that one, so these stay
    // refused: the first would else read `fn.w.n`, or the pivot's `i`.
    let cases = [
        "select * from fn.w.n where exists \
         (select 1 from (select 1 y from fn.w.n where fn.s.n.i = 10) z, fn.s.n sample (100))",
        "select fn.s.n.i from fn.s.n sample (100) where exists \
         (select 1 from fn.w.p pivot (sum(v) for k in ('a')) as n where fn.s.n.i = 10)",
        "select 1 from fn.s.n sample (100) \
         where exists (select 1 from fn.w.n where fn.w.n.i = fn.s.n.i + 10)",
        // An alias hides the name.
        "select fn.s.n.i from fn.s.n x sample (100)",
    ];
    errors(&s, &cases.map(|sql| (sql, "000904", "42000", "'FN.S.N.I'")));
}

/// `TABLE(...)` is sampled like a table (recorded 2026-12-27, #767).
#[test]
fn a_table_function_is_sampled() {
    let s = thousand();
    let split = "table(split_to_table('a b c', ' '))";
    let flat = "TABLE(FLATTEN(input => array_construct(1, 2, 3, 4)))";
    for (from, want) in [
        (format!("{split} sample (100)"), 3),
        (format!("{split} sample (0)"), 0),
        (format!("{split} as f tablesample row (100)"), 3),
        (format!("{flat} f sample (2 rows)"), 2),
        (format!("{flat} /* ( */ sample (0 rows)"), 0),
        (format!("n, {flat} f sample (1 rows) where n.i < 2"), 2),
        (
            format!("n join {split} f(a, b, c) sample (100) on n.i = b"),
            3,
        ),
    ] {
        assert_eq!(count(&s, &from), want, "{from}");
    }
    // Without a size, `sample` is a name, and `FLATTEN` still reads the table
    // beside it.
    table(&s, "create table w (w varchar, sample int)");
    table(&s, "insert into w values ('a b', 1)");
    for from in [
        "w, table(flatten(split(w.w, ' '))) as sample",
        "w, table(flatten(split(w.w, ' '))) where sample = 1",
        "w, table(flatten(split(w.w, ' '))) as sample(a, b, c, d, e, g)",
    ] {
        assert_eq!(count(&s, from), 2, "{from}");
    }
    table(
        &s,
        &format!("delete from n using {split} f sample (100) where n.i = f.index"),
    );
    assert_eq!(count(&s, "n"), 997);
    check(
        &s,
        &format!("select f.value from {flat} f sample (100) where f.value < 3 order by 1"),
        "VALUE",
        &["1", "2"],
    );
    errors(
        &s,
        &[(
            "select * from table(split_to_table('a', ' ')) sample (101)",
            "001817",
            "42601",
            "sample percentage. Must be between 0 and 100.",
        )],
    );
}

/// Recorded on 2026-12-30 (#767): the rows of a `GENERATOR` can be counted and
/// numbered when sampled, and still have no column.
#[test]
fn a_generator_is_sampled() {
    let s = thousand();
    let ten = "table(generator(rowcount => 10))";
    for (from, want) in [
        (format!("{ten} sample (3 rows)"), 3),
        (format!("{ten} sample (100)"), 10),
        (format!("{ten} g sample row (0)"), 0),
    ] {
        assert_eq!(count(&s, &from), want, "{from}");
    }
    check(
        &s,
        "select seq4() i from table(generator(rowcount => 3)) sample (100) order by 1",
        "I",
        &["0", "1", "2"],
    );
    for sql in [
        "select * from table(generator(rowcount => 3)) sample (100)",
        "select count(*) from (select * from table(generator(rowcount => 3))) sample (100)",
        "select count(*) from (select all * from table(generator(rowcount => 3))) sample (100)",
    ] {
        errors(&s, &[(sql, "001080", "42601", "SELECT with no columns")]);
    }
    // A subquery of one with columns of its own is no such thing.
    let own = "(select all seq4() x from table(generator(rowcount => 3))) sample (100)";
    check(
        &s,
        &format!("select * from {own} order by 1"),
        "X",
        &["0", "1", "2"],
    );
}

#[test]
fn every_statement_samples_its_source() {
    let s = thousand();
    let run = |sql: &str| {
        let got = table(&s, sql);
        got.1.join(",")
    };
    run("create table o (i int)");
    assert_eq!(run("insert into o select i from n sample (0)"), "0");
    assert_eq!(run("insert into o select i from n sample (4 rows)"), "4");
    run("create table c as select * from n sample (6 rows)");
    assert_eq!(run("select count(*) from c"), "6");
    run("set x = (select count(*) from n sample (0))");
    assert_eq!(run("select $x"), "0");
    assert_eq!(
        run("delete from o where i in (select i from n sample (0))"),
        "0"
    );
    assert_eq!(
        run("delete from o using n sample (0) where o.i = n.i"),
        "0 0".split(' ').next().unwrap()
    );
    assert_eq!(
        run("update o set i = 0 from n sample (0) where o.i = n.i"),
        "0 0"
    );
    assert_eq!(
        run(
            "merge into o using (select * from n sample (0)) x on o.i = x.i \
             when not matched then insert values (x.i)"
        ),
        "0"
    );
    assert_eq!(
        run(
            "merge into o using n sample (0) on o.i = n.i when not matched then insert values (n.i)"
        ),
        "0"
    );
    assert_eq!(run("select (select count(*) from n sample (0))"), "0");
    assert_eq!(
        run("select 1 where exists (select 1 from n sample (0))"),
        ""
    );
    assert_eq!(
        run("select i from n where i = 1 union all select i from n sample (0)"),
        "1"
    );
    run("create view vs as select * from n sample (2 rows)");
    assert_eq!(run("select count(*) from vs"), "2");
}

#[test]
fn sample_fails_as_on_snowflake() {
    let s = thousand();
    let percent = "sample percentage. Must be between 0 and 100.";
    let size = "size of fixed sample. Must be between 0 and 1,000,000.";
    let seed = "seed. Must be between 0 and 2,147,483,647.";
    let views = "SAMPLE clause on views only supports row wise sampling without seed.";
    let cases = [
        ("n sample (101)", "001817", "42601", percent),
        ("n sample (100.0000001)", "001817", "42601", percent),
        ("n sample system (101)", "001817", "42601", percent),
        ("n sample (1000001 rows)", "001817", "42601", size),
        ("n sample (10) seed (2147483648)", "001817", "42601", seed),
        ("n sample (-1)", "001003", "42000", "'."),
        ("n sample (-1 rows)", "001003", "42000", "'."),
        ("n sample (null)", "001003", "42000", "'."),
        ("n sample ('10')", "001003", "42000", "'."),
        ("n sample (10 + 1)", "001003", "42000", "'."),
        ("n sample (10) seed (-1)", "001003", "42000", ""),
        ("n sample 100", "001003", "42000", "'."),
        ("n sample (100 percent)", "001003", "42000", "'."),
        ("n sample (100) x", "001003", "42000", ""),
        (
            "n sample (10) seed (1.5)",
            "001007",
            "22023",
            "for parameter 'seed'",
        ),
        (
            "n sample system (10 rows)",
            "002325",
            "42601",
            "using block sampling method.",
        ),
        (
            "n sample system (5 rows) seed (1)",
            "002325",
            "42601",
            "using block sampling method.",
        ),
        (
            "n sample (10 rows) seed (1)",
            "002325",
            "42601",
            "setting a seed.",
        ),
        (
            "(select * from n) sample (100) seed (1)",
            "002089",
            "42601",
            views,
        ),
        (
            "(select * from n) sample system (100)",
            "002089",
            "42601",
            views,
        ),
        ("nv sample system (100)", "002089", "42601", views),
        ("nv sample (100) seed (1)", "002089", "42601", views),
    ];
    let sql: Vec<String> = cases
        .iter()
        .map(|(from, ..)| format!("select * from {from}"))
        .collect();
    let cases: Vec<_> = sql
        .iter()
        .zip(cases)
        .map(|(sql, (_, code, state, end))| (sql.as_str(), code, state, end))
        .collect();
    errors(&s, &cases);
}

#[test]
fn a_merge_that_reads_its_source_twice_takes_no_sample() {
    let s = thousand();
    table(&s, "create table h as select i from n where i < 500");
    errors(
        &s,
        &[(
            "merge into h using (select * from n sample (10 rows)) x \
             on h.i = x.i and exists (select 1) \
             when matched then update set i = h.i \
             when not matched then insert values (x.i)",
            "SNOWMOCK-0001",
            "0A000",
            "is not supported by snowmock yet",
        )],
    );
}

/// Snowflake samples a `WITH` query once: both places have the same ten rows
/// (recorded 2026-12-26). The engine would choose others in each.
#[test]
fn a_sample_in_a_with_query_is_read_once() {
    let s = thousand();
    let twice = "with c as (select i from n sample (10 rows)) \
                 select count(*) from c a full join c b on a.i = b.i";
    check(&s, twice, "COUNT(*)", &["10"]);
    let once = "with c as (select i from n sample (10 rows)) select count(*) k from c";
    check(&s, once, "K", &["10"]);
    let seeded = "with c as (select i from n sample (10) seed (7)) \
                  select count(a.i) = count(b.i) and count(*) = count(a.i) k \
                  from c a full join c b on a.i = b.i";
    check(&s, seeded, "K", &["true"]);
}
