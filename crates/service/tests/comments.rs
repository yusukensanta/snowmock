//! Tools put a comment before or after every statement (dbt sends
//! `/* {"app": "dbt"} */` with each). Statements that are recognised by their
//! text have to be the same with it. Snowflake takes comments at all these
//! places (recorded 2026-12-26).

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, QueryOutcome, RequestedContext, Service};

fn session() -> (Service, String) {
    let clock = VirtualClock::starting_at(Timestamp::from_micros(1_798_200_000_000_000));
    let svc = Service::new(Arc::new(clock));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let token = svc
        .login(&credentials, &RequestedContext::default())
        .unwrap()
        .session_token;
    for sql in [
        "create database d",
        "create role r",
        "create table t (id int)",
        "create view v as select 1 as a",
        "create stage s",
        "create sequence seq",
        "create warehouse w",
        "set x = 1",
    ] {
        svc.execute(&token, sql).unwrap();
    }
    (svc, token)
}

/// `sql` with the comment `c` in the place of each blank between two words.
fn between(sql: &str, c: &str) -> String {
    sql.replace(' ', &format!(" {c} "))
}

#[test]
fn comments_around_a_statement_change_nothing() {
    let dbt = r#"/* {"app": "dbt", "node_id": "seed.shop.orders"} */"#;
    for sql in [
        "begin",
        "begin transaction",
        "begin work",
        "begin name t1",
        "start transaction",
        "commit",
        "commit work",
        "rollback",
        "rollback work",
        "set y = 5",
        "unset x",
        "show variables",
        "alter session set timezone = 'UTC'",
        "alter session unset timezone",
        "show parameters",
        "use schema public",
        "use database d",
        "use role r",
        "use warehouse w",
        "use secondary roles all",
        "show tables",
        "show terse tables",
        "show objects in schema public",
        "show views",
        "show schemas",
        "show databases",
        "show columns in table t",
        "show primary keys",
        "show sequences",
        "show warehouses",
        "show grants on table t",
        "describe table t",
        "desc table t",
        "describe view v",
        "list @s",
        "ls @s",
        "remove @s",
        "put file:///tmp/a.csv @s",
        "copy into t from @s",
        "copy into @s/out from t",
        "grant select on table t to role r",
        "revoke select on table t from role r",
        "create sequence seq2",
        "create or replace view v as select 1 as a",
        "alter sequence seq set increment 2",
        "drop sequence seq",
        "drop view v",
        "alter table t rename to t2",
        "truncate table t",
        "insert into t values (1)",
        "update t set id = 2",
        "delete from t",
        "merge into t using (select 1 id) s on t.id = s.id when matched then delete",
        "select 1",
        "select * from t",
    ] {
        let path = ["put", "copy", "list", "ls", "remove"];
        let mut forms = vec![
            format!("{dbt} {sql}"),
            format!("{sql}\n{dbt}"),
            format!("{sql} {dbt};"),
            format!("-- one\n// two\n/* a */ {dbt}\n{sql} -- end"),
            format!("/*/ x */{sql} /**/"),
        ];
        // A path can hold what looks like a comment.
        if !path.iter().any(|word| sql.starts_with(word)) {
            forms.push(between(sql, "/* b */"));
            forms.push(between(sql, "-- c\n"));
        }
        let run = |sql: &str| {
            let (svc, token) = session();
            let done = svc.execute_with_binds(&token, sql, &BTreeMap::new());
            done.map_err(|e| (e.error.code, e.error.message))
        };
        let shape = |out: &QueryOutcome| {
            let columns: Vec<String> = out.columns.iter().map(|c| c.name.clone()).collect();
            (out.kind, columns, out.rows.len(), out.transfer.is_some())
        };
        let plain = run(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        for form in forms {
            match run(&form) {
                Ok(out) => assert_eq!(shape(&out), shape(&plain), "{form}"),
                Err(e) => panic!("{form}: {e:?}"),
            }
        }
    }
}

#[allow(clippy::expect_used)]
fn refusal(sql: &str) -> (String, String, String) {
    let (svc, token) = session();
    let error = svc.execute(&token, sql).map(|_| ()).expect_err(sql).error;
    (error.code, error.sqlstate, error.message)
}

/// Recorded on Snowflake, 2026-12-26: nothing runs, and the position is that
/// of the end of the text.
#[test]
fn an_unclosed_comment_is_an_error() {
    for (sql, line, position) in [
        ("remove @s /* oops", 1, 17),
        ("list @s /* oops", 1, 15),
        ("put file:///tmp/a.csv @s /* oops", 1, 32),
        ("copy into t from @s /* oops", 1, 27),
        ("copy into @s/out from t /* oops", 1, 31),
        ("begin /* oops", 1, 13),
        ("select 1; /* oops", 1, 17),
        ("select 1 /*/", 1, 12),
        ("create view w as select 1 as a /* é", 1, 35),
        ("select 1\n  /* oops\nmore\n", 4, 0),
    ] {
        let expected = format!(
            "SQL compilation error:\nparse error line {line} at position {position} near '<EOF>'."
        );
        assert_eq!(
            refusal(sql),
            ("001003".into(), "42000".into(), expected),
            "{sql}"
        );
    }
}

/// `#` starts no comment on Snowflake (recorded 2026-12-26).
#[test]
fn a_hash_is_a_syntax_error() {
    for (sql, line, position, found) in [
        ("begin # x", 1, 6, "# "),
        ("select 1 # x", 1, 9, "# "),
        ("select 1 as a#b", 1, 13, "#b"),
        ("select 1,\n  2 #", 2, 4, "#"),
        ("select 1 #\nx", 1, 9, "#\n"),
        ("list @s # x", 1, 8, "# "),
        ("remove @s #x", 1, 10, "#x"),
    ] {
        let expected = format!(
            "SQL compilation error:\nsyntax error line {line} at position {position} unexpected '{found}'."
        );
        assert_eq!(
            refusal(sql),
            ("001003".into(), "42000".into(), expected),
            "{sql}"
        );
    }
}

#[test]
fn a_hash_or_a_comment_opener_in_a_name_a_string_or_a_path_is_taken() {
    let (svc, token) = session();
    for sql in [
        "select '# /* \\' # /*'",
        "select $$ # /* $$",
        "select 1 as \"a#/*\"",
        "select 1 -- # /*",
        "select 1 // # /*",
        "select /* # /* */ 1",
        "list @s/a#b",
        "list @s/x/*y",
        "list @\"D\".public.s/a#b",
        "remove @s/a#b;",
        "create function f() returns int language python runtime_version = '3.11' handler = 'f' as $$\n# comment /*\ndef f():\n    return 1\n$$",
    ] {
        if let Err(e) = svc.execute(&token, sql) {
            assert!(
                e.error.code != "001003",
                "{sql}: {} {}",
                e.error.code,
                e.error.message
            );
        }
    }
    for sql in [
        "put file:///tmp/a#1/*.csv @s",
        "get @s/a#b file:///tmp/o#/*",
    ] {
        if let Err(e) = svc.execute(&token, sql) {
            assert!(e.error.code != "001003", "{sql}: {}", e.error.message);
        }
    }
}

/// A stage path keeps quotes, brackets and commas, and a `file://` path has no
/// escapes: what follows one is still checked, and what is inside one is not.
#[test]
fn the_check_splits_paths_as_the_stage_statements_do() {
    for sql in [
        "remove @s/a' /* oops",
        "remove @s/a\"b /* oops",
        "put 'file://C:\\temp\\' @s /* oops",
        "get @s 'file://C:\\temp\\' /* oops",
        "put file://1'@s/my dir' /* oops",
        "copy into t from @s/o'brien.csv /* oops",
    ] {
        let (code, _, message) = refusal(sql);
        assert_eq!(code, "001003", "{sql}: {message}");
        assert!(message.contains("parse error"), "{sql}: {message}");
    }
    let (svc, token) = session();
    for sql in [
        "get @s 'file://C:\\temp\\' pattern='.*#.*'",
        "put file://1'@s/my dir#1' overwrite=true",
        "put file://1'@\"D\".public.\"S\"/dir#' overwrite=true",
        "copy into t from @s/o'brien.csv file_format=(type=csv field_delimiter='#')",
        "list @s/a(1#2",
        "remove @s/report(#1",
        "list @s/a,b/*c",
        "select $1 from @s(pattern => '.*#.*')",
        "select $1 from @s/a (pattern => '/*')",
        "copy into t from (select $1 from @s (pattern=>'#'))",
    ] {
        if let Err(e) = svc.execute(&token, sql) {
            assert!(e.error.code != "001003", "{sql}: {}", e.error.message);
        }
    }
}
