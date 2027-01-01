//! Statements that wait take no thread (#389). A test holds a session or a turn by asking
//! for it itself, so that what waits for it is known. The time limits only make a deadlock
//! fail the test instead of hanging it.
#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use snowmock_catalog::{MemoryStore, MetadataStore, SqliteStore};
use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Places, QueryError, Queued, Service};
use tokio::task::JoinHandle;
use tower::ServiceExt as _;

#[derive(Clone)]
struct Server {
    clock: Arc<VirtualClock>,
    service: Arc<Service>,
    app: Router,
}

impl Server {
    fn new() -> Self {
        Self::with_catalog(Arc::new(MemoryStore::default()))
    }

    fn with_catalog(catalog: Arc<dyn MetadataStore>) -> Self {
        let clock = Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
            1_700_000_000_000_000,
        )));
        let service = Arc::new(Service::with_catalog(Arc::clone(&clock) as _, catalog));
        // Every request gets the answer of its statement: one that is held for as long
        // as a server holds it is answered as in progress, which is a success, and a
        // busy machine takes that long (#1643). `run` ends a test that hangs.
        let never = Duration::from_hours(24);
        let app = crate::router_answering_within(Arc::clone(&service), never);
        Self {
            clock,
            service,
            app,
        }
    }

    async fn post(&self, uri: &str, token: &str, body: Value) -> Value {
        let mut request = Request::post(uri).header("Accept", "application/json");
        if !token.is_empty() {
            request = request.header("Authorization", format!("Snowflake Token=\"{token}\""));
        }
        let request = request.body(Body::from(body.to_string())).unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&body).unwrap()
    }

    async fn login(&self) -> String {
        let data = json!({"data": {"ACCOUNT_NAME": "acme", "LOGIN_NAME": "alice"}});
        let answer = self.post("/session/v1/login-request", "", data).await;
        answer["data"]["token"].as_str().unwrap().to_string()
    }

    /// Logs in without waiting for the answer.
    fn send_login(&self) -> JoinHandle<String> {
        let server = self.clone();
        tokio::spawn(async move { server.login().await })
    }

    /// The rows of `sql`, which succeeds.
    async fn sql(&self, token: &str, sql: &str) -> Value {
        let body = json!({ "sqlText": sql });
        let answer = self.post("/queries/v1/query-request", token, body).await;
        assert_eq!(answer["success"], true, "{sql}: {answer}");
        answer["data"]["rowset"].clone()
    }

    /// What a request of the session `token` waits for, which the test then holds.
    fn queue(
        &self,
        token: &str,
        bytes: usize,
        large: bool,
    ) -> impl Future<Output = Result<Queued, QueryError>> + use<> {
        let admitted = self.service.admit(token, None).unwrap();
        Arc::clone(&self.service).queue(admitted, token.to_string(), bytes, large, None)
    }

    /// Sends `sql` and doesn't wait for the answer.
    fn send(&self, token: &str, sql: &str) -> JoinHandle<Value> {
        let (server, token, sql) = (self.clone(), token.to_string(), sql.to_string());
        tokio::spawn(async move { server.sql(&token, &sql).await })
    }

    /// Waits until `count` requests wait.
    async fn waiting(&self, count: usize) {
        while self.service.waiting_requests() < count {
            tokio::task::yield_now().await;
        }
    }
}

/// A runtime with so few threads for statements that waiting ones would take them all.
fn run(test: impl Future<Output = ()>) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(2)
        .build()
        .unwrap();
    let in_time =
        runtime.block_on(async { tokio::time::timeout(Duration::from_secs(120), test).await });
    // Dropping the runtime would wait for the statements that run, which may be the
    // ones that wait for each other.
    runtime.shutdown_background();
    assert!(in_time.is_ok(), "statements that wait for each other");
}

/// A statement that is large for its text.
fn large() -> String {
    format!("select {}", ["1"; 200].join(" + "))
}

#[test]
fn the_statements_of_a_session_run_in_the_order_in_which_they_came() {
    run(async {
        let server = Server::new();
        let token = server.login().await;
        for sql in [
            "create database d",
            "create table t (n int autoincrement order, v int)",
        ] {
            server.sql(&token, sql).await;
        }
        let held = server.queue(&token, 0, false);
        let held = held.await.unwrap();
        let mut sent = Vec::new();
        for i in 0..200 {
            sent.push(server.send(&token, &format!("insert into t (v) values ({i})")));
            server.waiting(i + 1).await;
        }
        drop(held);
        for statement in sent {
            statement.await.unwrap();
        }
        let rows = server.sql(&token, "select v from t order by n").await;
        let expected: Vec<_> = (0..200).map(|i| json!([i.to_string()])).collect();
        assert_eq!(rows, json!(expected));
    });
}

#[test]
fn another_session_is_answered_while_many_statements_wait() {
    run(async {
        let server = Server::new();
        let busy = server.login().await;
        let held = server.queue(&busy, 0, false);
        let held = held.await.unwrap();
        // All three turns.
        let mut turns = Vec::new();
        for _ in 0..3 {
            let token = server.login().await;
            let turn = server.queue(&token, 0, true);
            turns.push(turn.await.unwrap());
        }
        let mut sent = Vec::new();
        for _ in 0..600 {
            sent.push(server.send(&busy, "select 1"));
        }
        for _ in 0..400 {
            let token = server.login().await;
            sent.push(server.send(&token, &large()));
        }
        server.waiting(1000).await;
        let other = server.login().await;
        assert_eq!(server.sql(&other, "select 1").await, json!([["1"]]));
        assert!(sent.iter().all(|statement| !statement.is_finished()));
        drop((held, turns));
        for statement in sent {
            statement.await.unwrap();
        }
        assert_eq!(server.service.waiting_requests(), 0);
    });
}

#[test]
fn a_statement_whose_client_gives_it_up_still_runs() {
    run(async {
        let server = Server::new();
        let token = server.login().await;
        server.sql(&token, "create database d").await;
        server.sql(&token, "create table t (a int)").await;
        let held = server.queue(&token, 0, false);
        let held = held.await.unwrap();
        let given_up = server.send(&token, "insert into t values (1)");
        server.waiting(1).await;
        given_up.abort();
        assert!(given_up.await.unwrap_err().is_cancelled());
        assert_eq!(server.service.waiting_requests(), 1);
        drop(held);
        let rows = server.sql(&token, "select count(*) from t").await;
        assert_eq!(rows, json!([["1"]]));
    });
}

/// Large statements, which wait for a turn before they have a thread, beside blocks,
/// whose statements wait for one on their thread, and writers of one table.
#[test]
fn statements_that_wait_on_their_threads_get_their_turns() {
    run(async {
        let server = Server::new();
        let first = server.login().await;
        server.sql(&first, "create database d").await;
        server.sql(&first, "create table t (a int)").await;
        server.sql(&first, "insert into t values (0)").await;
        let ones = ["1"; 200].join(" + ");
        let statements = [
            format!("begin insert into d.public.t select {ones}; return 'x'; end"),
            format!("update d.public.t set a = a + 1 where a < {ones}"),
            large(),
            "select 1".to_string(),
        ];
        let mut sent = Vec::new();
        for i in 0..40 {
            let token = server.login().await;
            sent.push(server.send(&token, &statements[i % statements.len()]));
        }
        for statement in sent {
            statement.await.unwrap();
        }
    });
}

#[test]
fn too_much_that_waits_is_refused() {
    run(async {
        let server = Server::new();
        let token = server.login().await;
        let queue = |bytes| server.queue(&token, bytes, false);
        let held = queue(0).await.unwrap();
        let other = server.login().await;
        let big = tokio::spawn(queue(1 << 30));
        server.waiting(1).await;
        assert_eq!(queue(1).await.unwrap_err().error.code, "SNOWMOCK-0003");
        assert_eq!(server.service.waiting_requests(), 1);
        // What needn't wait isn't refused.
        assert_eq!(server.sql(&other, "select 1").await, json!([["1"]]));
        drop(held);
        drop(big.await.unwrap().unwrap());
        assert_eq!(server.service.waiting_requests(), 0);
    });
}

#[test]
fn a_block_takes_no_turn_before_it_runs() {
    run(async {
        let server = Server::new();
        let mut turns = Vec::new();
        for _ in 0..3 {
            let token = server.login().await;
            let turn = server.queue(&token, 0, true);
            turns.push(turn.await.unwrap());
        }
        let token = server.login().await;
        let long = "x".repeat(2000);
        let block = format!("begin return '{long}'; end");
        assert_eq!(server.sql(&token, &block).await, json!([[long]]));
    });
}

/// A request that is cancelled while it waits is answered at once, without running.
#[test]
fn a_statement_that_waits_can_be_cancelled() {
    run(async {
        let server = Server::new();
        let token = server.login().await;
        server.sql(&token, "create database d").await;
        server.sql(&token, "create table t (a int)").await;
        let held = server.queue(&token, 0, false).await.unwrap();
        let (app, sender) = (server.clone(), token.clone());
        let waiting = tokio::spawn(async move {
            let body = json!({"sqlText": "insert into t values (1)"});
            let uri = "/queries/v1/query-request?requestId=r1";
            app.post(uri, &sender, body).await
        });
        server.waiting(1).await;
        let abort = json!({"requestId": "r1"});
        let aborted = server.post("/queries/v1/abort-request", &token, abort);
        assert_eq!(aborted.await["success"], true);
        let answer = waiting.await.unwrap();
        assert_eq!(answer["code"], "000604", "{answer}");
        assert_eq!(server.service.waiting_requests(), 0);
        drop(held);
        let rows = server.sql(&token, "select count(*) from t").await;
        assert_eq!(rows, json!([["0"]]));
    });
}

/// A clone holds the metadata store until it commits, and a login reads it (#1301).
#[test]
fn a_login_that_waits_for_the_store_holds_no_worker() {
    let store = Arc::new(SqliteStore::in_memory().unwrap());
    let server = Server::with_catalog(Arc::clone(&store) as Arc<dyn MetadataStore>);
    let (locked, is_locked) = std::sync::mpsc::channel();
    let (answered, done) = std::sync::mpsc::channel();
    run(async {
        let token = server.login().await;
        let holder = std::thread::spawn(move || {
            let mut in_time = false;
            store
                .atomically(&mut || {
                    locked.send(()).unwrap();
                    // Gives up in the end, so that a blocked worker fails the test.
                    in_time = done.recv_timeout(Duration::from_secs(20)).is_ok();
                    Ok(())
                })
                .unwrap();
            in_time
        });
        is_locked.recv().unwrap();
        let logins: Vec<_> = (0..2).map(|_| server.send_login()).collect();
        // The runtime has one worker, this thread: the logins start before the rest.
        tokio::task::yield_now().await;
        let body = json!({});
        let answer = server.post("/session/heartbeat", &token, body).await;
        assert_eq!(answer["success"], true, "{answer}");
        // Fails only when the holder has given up, which the assert below reports.
        let _ = answered.send(());
        assert!(holder.join().unwrap(), "the heartbeat waited for the store");
        for login in logins {
            login.await.unwrap();
        }
    });
}

/// Two statements that wait for their table used to take the two shared threads (#1220).
#[test]
fn statements_that_wait_for_a_table_take_no_shared_thread() {
    run(async {
        let server = Server::new();
        let token = server.login().await;
        server.sql(&token, "create database d").await;
        server.sql(&token, "create table d.public.t (a int)").await;
        server
            .sql(&token, "insert into d.public.t values (0)")
            .await;
        // Holds the table while it waits.
        let slow = "update d.public.t set a = a + 1 where system$wait(3) is not null";
        let mut sent = vec![server.send(&token, slow)];
        tokio::time::sleep(Duration::from_millis(500)).await;
        for _ in 0..4 {
            let token = server.login().await;
            sent.push(server.send(&token, "update d.public.t set a = a + 1"));
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        let other = server.login().await;
        assert_eq!(server.sql(&other, "select 1").await, json!([["1"]]));
        assert!(!sent[0].is_finished(), "the select waited for the writers");
        for statement in sent {
            statement.await.unwrap();
        }
        let rows = server.sql(&other, "select a from d.public.t").await;
        assert_eq!(rows, json!([["5"]]));
    });
}

/// Also those that change rows inside a block, a procedure or `EXECUTE IMMEDIATE`.
#[test]
fn statements_in_blocks_that_wait_for_a_table_take_no_shared_thread() {
    run(async {
        let server = Server::new();
        let (token, _) = server.with_table().await;
        let procedure = "create procedure d.public.p() returns int language sql \
                         as 'begin update d.public.t set n = n + 1; return 1; end'";
        server.sql(&token, procedure).await;
        let slow = "update d.public.t set n = n + 1 where system$wait(3) is not null";
        let mut sent = vec![server.send(&token, slow)];
        tokio::time::sleep(Duration::from_millis(500)).await;
        for sql in [
            "begin update d.public.t set n = n + 1; return 1; end",
            "declare x int; begin update d.public.t set n = n + 1; return 1; end",
            "call d.public.p()",
            "execute immediate 'update d.public.t set n = n + 1'",
        ] {
            let token = server.login().await;
            sent.push(server.send(&token, sql));
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        let other = server.login().await;
        assert_eq!(server.sql(&other, "select 1").await, json!([["1"]]));
        assert!(!sent[0].is_finished(), "the select waited for the writers");
        for statement in sent {
            statement.await.unwrap();
        }
        let rows = server.sql(&other, "select n from d.public.t").await;
        assert_eq!(rows, json!([["5"]]));
    });
}

const BLOCK: &str = "begin update d.public.t set n = n + 1; return 1; end";

/// Long blocks hold up nothing else: with all their places taken, a change of rows, a
/// query and the cancel of a block that waits all run. So does a block that changes rows
/// when all the places of those statements are taken.
#[test]
fn the_places_of_blocks_and_of_changes_of_rows_are_apart() {
    run(async {
        let server = Server::new();
        let (token, _) = server.with_table().await;
        let held = all_places(&server, Places::Scripts).await;
        let blocked = server.login().await;
        let session = server.sql(&blocked, "select current_session()").await;
        let session = session[0][0].as_str().unwrap().to_string();
        let sent = server.start(&blocked, QUERY, json!({ "sqlText": BLOCK }));
        server.waiting_for_writer(1).await;
        server.sql(&token, UPDATE).await;
        assert_eq!(server.sql(&token, "select 1").await, json!([["1"]]));
        let cancel = format!("select system$cancel_all_queries({session})");
        assert_eq!(server.sql(&token, &cancel).await, json!([["1 cancelled."]]));
        assert_eq!(sent.await.unwrap()["code"], "000604");
        drop(held);

        let held = all_writer_places(&server).await;
        let answer = server
            .post(QUERY, &token, json!({ "sqlText": BLOCK }))
            .await;
        assert_eq!(answer["success"], true, "{answer}");
        drop(held);
        let rows = server.sql(&token, "select n from d.public.t").await;
        assert_eq!(rows, json!([["2"]]));
    });
}

/// Every place comes back, and only once: none is left, and none is one too many.
#[test]
fn a_thousand_blocks_that_wait_give_their_places_back() {
    run(async {
        let server = Server::new();
        let (token, _) = server.with_table().await;
        let held = all_places(&server, Places::Scripts).await;
        let mut sent = Vec::new();
        for _ in 0..1000 {
            let token = server.login().await;
            sent.push(server.send(&token, BLOCK));
        }
        server.waiting_for_writer(1000).await;
        drop(held);
        for statement in sent {
            statement.await.unwrap();
        }
        let rows = server.sql(&token, "select n from d.public.t").await;
        assert_eq!(rows, json!([["1000"]]));
        let held = all_places(&server, Places::Scripts).await;
        let sent = server.start(&token, QUERY, json!({ "sqlText": BLOCK }));
        server.waiting_for_writer(1).await;
        drop(held);
        sent.await.unwrap();
    });
}

/// A block that waits for a place ends as an `UPDATE` does: by its timeout, and it
/// runs when its client is gone.
#[test]
fn a_block_that_waits_for_a_place_times_out_and_outlives_its_client() {
    run(async {
        let server = Server::new();
        let (_, _) = server.with_table().await;
        let held = all_places(&server, Places::Scripts).await;
        let timed = server.login().await;
        let body = json!({
            "sqlText": BLOCK,
            "parameters": { "STATEMENT_TIMEOUT_IN_SECONDS": 5 },
        });
        let sent = server.start(&timed, QUERY, body);
        server.waiting_for_writer(1).await;
        server.clock.advance_micros(6_000_000);
        server.service.expire_statements();
        let answer = sent.await.unwrap();
        assert_eq!(answer["code"], "000630", "{answer}");

        let gone = server.login().await;
        let sent = server.start(&gone, QUERY, json!({ "sqlText": BLOCK }));
        server.waiting_for_writer(1).await;
        sent.abort();
        drop(held);
        // The next statement of its session waits for it.
        let rows = server.sql(&gone, "select n from d.public.t").await;
        assert_eq!(rows, json!([["1"]]));
        drop(all_places(&server, Places::Scripts).await);
    });
}

/// Takes all the places of the statements that change rows, each with a session.
async fn all_writer_places(server: &Server) -> Vec<Queued> {
    all_places(server, Places::Writers).await
}

/// Takes all the places of one kind, each with a session.
async fn all_places(server: &Server, kind: Places) -> Vec<Queued> {
    let mut held = Vec::new();
    for _ in 0..WRITER_PLACES {
        let token = server.login().await;
        let admitted = server.service.admit(&token, None).unwrap();
        let queue = Arc::clone(&server.service).queue(admitted, token, 0, false, Some((kind, &[])));
        held.push(queue.await.unwrap());
    }
    held
}

/// As the service has it.
const WRITER_PLACES: usize = 256;

impl Server {
    /// Waits until `count` requests wait for a writer's place.
    async fn waiting_for_writer(&self, count: usize) {
        while self.service.waiting_for_writer() != count {
            tokio::task::yield_now().await;
        }
    }

    /// The answer to `sql`, however it ends, without waiting for it.
    fn start(&self, token: &str, uri: &str, body: Value) -> JoinHandle<Value> {
        let (server, token, uri) = (self.clone(), token.to_string(), uri.to_string());
        tokio::spawn(async move { server.post(&uri, &token, body).await })
    }

    /// A session with a table of one row `0`, and its id.
    async fn with_table(&self) -> (String, String) {
        let token = self.login().await;
        self.sql(&token, "create database d").await;
        self.sql(&token, "create table d.public.t (n int)").await;
        self.sql(&token, "insert into d.public.t values (0)").await;
        let id = self.sql(&token, "select current_session()").await;
        (token, id[0][0].as_str().unwrap().to_string())
    }
}

const UPDATE: &str = "update d.public.t set n = n + 1";
const QUERY: &str = "/queries/v1/query-request";

#[test]
fn a_statement_that_waits_for_a_writers_place_can_be_cancelled() {
    run(async {
        let server = Server::new();
        let (token, session) = server.with_table().await;
        let held = all_writer_places(&server).await;
        let other = server.login().await;

        // By `SYSTEM$CANCEL_ALL_QUERIES` of another session.
        let sent = server.start(&token, QUERY, json!({ "sqlText": UPDATE }));
        server.waiting_for_writer(1).await;
        let cancel = format!("select system$cancel_all_queries({session})");
        assert_eq!(server.sql(&other, &cancel).await, json!([["1 cancelled."]]));
        let answer = sent.await.unwrap();
        assert_eq!(answer["code"], "000604", "{answer}");
        // It is the last statement of its session, as one that waited for its table.
        let last = server.sql(&token, "select last_query_id()").await;
        assert_eq!(last[0][0], answer["data"]["queryId"]);

        // By the abort request of a driver.
        let uri = format!("{QUERY}?requestId=abc");
        let sent = server.start(&token, &uri, json!({ "sqlText": UPDATE }));
        server.waiting_for_writer(1).await;
        let abort = json!({ "requestId": "abc", "sqlText": UPDATE });
        server
            .post("/queries/v1/abort-request", &token, abort)
            .await;
        assert_eq!(sent.await.unwrap()["code"], "000604");

        server.waiting_for_writer(0).await;
        drop(held);
        let rows = server.sql(&token, "select n from d.public.t").await;
        assert_eq!(rows, json!([["0"]]));
    });
}

#[test]
fn the_wait_for_a_writers_place_counts_toward_the_statement_timeout() {
    run(async {
        let server = Server::new();
        let (token, _) = server.with_table().await;
        let held = all_writer_places(&server).await;
        // Of the session, and then of the request alone.
        for (alter, parameters) in [
            (
                Some("alter session set statement_timeout_in_seconds = 5"),
                json!({}),
            ),
            (None, json!({ "STATEMENT_TIMEOUT_IN_SECONDS": 5 })),
        ] {
            let token = server.login().await;
            if let Some(alter) = alter {
                server.sql(&token, alter).await;
            }
            let body = json!({ "sqlText": UPDATE, "parameters": parameters });
            let sent = server.start(&token, QUERY, body);
            server.waiting_for_writer(1).await;
            server.clock.advance_micros(6_000_000);
            server.service.expire_statements();
            let answer = sent.await.unwrap();
            assert_eq!(answer["code"], "000630", "{answer}");
        }
        drop(held);
        let rows = server.sql(&token, "select n from d.public.t").await;
        assert_eq!(rows, json!([["0"]]));
    });
}

/// As before, a logout waits for the statement that runs or waits in its session.
#[test]
fn a_closed_session_gives_its_place_back() {
    run(async {
        let server = Server::new();
        let (token, _) = server.with_table().await;
        let held = all_writer_places(&server).await;
        let closing = server.login().await;
        let sent = server.start(&closing, QUERY, json!({ "sqlText": UPDATE }));
        server.waiting_for_writer(1).await;
        let closed = server.start(&closing, "/session?delete=true", json!({}));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!sent.is_finished() && !closed.is_finished());
        drop(held);
        assert_eq!(sent.await.unwrap()["success"], true);
        assert_eq!(closed.await.unwrap()["success"], true);
        let rows = server.sql(&token, "select n from d.public.t").await;
        assert_eq!(rows, json!([["1"]]));
        // Every place is free again.
        drop(all_writer_places(&server).await);
    });
}

#[test]
fn a_statement_that_fails_gives_its_place_back() {
    run(async {
        let server = Server::new();
        let (token, _) = server.with_table().await;
        for _ in 0..=WRITER_PLACES {
            let body = json!({ "sqlText": "update d.public.none set n = 1" });
            let answer = server.post(QUERY, &token, body).await;
            assert_eq!(answer["code"], "002003", "{answer}");
        }
        drop(all_writer_places(&server).await);
    });
}

#[test]
fn no_update_of_many_sessions_is_lost() {
    run(async {
        let server = Server::new();
        let (token, _) = server.with_table().await;
        let mut sent = Vec::new();
        for _ in 0..300 {
            let token = server.login().await;
            sent.push(server.send(&token, UPDATE));
        }
        for statement in sent {
            statement.await.unwrap();
        }
        let rows = server.sql(&token, "select n from d.public.t").await;
        assert_eq!(rows, json!([["300"]]));
    });
}

/// The turn of a large statement is waited for without its time running, also when it
/// waited for a writer's place before (#1220).
#[test]
fn the_wait_for_a_turn_does_not_count_after_that_for_a_writers_place() {
    run(async {
        let server = Server::new();
        let (token, _) = server.with_table().await;
        server
            .sql(&token, "alter session set statement_timeout_in_seconds = 5")
            .await;
        let mut held = all_writer_places(&server).await;
        let mut turns = Vec::new();
        for _ in 0..3 {
            let token = server.login().await;
            turns.push(server.queue(&token, 0, true).await.unwrap());
        }
        let ones = ["1"; 200].join(" + ");
        let update = format!("{UPDATE} where n < {ones}");
        let sent = server.start(&token, QUERY, json!({ "sqlText": update }));
        server.waiting_for_writer(1).await;
        // Of the 5 seconds, 4 go by before the place is free.
        server.clock.advance_micros(4_000_000);
        held.pop();
        server.waiting_for_writer(0).await;
        // And these, waiting for the turn, are not counted.
        server.clock.advance_micros(60_000_000);
        server.service.expire_statements();
        drop(turns);
        let answer = sent.await.unwrap();
        assert_eq!(answer["success"], true, "{answer}");
    });
}

/// The warehouse's time isn't watched while the request waits, but it counts.
#[test]
fn a_statement_whose_warehouse_time_went_by_in_the_wait_does_nothing() {
    run(async {
        let server = Server::new();
        let (token, _) = server.with_table().await;
        server
            .sql(
                &token,
                "create warehouse w statement_timeout_in_seconds = 5",
            )
            .await;
        server.sql(&token, "use warehouse w").await;
        let mut held = all_writer_places(&server).await;
        let sent = server.start(&token, QUERY, json!({ "sqlText": UPDATE }));
        server.waiting_for_writer(1).await;
        server.clock.advance_micros(6_000_000);
        held.pop();
        let answer = sent.await.unwrap();
        assert_eq!(answer["code"], "000630", "{answer}");
        server
            .sql(
                &token,
                "alter warehouse w unset statement_timeout_in_seconds",
            )
            .await;
        let rows = server.sql(&token, "select n from d.public.t").await;
        assert_eq!(rows, json!([["0"]]));
    });
}
