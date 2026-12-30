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
use snowmock_service::{QueryError, Queued, Service};
use tokio::task::JoinHandle;
use tower::ServiceExt as _;

#[derive(Clone)]
struct Server {
    service: Arc<Service>,
    app: Router,
}

impl Server {
    fn new() -> Self {
        Self::with_catalog(Arc::new(MemoryStore::default()))
    }

    fn with_catalog(catalog: Arc<dyn MetadataStore>) -> Self {
        let clock = VirtualClock::starting_at(Timestamp::from_micros(1_700_000_000_000_000));
        let service = Arc::new(Service::with_catalog(Arc::new(clock), catalog));
        let app = crate::router(Arc::clone(&service));
        Self { service, app }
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
        Arc::clone(&self.service).queue(admitted, token.to_string(), bytes, large)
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
    runtime.block_on(async {
        let in_time = tokio::time::timeout(Duration::from_secs(120), test).await;
        assert!(in_time.is_ok(), "statements that wait for each other");
    });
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
