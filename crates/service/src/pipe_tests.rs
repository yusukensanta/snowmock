//! The pipe operator `->>` in blocks and `EXECUTE IMMEDIATE`, compared with
//! answers recorded from a real Snowflake account (#1439, recorded 2026-12-30).

use crate::pivot_tests::{Session, check, message, session, table};

fn two() -> Session {
    session(&["create table t (a int)", "insert into t values (1), (3)"])
}

#[test]
fn a_text_and_a_block_chain_statements() {
    let s = two();
    check(
        &s,
        "execute immediate 'select 1 a ->> select a + 1 b from $1'",
        "B",
        &["2"],
    );
    for block in [
        "declare r resultset; begin r := (select a from t ->> select sum(a) s from $1); return table(r); end",
        "declare r resultset default (select a from t ->> select sum(a) s from $1); begin return table(r); end",
        "declare r resultset; begin r := (execute immediate 'select a from t ->> select sum(a) s from $1'); return table(r); end",
    ] {
        check(&s, &format!("execute immediate $${block}$$"), "S", &["4"]);
    }
    for (block, value) in [
        (
            "declare v int; begin select a from t ->> select sum(a) into :v from $1; return v; end",
            "4",
        ),
        (
            "begin create table p (a int); select 1 ->> insert into p select * from $1; return sqlrowcount; end",
            "1",
        ),
        (
            "begin show tables ->> select count(*) > 0 from $1; return 1; end",
            "1",
        ),
    ] {
        check(
            &s,
            &format!("execute immediate $${block}$$"),
            "anonymous block",
            &[value],
        );
    }
}

#[test]
fn what_a_chain_in_a_block_cannot_do_is_said() {
    let s = two();
    for (sql, part) in [
        (
            "execute immediate $$begin select 1 ->> commit; return 1; end$$",
            "a transaction's statement with the pipe operator in a block",
        ),
        (
            "execute immediate $$begin select 1 ->> selec 2; return 1; end$$",
            "syntax error",
        ),
    ] {
        let why = message(&s, sql);
        assert!(why.contains(part), "{sql}: {why}");
    }
    table(
        &s,
        "create procedure p() returns int language sql execute as owner as 'begin select 1 ->> use schema public; return 1; end'",
    );
    let why = message(&s, "call p()");
    assert!(why.contains("Unsupported statement type 'USE'"), "{why}");
}

/// A text that chains itself would nest until the stack is gone.
#[test]
fn a_text_that_chains_itself_ends() {
    let s = two();
    table(&s, "set v = 'select 1 ->> execute immediate $v'");
    for sql in [
        "execute immediate $v",
        "execute immediate $$begin execute immediate $v; return 1; end$$",
    ] {
        let why = message(&s, sql);
        assert!(why.contains("the pipe operator"), "{sql}: {why}");
    }
}

#[test]
fn a_chain_in_a_block_gets_round_no_check() {
    let s = two();
    for (name, chain) in [
        (
            "nested",
            "select 1 ->> execute immediate ''''use schema public''''",
        ),
        ("begins", "begin ->> use schema public"),
    ] {
        table(
            &s,
            &format!(
                "create procedure {name}() returns int language sql execute as owner as 'begin execute immediate ''{chain}''; return 1; end'"
            ),
        );
        let why = message(&s, &format!("call {name}()"));
        assert!(
            why.contains("pipe operator") || why.contains("Unsupported statement type"),
            "{name}: {why}"
        );
    }
    for block in [
        "begin execute immediate 'begin ->> insert into t values (5)'; return 1; end",
        "begin execute immediate 'select 1 ->> execute immediate ''begin'''; return 1; end",
    ] {
        let why = message(&s, &format!("execute immediate $${block}$$"));
        assert!(why.contains("pipe operator"), "{block}: {why}");
    }
}

/// Snowflake takes no variable and no bind of `USING` anywhere in a chain.
#[test]
fn a_chain_takes_no_variable_of_the_block() {
    let s = two();
    for (block, name) in [
        (
            "declare v int default 1; begin select :v ->> select * from $1; return 1; end",
            "'V'",
        ),
        (
            "declare v int default 1; begin select 1 ->> select :v from $1; return 1; end",
            "'V'",
        ),
        (
            "declare v int default 1; begin show tables ->> select :v from $1; return 1; end",
            "'V'",
        ),
        (
            "declare v int default 1; begin execute immediate 'select ? ->> select * from $1' using (v); return 1; end",
            "'1'",
        ),
    ] {
        let why = message(&s, &format!("execute immediate $${block}$$"));
        assert!(
            why.contains("invalid identifier") && why.contains(name),
            "{block}: {why}"
        );
    }
}
