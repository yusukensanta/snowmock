//! Snowflake has no `ALTER STREAM … RENAME TO`, and no other action of an `ALTER STREAM`
//! than `SET` and `UNSET` (#1654, recorded 2027-01-01).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

/// A service with a table `d.public.t` and its stream `s`, and what a statement answers.
fn stream() -> impl Fn(&str) -> Result<(), (String, String)> {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("streams".into()),
    };
    let context = RequestedContext {
        database: Some("D".into()),
        schema: Some("PUBLIC".into()),
        ..RequestedContext::default()
    };
    let token = svc.login(&credentials, &context).unwrap().session_token;
    for sql in [
        "create database d",
        "create table t (a int)",
        "create stream s on table t",
    ] {
        svc.execute(&token, sql).unwrap();
    }
    move |sql| match svc.execute(&token, sql) {
        Ok(_) => Ok(()),
        Err(e) => Err((e.error.code, e.error.message)),
    }
}

/// `001003` with a line for the type and one for what comes behind it.
fn syntax(line: usize, at: usize, ty: &str, next: &str) -> Result<(), (String, String)> {
    let behind = at + ty.len() + 1;
    Err((
        "001003".into(),
        format!(
            "SQL compilation error:\nsyntax error line {line} at position {at} unexpected '{ty}'.\n\
             syntax error line {line} at position {behind} unexpected '{next}'."
        ),
    ))
}

#[test]
fn snowflake_renames_no_stream() {
    let run = stream();
    for (sql, next) in [
        ("alter stream s rename to s2", "s"),
        ("alter stream s rename to s2;", "s"),
        ("alter stream nosuch rename to x", "nosuch"),
        ("alter stream if exists nosuch rename to x", "if"),
        ("alter stream d.public.s rename to d.public.s2", "d"),
        ("alter stream s rename", "s"),
        ("alter stream s suspend", "s"),
        ("alter stream s", "s"),
    ] {
        assert_eq!(run(sql), syntax(1, 6, "stream", next), "{sql}");
    }
    assert_eq!(
        run("Alter\n  Stream \"Lower Name\" Rename To x"),
        syntax(2, 2, "Stream", "\"Lower Name\"")
    );
    assert_eq!(
        run("execute immediate 'alter stream s rename to s2'"),
        syntax(1, 6, "stream", "s")
    );
    // The stream has its name still.
    assert_eq!(run("describe stream s"), Ok(()));
}

#[test]
fn a_block_with_one_fails_before_anything_in_it_runs() {
    let run = stream();
    let block = "execute immediate $$\nbegin\n  insert into t values (1);\n  alter stream s rename to s2;\n  return 'ok';\nend\n$$";
    let error = run(block).unwrap_err();
    assert_eq!(error, syntax(4, 8, "stream", "s").unwrap_err());
    assert_eq!(run("describe stream s"), Ok(()));
    // Also behind something on its line, in a branch that isn't taken.
    let block = "execute immediate $$ begin if (false) then alter stream s resume; end if; end $$";
    assert_eq!(run(block), syntax(1, 29, "stream", "s"));
}

#[test]
fn set_and_unset_still_run() {
    let run = stream();
    for sql in [
        "alter stream s set comment = 'c'",
        "alter stream if exists s set comment = 'c'",
        "alter stream if exists nosuch set comment = 'c'",
        "alter stream s unset comment",
        "alter stream d.public.s set comment = 'rename to'",
        "create tag g",
        "alter stream s set tag g = 'v'",
        "alter stream s unset tag g",
    ] {
        assert_eq!(run(sql), Ok(()), "{sql}");
    }
}

fn refused(code: &str, detail: &str) -> Result<(), (String, String)> {
    Err((code.into(), format!("SQL compilation error:\n{detail}")))
}

/// A stream has its comment to set and unset (recorded 2027-01-01).
#[test]
fn set_and_unset_take_the_comment() {
    let run = stream();
    for sql in [
        "alter stream s set comment = 'x'",
        "alter stream s set comment = 'x';",
        "alter stream s set comment = null",
        "alter stream s set comment = abc",
        "alter stream s set comment = \"Abc\"",
        "alter stream s set comment = $$d$$",
        "alter stream s unset comment",
        "alter stream s unset Comment;",
        "alter stream s set data_retention_time_in_days = 1",
        "alter stream s unset data_retention_time_in_days",
        "alter stream if exists nosuch set comment = 'x'",
        "execute immediate $$ begin alter stream s set comment = 'b'; return 'ok'; end $$",
    ] {
        assert_eq!(run(sql), Ok(()), "{sql}");
    }
}

#[test]
fn a_stream_has_no_other_property() {
    let run = stream();
    for (clauses, key) in [
        ("set append_only = false", "append_only"),
        ("set insert_only = true", "insert_only"),
        ("set Show_Initial_Rows = true", "Show_Initial_Rows"),
        ("set comment = 'x' garbage = 1", "garbage"),
        ("set zzz = 1, aaa = 2", "aaa"),
        ("set garbage = (1)", "garbage"),
        ("set garbage = 1 comment = 5", "garbage"),
        ("set \"COMMENT\" = 'x'", "\"COMMENT\""),
        ("set comment = 'x', append_only = true", "append_only"),
        ("unset nosuch", "nosuch"),
        ("unset comment, tag", "tag"),
        ("unset zzz, aaa", "aaa"),
        ("unset \"COMMENT\"", "\"COMMENT\""),
    ] {
        let want = refused("001420", &format!("invalid property '{key}' for 'STREAM'"));
        // Before the stream is looked for.
        for name in ["s", "nosuch", "if exists nosuch"] {
            assert_eq!(
                run(&format!("alter stream {name} {clauses}")),
                want,
                "{clauses}"
            );
        }
    }
}

#[test]
fn a_property_written_twice_and_a_comment_that_is_no_text() {
    let run = stream();
    for clauses in [
        "set comment = 'a' comment = 'b'",
        "set comment = 5 comment = 'a'",
        "set comment = 'a' comment = 'b' garbage = 1",
        "unset comment, comment",
    ] {
        let want = refused("001424", "duplicate property 'comment';");
        assert_eq!(run(&format!("alter stream s {clauses}")), want, "{clauses}");
    }
    for (value, shown) in [
        ("5", "5"),
        ("1.5", "1.5"),
        ("-1", "-1"),
        ("(1)", "1"),
        ("true", "true"),
        ("false", "false"),
    ] {
        let want = refused(
            "001008",
            &format!("invalid value [{shown}] for parameter 'comment'"),
        );
        for name in ["s", "nosuch"] {
            let sql = format!("alter stream {name} set comment = {value}");
            assert_eq!(run(&sql), want, "{sql}");
        }
    }
}

#[test]
fn what_is_no_list_of_properties() {
    let run = stream();
    for clauses in [
        "set",
        "set rubbish",
        "set garbage = 1 rubbish",
        "set comment",
        "set comment =",
        "set comment = 'x',",
        "set comment = 'x', , comment = 'y'",
        "set comment = 'x' = 1",
        "unset",
        "unset comment,",
        "unset comment comment",
        "unset garbage = 1",
    ] {
        assert_eq!(
            run(&format!("alter stream s {clauses}")),
            syntax(1, 6, "stream", "s"),
            "{clauses}"
        );
    }
}

#[test]
fn a_parameter_behind_a_comment_that_is_no_text_changes_nothing() {
    let run = stream();
    let got = run("alter stream s set comment = 5, data_retention_time_in_days = 1");
    let want = refused("001008", "invalid value [5] for parameter 'comment'");
    assert_eq!(got, want);
}

/// A comment of several parts is kept as written.
#[test]
fn a_comment_of_several_parts() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("streams".into()),
    };
    let token = (svc.login(&credentials, &RequestedContext::default()))
        .unwrap()
        .session_token;
    let run = |sql: &str| svc.execute(&token, sql).unwrap();
    for sql in [
        "create database d",
        "use schema d.public",
        "create table t (a int)",
        "create stream s on table t",
    ] {
        run(sql);
    }
    for (value, shown) in [
        ("abc.def", "abc.def"),
        ("a.b.c", "a.b.c"),
        ("\"a\".\"b\"", "\"a\".\"b\""),
        ("x'41'", "x'41'"),
        ("abc", "ABC"),
    ] {
        run(&format!("alter stream s set comment = {value}"));
        let rows = run("show streams ->> select \"comment\" from $1").rows;
        assert_eq!(rows[0][0], Value::Text(shown.into()), "{value}");
    }
}
