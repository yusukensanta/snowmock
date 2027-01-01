//! Snowflake has no `ALTER STREAM … RENAME TO`, and no other action of an `ALTER STREAM`
//! than `SET` and `UNSET` (#1654, recorded 2027-01-01).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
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
