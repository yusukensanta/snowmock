//! A body of `BEGIN … END` without `$$` keeps its `;` inside a block of
//! Snowflake Scripting. The forms were run on Snowflake (recorded 2026-12-27).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

fn session() -> (Service, String) {
    let clock = Arc::new(VirtualClock::starting_at(Timestamp::from_micros(0)));
    let svc = Service::new(clock);
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    run(&svc, &token, "create database d");
    run(&svc, &token, "use schema d.public");
    (svc, token)
}

fn run(svc: &Service, token: &str, sql: &str) -> Vec<Vec<Value>> {
    svc.execute(token, sql)
        .unwrap_or_else(|e| panic!("{sql}: {}", e.error))
        .rows
}

fn one(svc: &Service, token: &str, sql: &str) -> Value {
    run(svc, token, sql)[0][0].clone()
}

fn number(n: i128) -> Value {
    Value::Number {
        unscaled: n,
        scale: 0,
    }
}

#[test]
fn a_block_keeps_an_unquoted_body_whole() {
    let (svc, token) = session();
    let block = "execute immediate $$
begin
  create procedure p() returns int language sql as begin return 1; end;
  create procedure q(a int) returns int language sql as
  declare
    x int default 1;
  begin
    if (a = 1) then x := case when x = 1 then 2 else 3 end; end if;
    case (x) when 2 then x := 5; end case;
    begin x := x + :a; end;
    return x;
  exception
    when other then return 0;
  end;
  create task t as begin select 1; select 2; end;
  create task u as select 1;
  alter task u modify as begin select 3; end;
  return 'after';
end;
$$";
    assert_eq!(one(&svc, &token, block), Value::text("after"));
    assert_eq!(one(&svc, &token, "call p()"), number(1));
    assert_eq!(one(&svc, &token, "call q(1)"), number(6));
    let ddl = one(&svc, &token, "select get_ddl('task', 'd.public.t')");
    assert!(
        matches!(&ddl, Value::Text(text) if text.ends_with("as begin select 1; select 2; end;")),
        "{ddl:?}"
    );
    let ddl = one(&svc, &token, "select get_ddl('task', 'd.public.u')");
    assert!(
        matches!(&ddl, Value::Text(text) if text.ends_with("as begin select 3; end;")),
        "{ddl:?}"
    );
}

#[test]
fn a_statement_behind_a_task_block_is_refused() {
    let (svc, token) = session();
    for sql in [
        "create task t as begin select 1; end; select 2",
        "create or replace task t as begin select 1; end; select 2",
        // Also behind a block with a statement that snowmock can't read.
        "create task t as begin await all; end; select 2",
    ] {
        let error = svc.execute(&token, sql).unwrap_err().error;
        assert_eq!(error.code, "000008", "{sql}: {error}");
    }
}

/// Each of these ran before the splitter learned where a block ends.
#[test]
fn what_looks_like_an_opener_or_an_end_is_read_as_it_is_meant() {
    let (svc, token) = session();
    for body in [
        "begin create task x as begin select 1; end; return 1; end",
        "begin alter task x modify as begin select 2; end; return 1; end",
        "declare name text; begin name := 'x'; return 1; end",
        "begin begin work := 1; end; return 1; end",
        "begin for i in 1 to case when true then 1 else 2 end loop null; end loop; return 1; end",
        "begin select v:case, v:end from t; return 1; end",
        "begin with q as procedure() returns int language sql as begin return 1; end call q(); return 1; end",
    ] {
        let create = format!("create or replace procedure p() returns int language sql as {body}");
        run(&svc, &token, &create);
        let block = format!("execute immediate $$ begin {create}; return 'after'; end $$");
        assert_eq!(one(&svc, &token, &block), Value::text("after"), "{body}");
    }
}

#[test]
fn a_block_that_is_wrong_is_still_refused() {
    let (svc, token) = session();
    for sql in [
        "create procedure p() returns int language sql as begin return 1; end garbage more",
        "create procedure p() returns int language sql as begin return 1; end select 2",
        "create task t as begin await all; end select 2",
        "create task t as begin select 1; begin select 2; end;",
        "create task t as begin select 1; select 2 end",
    ] {
        let error = svc.execute(&token, sql).unwrap_err().error;
        assert_eq!(error.code, "001003", "{sql}: {error}");
        // A block that doesn't end is named as such.
        if !sql.ends_with('2') {
            assert!(!error.message.contains("found: task"), "{sql}: {error}");
        }
    }
}
