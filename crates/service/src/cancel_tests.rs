//! A cancelled statement has changed nothing, and one that had changed something ends as
//! if nobody had asked (#1068).
#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;

use snowmock_catalog::{MemoryStore, MetadataStore, ObjectKey, SqliteStore, StreamRows};
use snowmock_core::{Timestamp, Value, VirtualClock};

use crate::{Credentials, QueryError, QueryOutcome, RequestedContext, Service};

fn service() -> Service {
    Service::new(Arc::new(clock()))
}

fn clock() -> VirtualClock {
    VirtualClock::starting_at(Timestamp::from_micros(1_000_000))
}

fn login(service: &Service) -> String {
    let user = Credentials {
        account: Some("acme".into()),
        user: Some("alice".into()),
    };
    let login = service.login(&user, &RequestedContext::default());
    login.unwrap().session_token
}

fn run(service: &Service, token: &str, sql: &str) -> QueryOutcome {
    service
        .execute(token, sql)
        .unwrap_or_else(|e| panic!("{sql}: {}", e.error))
}

/// Everything that the statements of these tests can change.
fn state(service: &Service, token: &str) -> Vec<String> {
    let rows = |sql: &str| format!("{:?}", run(service, token, sql).rows);
    vec![
        rows("select a from t order by a"),
        rows("select table_name from information_schema.tables order by 1"),
    ]
}

/// Runs `sql` as a request that is cancelled just before its first change, or just after.
fn cancelled(
    service: &Service,
    token: &str,
    sql: &str,
    after: bool,
) -> Result<QueryOutcome, QueryError> {
    let admitted = service.admit(token, None).unwrap();
    admitted.cancel.cancel_at_commit(after);
    service.execute_admitted(&admitted, token, sql, &BTreeMap::new(), None, false, &[])
}

const WRITES: &[&str] = &[
    "insert into t values (2)",
    "insert overwrite into t values (2)",
    "update t set a = a + 10",
    "delete from t",
    "truncate table t",
    "merge into t using (select 1 as a) s on t.a = s.a \
     when matched then update set a = 5 when not matched then insert values (6)",
    "create table u as select a from t",
    "create or replace table t as select 9 as a",
    "create or replace table t (a int)",
    "copy into t from @s",
    "insert all into t into t select a from t",
];

fn prepared() -> (Service, String) {
    let service = service();
    let token = login(&service);
    for sql in [
        "create database d",
        "create table t (a int)",
        "insert into t values (1)",
        "create stage s",
        "copy into @s from (select 7)",
    ] {
        run(&service, &token, sql);
    }
    (service, token)
}

#[test]
fn a_statement_that_is_cancelled_before_its_first_change_leaves_nothing() {
    for &sql in WRITES {
        for transaction in [false, true] {
            let (service, token) = prepared();
            if transaction {
                run(&service, &token, "begin");
                run(&service, &token, "insert into t values (3)");
            }
            let before = state(&service, &token);
            let id = run(&service, &token, "select current_transaction()").rows;
            let failed = cancelled(&service, &token, sql, false).unwrap_err();
            assert_eq!(
                (failed.error.code.as_str(), failed.error.sqlstate.as_str()),
                ("000604", "57014"),
                "{sql}"
            );
            assert_eq!(state(&service, &token), before, "{sql}");
            // Also for DDL, which would have committed the transaction.
            let now = run(&service, &token, "select current_transaction()").rows;
            assert_eq!(now, id, "{sql}");
            assert_eq!(service.running_requests(), 0);
        }
    }
}

#[test]
fn a_cancel_after_the_first_change_comes_too_late() {
    for &sql in WRITES {
        let (service, token) = prepared();
        let (other, other_token) = prepared();
        run(&other, &other_token, sql);
        cancelled(&service, &token, sql, true).unwrap_or_else(|e| panic!("{sql}: {}", e.error));
        assert_eq!(
            state(&service, &token),
            state(&other, &other_token),
            "{sql}"
        );
    }
}

#[test]
fn an_evaluation_that_would_not_end_stops() {
    let service = service();
    let token = login(&service);
    let endless = "select sum(x.s + y.s) \
                   from (select seq8() s from table(generator(rowcount => 1000000))) x \
                   cross join (select seq8() s from table(generator(rowcount => 1000000))) y";
    let admitted = service.admit(&token, Some("r1")).unwrap();
    std::thread::scope(|scope| {
        let statement = scope.spawn(|| {
            service.execute_admitted(
                &admitted,
                &token,
                endless,
                &BTreeMap::new(),
                None,
                false,
                &[],
            )
        });
        assert!(service.abort_request(&token, "r1").unwrap());
        let failed = statement.join().unwrap().unwrap_err();
        assert_eq!(failed.error.code, "000604");
    });
    run(&service, &token, "select 1");
}

#[test]
fn only_what_runs_can_be_cancelled_and_nothing_is_kept() {
    let service = service();
    let token = login(&service);
    for _ in 0..100 {
        run(&service, &token, "select 1");
        service.execute(&token, "nonsense").unwrap_err();
    }
    assert_eq!(service.running_requests(), 0);
    assert!(!service.abort_request(&token, "r1").unwrap());
    assert!(!service.abort_query(&token, "unknown").unwrap());
    let admitted = service.admit(&token, Some("r1")).unwrap();
    let id = admitted.query_id.clone();
    assert!(service.abort_query(&token, &id).unwrap());
    let ran = service.execute_admitted(
        &admitted,
        &token,
        "select 1",
        &BTreeMap::new(),
        None,
        false,
        &[],
    );
    assert_eq!(ran.unwrap_err().query_id, Some(id));
    drop(admitted);
    assert!(!service.abort_request(&token, "r1").unwrap());
    assert_eq!(service.running_requests(), 0);
}

#[test]
fn a_block_keeps_what_ran_before_the_cancel() {
    let (service, token) = prepared();
    let block = "begin insert into t values (2); insert into t values (3); return 'done'; end";
    let failed = cancelled(&service, &token, block, true).unwrap_err();
    assert_eq!(failed.error.code, "000604");
    let rows = run(&service, &token, "select count(*) from t").rows;
    assert_eq!(rows, run(&service, &token, "select 2::number(18,0)").rows);
}

#[test]
fn a_block_that_would_not_end_stops() {
    let endless = "(select sum(x.s + y.s) \
                    from (select seq8() s from table(generator(rowcount => 1000000))) x \
                    cross join (select seq8() s from table(generator(rowcount => 1000000))) y)";
    for block in [
        "declare i int default 0; begin loop i := 0; end loop; end".to_string(),
        format!("begin let x int := {endless}; return x; end"),
        format!("begin return {endless}; end"),
    ] {
        stops(&block);
    }
}

fn stops(block: &str) {
    let service = service();
    let token = login(&service);
    let admitted = service.admit(&token, Some("r1")).unwrap();
    std::thread::scope(|scope| {
        let statement = scope.spawn(|| {
            service.execute_admitted(&admitted, &token, block, &BTreeMap::new(), None, false, &[])
        });
        assert!(service.abort_request(&token, "r1").unwrap());
        assert_eq!(statement.join().unwrap().unwrap_err().error.code, "000604");
    });
}

/// The one value of `sql`.
fn value(service: &Service, token: &str, sql: &str) -> Value {
    run(service, token, sql).rows.remove(0).remove(0)
}

fn text(value: &str) -> Value {
    Value::Text(value.to_string())
}

#[test]
fn the_cancel_functions_answer_as_recorded() {
    let service = service();
    let token = login(&service);
    let not_running = "Identified SQL statement is not currently executing.";
    for (argument, answer) in [
        ("'00000000-0000-0000-0000-000000000000'", text(not_running)),
        ("'abc'", text("invalid UUID")),
        ("''", text("invalid UUID")),
        ("null", Value::Null),
    ] {
        let sql = format!("select system$cancel_query({argument})");
        assert_eq!(value(&service, &token, &sql), answer, "{sql}");
    }
    for (argument, answer) in [
        ("1", "0 cancelled."),
        ("999", "invalid session id"),
        ("null", "invalid session identifier"),
    ] {
        let sql = format!("select system$cancel_all_queries({argument})");
        assert_eq!(value(&service, &token, &sql), text(answer), "{sql}");
    }
}

#[test]
fn another_session_cancels_a_statement_and_those_that_wait() {
    let service = service();
    let token = login(&service);
    let other = login(&service);
    // As another client of the same session: one that runs, and one behind it.
    let running = service.admit(&token, None).unwrap();
    let waiting = service.admit(&token, None).unwrap();
    let sql = format!("select system$cancel_query('{}')", running.query_id);
    let answer = format!("query [{}] terminated.", running.query_id);
    assert_eq!(value(&service, &other, &sql), text(&answer));
    assert!(running.cancel.stopped());
    assert!(!waiting.cancel.stopped());
    let session = value(&service, &token, "select current_session()");
    let Value::Text(session) = session else {
        panic!("{session:?}");
    };
    let sql = format!("set answer = system$cancel_all_queries({session})");
    run(&service, &other, &sql);
    assert_eq!(
        value(&service, &other, "select $answer"),
        text("2 cancelled.")
    );
    assert!(waiting.cancel.stopped());
}

#[test]
fn a_statement_does_not_cancel_itself() {
    let service = service();
    let token = login(&service);
    let sql = "begin select system$cancel_all_queries(1); return 'ran on'; end";
    assert_eq!(value(&service, &token, sql), text("ran on"));
}

#[test]
fn a_session_that_logs_out_can_still_be_cancelled() {
    let service = service();
    let token = login(&service);
    let other = login(&service);
    let Value::Text(session) = value(&service, &token, "select current_session()") else {
        panic!("no session id");
    };
    let running = service.admit(&token, None).unwrap();
    service.close(&token).unwrap();
    let sql = format!("select system$cancel_all_queries({session})");
    assert_eq!(value(&service, &other, &sql), text("1 cancelled."));
    assert!(running.cancel.stopped());
}

#[test]
fn a_function_with_a_block_cannot_cancel() {
    let service = service();
    let token = login(&service);
    for sql in [
        "create database d",
        "create function f() returns varchar language sql as \
         'begin return system$cancel_query(\\'x\\'); end'",
    ] {
        run(&service, &token, sql);
    }
    let failed = service.execute(&token, "select f()").unwrap_err();
    assert_eq!(failed.error.code, "SNOWMOCK-0001", "{}", failed.error);
}

/// Runs `sql` and lets the clock go on by `seconds` while it runs.
fn after(
    service: &Service,
    clock: &VirtualClock,
    token: &str,
    sql: &str,
    seconds: i64,
) -> Result<QueryOutcome, QueryError> {
    std::thread::scope(|scope| {
        let statement = scope.spawn(|| service.execute(token, sql));
        while service.running_requests() == 0 && !statement.is_finished() {
            std::thread::yield_now();
        }
        while !statement.is_finished() {
            clock.advance_micros(seconds * 1_000_000);
            service.expire_statements();
            std::thread::yield_now();
        }
        statement.join().unwrap()
    })
}

const ENDLESS: &str = "insert into t select x.s + y.s \
    from (select seq8() s from table(generator(rowcount => 1000000))) x \
    cross join (select seq8() s from table(generator(rowcount => 1000000))) y";

#[test]
fn a_statement_past_its_timeout_changes_nothing() {
    let clock = clock();
    let service = Service::new(Arc::new(clock.clone()));
    let token = login(&service);
    for sql in [
        "create database d",
        "create table t (a int)",
        "create warehouse w",
    ] {
        run(&service, &token, sql);
    }
    // The shorter of the session's and the warehouse's, where 0 is the longest.
    for (session, warehouse, seconds) in [(3, 0, 3), (0, 5, 5), (9, 4, 4), (2, 8, 2)] {
        for sql in [
            format!("alter session set statement_timeout_in_seconds = {session}"),
            format!("alter warehouse w set statement_timeout_in_seconds = {warehouse}"),
            "use warehouse w".to_string(),
        ] {
            run(&service, &token, &sql);
        }
        let failed = after(&service, &clock, &token, ENDLESS, 1)
            .unwrap_err()
            .error;
        assert_eq!(
            (failed.code.as_str(), failed.sqlstate.as_str()),
            ("000630", "57014")
        );
        let message = format!(
            "Statement reached its statement or warehouse timeout of {seconds} second(s) \
             and was canceled."
        );
        assert_eq!(failed.message, message);
    }
    let count = run(&service, &token, "select count(*) from t").rows;
    assert_eq!(count, run(&service, &token, "select 0::number(18,0)").rows);
    assert_eq!(service.running_requests(), 0);
}

/// The value that a request sends for its statement, which drivers use for a timeout.
#[test]
fn the_timeout_of_one_request_ends_with_it() {
    let clock = clock();
    let service = Service::new(Arc::new(clock.clone()));
    let token = login(&service);
    run(&service, &token, "create database d");
    run(&service, &token, "create table t (a int)");
    let parameters = [("STATEMENT_TIMEOUT_IN_SECONDS".to_string(), "2".to_string())];
    let failed = std::thread::scope(|scope| {
        let statement = scope.spawn(|| {
            service.execute_request(&token, ENDLESS, &BTreeMap::new(), None, false, &parameters)
        });
        while !statement.is_finished() {
            clock.advance_micros(1_000_000);
            service.expire_statements();
            std::thread::yield_now();
        }
        statement.join().unwrap()
    });
    assert_eq!(failed.unwrap_err().error.code, "000630");
    let timeout = run(
        &service,
        &token,
        "show parameters like 'statement_timeout_in_seconds'",
    );
    assert_eq!(timeout.rows[0][1], Value::Text("172800".into()));
}

/// It reads the statement before its turn, on a thread of the server's, whose stack a
/// long statement is too much for.
#[test]
fn a_long_statement_is_read_for_a_cancel_on_a_small_stack() {
    let service = service();
    let token = login(&service);
    let long = "select system$cancel_query('x'), 1".to_string() + &" + 1".repeat(900);
    let longer = "select 1".to_string() + &" union all select 1".repeat(990) + " -- system$cancel";
    std::thread::scope(|scope| {
        let small = std::thread::Builder::new().stack_size(256 << 10);
        let read = small.spawn_scoped(scope, || {
            for sql in [&long, &longer] {
                let mut admitted = service.admit(&token, None).unwrap();
                service.cancel_ahead(&token, &mut admitted, sql);
            }
        });
        read.unwrap().join().unwrap();
    });
}

/// A `ROLLBACK` that is cancelled has undone nothing, also of a temporary table, and the
/// transaction is still there to be ended.
#[test]
fn a_cancelled_rollback_leaves_the_transaction_open() {
    let stores: [fn() -> Arc<dyn MetadataStore>; 2] = [
        || Arc::new(MemoryStore::new()),
        || Arc::new(SqliteStore::in_memory().unwrap()),
    ];
    for store in stores {
        for permanent in [true, false] {
            for end in ["rollback", "commit"] {
                let catalog = store();
                let clock = Arc::new(clock());
                let service = Service::with_catalog(clock, Arc::clone(&catalog));
                let token = login(&service);
                for sql in [
                    "create database d",
                    "create temporary table a (id int)",
                    "create table p (id int)",
                    "create stream s on table p append_only = true",
                    "begin",
                    "insert into a values (1)",
                ] {
                    run(&service, &token, sql);
                }
                if permanent {
                    run(&service, &token, "insert into p values (1)");
                }
                let case = format!("{catalog:?}")[..6].to_string() + end;
                // The last one was undone in part: its first word was taken for none.
                for form in ["rollback", "/* a */ -- b\n rollback work", "; rollback"] {
                    let Err(error) = cancelled(&service, &token, form, false) else {
                        panic!("{case}: {form} was not cancelled");
                    };
                    assert_eq!(error.error.code, "000604", "{case} {form}");
                }
                let count = |table: &str| {
                    let sql = format!("select id from {table}");
                    run(&service, &token, &sql).rows.len()
                };
                let written = usize::from(permanent);
                assert_eq!((count("a"), count("p")), (1, written), "{case}");
                run(&service, &token, end);
                let kept = usize::from(end == "commit");
                let now = (count("a"), count("p"));
                assert_eq!(now, (kept, kept * written), "{case}");
                let stream = ObjectKey {
                    kind: "STREAM".into(),
                    database: Some("D".into()),
                    schema: Some("PUBLIC".into()),
                    name: "S".into(),
                    signature: String::new(),
                };
                let StreamRows::Since { parts: rows, .. } =
                    catalog.stream_rows(&stream, None, None).unwrap()
                else {
                    panic!("{case}: no offset");
                };
                assert_eq!(rows.len(), kept * written, "{case}");
            }
        }
    }
}

/// A block that is cancelled in its transaction rolls that back wholly: permanent and
/// temporary tables, and what a stream would have got of it.
#[test]
fn a_cancelled_block_rolls_its_transaction_back() {
    let stores: [fn() -> Arc<dyn MetadataStore>; 2] = [
        || Arc::new(MemoryStore::new()),
        || Arc::new(SqliteStore::in_memory().unwrap()),
    ];
    for store in stores {
        for streamed in [false, true] {
            let service = Service::with_catalog(Arc::new(clock()), store());
            let token = login(&service);
            for sql in [
                "create database d",
                "create temporary table a (id int)",
                "create table p (id int)",
            ] {
                run(&service, &token, sql);
            }
            if streamed {
                run(
                    &service,
                    &token,
                    "create stream s on table p append_only = true",
                );
            }
            let admitted = service.admit(&token, None).unwrap();
            let cancel = admitted.cancel.clone();
            let sql = "execute immediate $$ begin begin transaction; insert into a values (1); \
                       insert into p values (1); select system$wait(20); end $$";
            let failed = std::thread::scope(|scope| {
                scope.spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(400));
                    cancel.cancel();
                });
                service.execute_admitted(&admitted, &token, sql, &BTreeMap::new(), None, false, &[])
            });
            drop(admitted);
            let Err(error) = failed else {
                panic!("the block was not cancelled");
            };
            assert_eq!(error.error.code, "000604");
            let count = |table: &str| {
                let sql = format!("select * from {table}");
                run(&service, &token, &sql).rows.len()
            };
            assert_eq!((count("a"), count("p")), (0, 0), "streamed: {streamed}");
            // Nothing is open any more, and nothing is left for the stream.
            run(&service, &token, "insert into p values (2)");
            run(&service, &token, "rollback");
            assert_eq!(count("p"), 1);
            if streamed {
                assert_eq!(count("s"), 1);
            }
        }
    }
}
