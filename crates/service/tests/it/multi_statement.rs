//! Requests of several statements, `MULTI_STATEMENT_COUNT` (#1366).

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{
    Credentials, QueryError, QueryOutcome, RequestedContext, Service, StatementKind,
};

fn session() -> (Service, String) {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("many".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for sql in ["create database d", "create table t (a int)"] {
        svc.execute(&token, sql).unwrap();
    }
    (svc, token)
}

/// Runs `sql` as a request with this `MULTI_STATEMENT_COUNT`.
fn send(
    (svc, token): &(Service, String),
    count: &str,
    sql: &str,
) -> Result<QueryOutcome, QueryError> {
    let parameters = [("MULTI_STATEMENT_COUNT".to_string(), count.to_string())];
    svc.execute_request(token, sql, &BTreeMap::new(), None, false, &parameters)
}

fn code(session: &(Service, String), count: &str, sql: &str) -> String {
    send(session, count, sql).unwrap_err().error.code
}

fn rows((svc, token): &(Service, String)) -> Vec<Vec<Value>> {
    svc.execute(token, "select a from t order by a")
        .unwrap()
        .rows
}

fn numbers(values: &[i128]) -> Vec<Vec<Value>> {
    let number = |&unscaled| vec![Value::Number { unscaled, scale: 0 }];
    values.iter().map(number).collect()
}

#[test]
fn each_statement_runs_and_keeps_its_result() {
    let session = session();
    let sql = "select 1 as a; select 'x;' as b /* ; */;\n-- the end;\n";
    let out = send(&session, "2", sql).unwrap();
    assert_eq!(out.kind, StatementKind::Multi);
    assert_eq!(out.columns[0].name, "multiple statement execution");
    let status = "Multiple statements executed successfully.";
    assert_eq!(out.rows, [[Value::text(status)]]);
    assert_eq!(out.statements.len(), 2);
    let (svc, token) = &session;
    let second = &out.statements[1].0;
    let scan = format!("select * from table(result_scan('{second}'))");
    let rows = send(&session, "1", &scan).unwrap().rows;
    assert_eq!(rows, [[Value::text("x;")]]);
    let last = svc.execute(token, "select last_query_id(-3)").unwrap();
    assert_eq!(last.rows, [[Value::text(out.statements[0].0.as_str())]]);
}

#[test]
fn bodies_of_blocks_are_not_cut() {
    let session = session();
    let sql = "begin insert into t values (1); return 1; end;
        execute immediate $$ begin insert into t values (2); end $$;
        begin; insert into t values (3); commit;
        create procedure p() returns int language sql as begin insert into t values (4); return 1; end;
        call p()";
    let out = send(&session, "0", sql).unwrap();
    assert_eq!(out.statements.len(), 7);
    assert_eq!(rows(&session), numbers(&[1, 2, 3, 4]));
}

#[test]
fn a_failing_statement_ends_the_request_and_the_earlier_ones_stay() {
    let session = session();
    let sql = "insert into t values (1); select * from nope; insert into t values (2)";
    assert_eq!(code(&session, "0", sql), "002003");
    assert_eq!(rows(&session), numbers(&[1]));
}

#[test]
fn a_transaction_is_only_what_the_statements_say() {
    let session = session();
    send(&session, "0", "begin; insert into t values (1); rollback").unwrap();
    send(&session, "0", "insert into t values (2); rollback").unwrap();
    assert_eq!(rows(&session), numbers(&[2]));
}

#[test]
fn another_count_than_asked_for_is_000008() {
    let session = session();
    for (count, sql) in [
        ("2", "select 1"),
        ("3", "select 1; select 2"),
        ("2", "insert into t values (1); select 1; select 2"),
        ("1", "select 1; select 2"),
    ] {
        assert_eq!(code(&session, count, sql), "000008", "{count}: {sql}");
    }
    assert_eq!(rows(&session), numbers(&[]));
    // Any number takes one too, which runs as a statement does.
    for sql in ["select 1", "select 1;", "select ';'; -- a comment"] {
        let out = send(&session, "0", sql).unwrap();
        assert_eq!(out.kind, StatementKind::Select, "{sql}");
        assert!(out.statements.is_empty(), "{sql}");
    }
}

#[test]
fn a_count_of_the_session_does_not_refuse_a_lone_statement() {
    let (svc, token) = session();
    svc.execute(&token, "alter session set multi_statement_count = 2")
        .unwrap();
    svc.execute(&token, "insert into t values (1)").unwrap();
    let out = svc.execute(&token, "select 1; select 2").unwrap();
    assert_eq!(out.statements.len(), 2);
    let err = svc
        .execute(&token, "select 1; select 2; select 3")
        .unwrap_err();
    assert_eq!(err.error.code, "000008");
    svc.execute(&token, "alter session set multi_statement_count = 1")
        .unwrap();
}
