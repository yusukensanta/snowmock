//! Statements that are answered before they end, and then asked for (#1257). A test holds
//! the session itself, so that a statement certainly still runs.
#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Queued, Service};
use tower::ServiceExt as _;

struct Server {
    clock: VirtualClock,
    service: Arc<Service>,
    /// Answers every statement that doesn't end at once as still running.
    app: Router,
    /// Holds each request until its statement has ended.
    direct: Router,
}

impl Server {
    fn new() -> Self {
        let clock = VirtualClock::starting_at(Timestamp::from_micros(1_700_000_000_000_000));
        let service = Arc::new(Service::new(Arc::new(clock.clone())));
        let app = crate::router_answering_within(Arc::clone(&service), Duration::ZERO);
        // Never answered as in progress, also on a busy machine (#1643).
        let never = Duration::from_hours(24);
        let direct = crate::router_answering_within(Arc::clone(&service), never);
        Self {
            clock,
            service,
            app,
            direct,
        }
    }

    /// The bytes of the answer of `app` to `request` of the session `token`.
    async fn send(
        app: &Router,
        request: axum::http::request::Builder,
        token: &str,
        body: &str,
    ) -> Vec<u8> {
        let mut request = request.header("Accept", "application/json");
        if !token.is_empty() {
            request = request.header("Authorization", format!("Snowflake Token=\"{token}\""));
        }
        let request = request.body(Body::from(body.to_string())).unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec()
    }

    async fn post(&self, uri: &str, token: &str, body: Value) -> Value {
        let body = Self::send(&self.app, Request::post(uri), token, &body.to_string()).await;
        serde_json::from_slice(&body).unwrap()
    }

    async fn get(&self, url: &str, token: &str) -> Vec<u8> {
        Self::send(&self.app, Request::get(url), token, "").await
    }

    async fn login(&self, user: &str) -> String {
        let data = json!({"data": {"ACCOUNT_NAME": "acme", "LOGIN_NAME": user}});
        let answer = self.post("/session/v1/login-request", "", data).await;
        answer["data"]["token"].as_str().unwrap().to_string()
    }

    /// The answer of the request that held on to `sql`.
    async fn whole(&self, token: &str, sql: &str) -> Vec<u8> {
        let request = Request::post("/queries/v1/query-request");
        let body = json!({ "sqlText": sql }).to_string();
        Self::send(&self.direct, request, token, &body).await
    }

    async fn held(&self, token: &str) -> Queued {
        let admitted = self.service.admit(token, None).unwrap();
        let queue = Arc::clone(&self.service).queue(admitted, token.to_string(), 0, false, None);
        queue.await.unwrap()
    }

    /// Sends `sql` while the session is held, and gives where its result will be.
    async fn start(&self, token: &str, sql: &str, request_id: &str) -> String {
        let uri = format!("/queries/v1/query-request?requestId={request_id}");
        let answer = self.post(&uri, token, json!({ "sqlText": sql })).await;
        assert_eq!(answer["code"], "333334", "{sql}: {answer}");
        assert_eq!(answer["success"], true);
        let url = answer["data"]["getResultUrl"].as_str().unwrap();
        let id = answer["data"]["queryId"].as_str().unwrap();
        assert_eq!(url, format!("/queries/{id}/result"));
        url.to_string()
    }

    /// Asks `url` until the statement has ended.
    async fn result(&self, url: &str, token: &str) -> Vec<u8> {
        loop {
            let body = self.get(url, token).await;
            let answer: Value = serde_json::from_slice(&body).unwrap();
            if answer["code"] != "333334" {
                return body;
            }
        }
    }
}

fn parsed(body: &[u8]) -> Value {
    serde_json::from_slice(body).unwrap()
}

/// `body` with its query id replaced, which every statement has its own.
fn without_id(body: &[u8]) -> String {
    let text = String::from_utf8(body.to_vec()).unwrap();
    let id = parsed(body)["data"]["queryId"]
        .as_str()
        .unwrap()
        .to_string();
    text.replace(&id, "<id>")
}

fn run(test: impl Future<Output = ()>) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let in_time = tokio::time::timeout(Duration::from_secs(120), test).await;
        assert!(in_time.is_ok(), "a statement that isn't answered");
    });
}

#[test]
fn a_result_that_is_asked_for_is_the_answer_byte_for_byte() {
    run(async {
        let server = Server::new();
        let token = server.login("alice").await;
        for sql in [
            "select 1.50::number(9,2) n, 'text' t, null z, true b, '2024-01-02'::date d, \
             '2024-01-02 03:04:05.6 +0130'::timestamp_tz s, array_construct(1, 'a') a, \
             1e300::float f",
            "select seq4() from table(generator(rowcount => 3000)) order by 1",
            "select * from nothing_here",
        ] {
            let held = server.held(&token).await;
            let url = server.start(&token, sql, "r").await;
            let waiting: Value = parsed(&server.get(&url, &token).await);
            assert_eq!(waiting["code"], "333334", "{sql}");
            drop(held);
            let polled = server.result(&url, &token).await;
            let whole = server.whole(&token, sql).await;
            assert_eq!(without_id(&polled), without_id(&whole), "{sql}");
            // The driver may ask once more, when an answer didn't arrive.
            assert_eq!(server.get(&url, &token).await, polled, "{sql}");
        }
    });
}

#[test]
fn a_result_is_given_to_its_user_only() {
    run(async {
        let server = Server::new();
        let token = server.login("alice").await;
        let held = server.held(&token).await;
        let url = server.start(&token, "select 'mine'", "r").await;
        let other = server.login("bob").await;
        for ended in [false, true] {
            if ended {
                server.result(&url, &token).await;
            }
            let answer = parsed(&server.get(&url, &other).await);
            assert_eq!(answer["success"], false, "{answer}");
            assert!(!answer.to_string().contains("mine"), "{answer}");
            if !ended {
                drop(held);
                break;
            }
        }
        server.result(&url, &token).await;
        let answer = parsed(&server.get(&url, &other).await);
        assert_eq!(answer["success"], false, "{answer}");
        let unknown = "/queries/00000000-0000-0000-0000-000000000000/result";
        let answer = parsed(&server.get(unknown, &token).await);
        assert_eq!(answer["success"], false, "{answer}");
    });
}

#[test]
fn a_statement_in_a_transaction_is_answered_by_poll() {
    run(async {
        let server = Server::new();
        let token = server.login("alice").await;
        for sql in [
            "create database d",
            "create table d.public.t (a int)",
            "begin",
            "insert into d.public.t values (1)",
        ] {
            server.whole(&token, sql).await;
        }
        let held = server.held(&token).await;
        let url = server
            .start(&token, "insert into d.public.t values (2)", "r")
            .await;
        drop(held);
        let answer = parsed(&server.result(&url, &token).await);
        assert_eq!(answer["data"]["rowset"], json!([["1"]]), "{answer}");
        server.whole(&token, "rollback").await;
        let rows = parsed(
            &server
                .whole(&token, "select count(*) from d.public.t")
                .await,
        );
        assert_eq!(rows["data"]["rowset"], json!([["0"]]), "{rows}");
    });
}

#[test]
fn a_statement_that_is_asked_for_can_be_cancelled_and_times_out() {
    run(async {
        let server = Server::new();
        let token = server.login("alice").await;
        let endless = "select sum(x.s + y.s) \
                       from (select seq8() s from table(generator(rowcount => 1000000))) x \
                       cross join (select seq8() s from table(generator(rowcount => 1000000))) y";
        let url = server.start(&token, endless, "r1").await;
        let abort = json!({"requestId": "r1"});
        let aborted = server
            .post("/queries/v1/abort-request", &token, abort)
            .await;
        assert_eq!(aborted["success"], true, "{aborted}");
        let answer = parsed(&server.result(&url, &token).await);
        assert_eq!(answer["code"], "000604", "{answer}");

        let parameters = json!({"sqlText": endless,
                                "parameters": {"STATEMENT_TIMEOUT_IN_SECONDS": 5}});
        let started = server
            .post("/queries/v1/query-request", &token, parameters)
            .await;
        let url = started["data"]["getResultUrl"].as_str().unwrap();
        let answer = loop {
            server.clock.advance_micros(1_000_000);
            server.service.expire_statements();
            let answer = parsed(&server.get(url, &token).await);
            if answer["code"] != "333334" {
                break answer;
            }
        };
        assert_eq!(answer["code"], "000630", "{answer}");
    });
}

#[test]
fn the_result_of_a_session_that_is_closed_is_not_given() {
    run(async {
        let server = Server::new();
        let token = server.login("alice").await;
        let held = server.held(&token).await;
        let url = server.start(&token, "select 1", "r").await;
        let (app, closing) = (server.app.clone(), token.clone());
        let closed = tokio::spawn(async move {
            let request = Request::post("/session?delete=true");
            Server::send(&app, request, &closing, "").await
        });
        drop(held);
        assert_eq!(parsed(&closed.await.unwrap())["success"], true);
        let answer = parsed(&server.get(&url, &token).await);
        assert_eq!(answer["code"], "390111", "{answer}");
    });
}

/// The answer of an `asyncExec` request that didn't wait for `sql` (#1201), and the
/// statement's query id.
async fn detached(server: &Server, token: &str, uri: &str, sql: &str) -> String {
    let answer = server
        .post(uri, token, json!({"sqlText": sql, "asyncExec": true}))
        .await;
    assert_eq!(answer["code"], "333334", "{sql}: {answer}");
    assert_eq!(answer["success"], true);
    let id = answer["data"]["queryId"].as_str().unwrap().to_string();
    assert_eq!(
        answer["data"]["getResultUrl"],
        format!("/queries/{id}/result")
    );
    id
}

/// What `GET /monitoring/queries/{id}` says of the statement, once it has ended.
async fn ended(server: &Server, token: &str, id: &str) -> Value {
    loop {
        let url = format!("/monitoring/queries/{id}");
        let answer = parsed(&server.get(&url, token).await);
        let query = answer["data"]["queries"][0].clone();
        // One that never ran has no status for an instant.
        if query["status"] != "RUNNING" && !query.is_null() {
            return query;
        }
        tokio::task::yield_now().await;
    }
}

#[test]
fn an_asynchronous_statement_is_answered_before_it_runs() {
    run(async {
        let server = Server::new();
        let token = server.login("alice").await;
        let held = server.held(&token).await;
        let uri = "/queries/v1/query-request";
        let id = detached(&server, &token, uri, "select 1").await;
        let url = format!("/monitoring/queries/{id}");
        let status = parsed(&server.get(&url, &token).await);
        assert_eq!(status["data"]["queries"][0]["status"], "RUNNING");
        // It is nobody else's to ask about.
        let other = server.login("bob").await;
        let status = parsed(&server.get(&url, &other).await);
        assert_eq!(status["data"]["queries"], json!([]));
        drop(held);
        assert_eq!(ended(&server, &token, &id).await["status"], "SUCCESS");
        let result = server
            .result(&format!("/queries/{id}/result"), &token)
            .await;
        assert_eq!(parsed(&result)["data"]["rowset"], json!([["1"]]));
    });
}

#[test]
fn an_asynchronous_statement_fails_when_its_status_is_read() {
    run(async {
        let server = Server::new();
        let token = server.login("alice").await;
        let id = detached(&server, &token, "/queries/v1/query-request", "select 1/0").await;
        let status = ended(&server, &token, &id).await;
        assert_eq!(status["status"], "FAILED_WITH_ERROR", "{status}");
        assert_eq!(status["errorCode"], "100051");
    });
}

/// Also one that never ran has a status, so that its driver doesn't ask forever.
#[test]
fn an_asynchronous_statement_cancelled_while_it_waits_has_failed() {
    run(async {
        let server = Server::new();
        let token = server.login("alice").await;
        let held = server.held(&token).await;
        let id = detached(&server, &token, "/queries/v1/query-request", "select 1").await;
        assert!(server.service.abort_query(&token, &id).unwrap());
        let status = ended(&server, &token, &id).await;
        assert_eq!(status["errorCode"], "000604", "{status}");
        drop(held);
    });
}

#[test]
fn an_asynchronous_request_that_is_sent_again_runs_once() {
    run(async {
        let server = Server::new();
        let token = server.login("alice").await;
        server.whole(&token, "create database d").await;
        server
            .whole(&token, "create table d.public.t (a int)")
            .await;
        let held = server.held(&token).await;
        let sql = "insert into d.public.t values (1)";
        let first = detached(&server, &token, &request("r1", false), sql).await;
        let second = detached(&server, &token, &request("r1", true), sql).await;
        assert_eq!(first, second);
        drop(held);
        ended(&server, &token, &first).await;
        let count = server
            .whole(&token, "select count(*) from d.public.t")
            .await;
        assert_eq!(parsed(&count)["data"]["rowset"], json!([["1"]]));
    });
}

/// Its client didn't wait for it, so it doesn't wait to log out either.
#[test]
fn a_logout_does_not_wait_for_an_asynchronous_statement() {
    run(async {
        let server = Server::new();
        let token = server.login("alice").await;
        let other = server.login("alice").await;
        let held = server.held(&token).await;
        let id = detached(&server, &token, "/queries/v1/query-request", "select 1").await;
        let closed = server.post("/session?delete=true", &token, json!({})).await;
        assert_eq!(closed["success"], true, "{closed}");
        drop(held);
        assert_eq!(ended(&server, &other, &id).await["status"], "SUCCESS");
    });
}

/// A cancel on the same session doesn't wait for what it is to cancel.
#[test]
fn a_session_cancels_its_own_asynchronous_statement() {
    run(async {
        let server = Server::new();
        let token = server.login("alice").await;
        let uri = "/queries/v1/query-request";
        for cancel in ["query", "all"] {
            let held = server.held(&token).await;
            let id = detached(&server, &token, uri, "select 1").await;
            let sql = if cancel == "query" {
                format!("select system$cancel_query('{id}')")
            } else {
                let (session, _) = server.service.identify(&token).unwrap();
                format!("select system$cancel_all_queries({session})")
            };
            // Sent while the session is held: it cancels before its turn.
            let sent = server.start(&token, &sql, cancel).await;
            assert_eq!(ended(&server, &token, &id).await["errorCode"], "000604");
            drop(held);
            let answer = parsed(&server.result(&sent, &token).await);
            let said = if cancel == "query" {
                format!("query [{id}] terminated.")
            } else {
                // The statement, and the request that holds the session here.
                "2 cancelled.".to_string()
            };
            assert_eq!(answer["data"]["rowset"], json!([[said]]), "{answer}");
        }
    });
}

/// The request `id` as a driver sends it, and then again.
fn request(id: &str, again: bool) -> String {
    let mark = if again {
        "&retryCount=1&retryReason=0"
    } else {
        ""
    };
    format!("/queries/v1/query-request?requestId={id}{mark}")
}

impl Server {
    /// The session with a table, which `rows` counts.
    async fn with_table(&self) -> String {
        let token = self.login("alice").await;
        self.whole(&token, "create database d").await;
        self.whole(&token, "create table d.public.t (a int)").await;
        token
    }

    /// The answer of the statement that `url` sends, also when it took long.
    async fn answered(&self, token: &str, url: &str, body: Value) -> Value {
        let answer = self.post(url, token, body).await;
        match answer["data"]["getResultUrl"].as_str() {
            Some(result) => parsed(&self.result(result, token).await),
            None => answer,
        }
    }

    async fn rows(&self, token: &str) -> Value {
        let answer = parsed(&self.whole(token, "select count(*) from d.public.t").await);
        answer["data"]["rowset"][0][0].clone()
    }
}

const INSERT: &str = "insert into d.public.t values (1)";

#[test]
fn a_request_that_is_sent_again_while_it_runs_does_not_run_again() {
    run(async {
        let server = Server::new();
        let token = server.with_table().await;
        let held = server.held(&token).await;
        let url = server.start(&token, INSERT, "r").await;
        let body = json!({ "sqlText": INSERT });
        for _ in 0..3 {
            let answer = server.post(&request("r", true), &token, body.clone()).await;
            assert_eq!(answer["code"], "333334", "{answer}");
            assert_eq!(answer["data"]["getResultUrl"], url.as_str());
        }
        drop(held);
        let answer = parsed(&server.result(&url, &token).await);
        assert_eq!(answer["data"]["rowset"], json!([["1"]]), "{answer}");
        assert_eq!(server.rows(&token).await, "1");
    });
}

#[test]
fn a_request_that_is_sent_again_after_it_ran_has_the_same_outcome() {
    run(async {
        let server = Server::new();
        let token = server.with_table().await;
        let body = json!({ "sqlText": INSERT });
        let first = server
            .post(&request("r", false), &token, body.clone())
            .await;
        let first = if first["code"] == "333334" {
            let url = first["data"]["getResultUrl"].as_str().unwrap();
            parsed(&server.result(url, &token).await)
        } else {
            first
        };
        let again = server.post(&request("r", true), &token, body.clone()).await;
        assert_eq!(
            again["data"]["queryId"], first["data"]["queryId"],
            "{again}"
        );
        assert_eq!(again["data"]["rowset"], json!([["1"]]));
        assert_eq!(server.rows(&token).await, "1");

        // A failed one too, also when it would succeed by now.
        let body = json!({"sqlText": "insert into d.public.later values (1)"});
        let failed = server
            .post(&request("f", false), &token, body.clone())
            .await;
        let url = failed["data"]["getResultUrl"].as_str();
        let failed = match url {
            Some(url) => parsed(&server.result(url, &token).await),
            None => failed,
        };
        assert_eq!(failed["success"], false, "{failed}");
        server
            .whole(&token, "create table d.public.later (a int)")
            .await;
        let again = server.post(&request("f", true), &token, body).await;
        assert_eq!(again["code"], failed["code"], "{again}");
        assert_eq!(again["message"], failed["message"]);
    });
}

/// From another session the same `requestId` is another request.
#[test]
fn a_request_of_another_session_runs() {
    run(async {
        let server = Server::new();
        let token = server.with_table().await;
        let other = server.login("alice").await;
        let body = json!({ "sqlText": INSERT });
        for (token, again) in [(&token, false), (&other, false), (&other, true)] {
            server
                .answered(token, &request("r", again), body.clone())
                .await;
        }
        assert_eq!(server.rows(&token).await, "2");
    });
}

/// As recorded (#1359): one that was sent without the mark runs nothing either.
#[test]
fn a_request_without_the_mark_runs_its_statement_once() {
    run(async {
        let server = Server::new();
        let token = server.with_table().await;
        let body = json!({ "sqlText": INSERT });
        let first = server
            .answered(&token, &request("r", false), body.clone())
            .await;
        let again = server.answered(&token, &request("r", false), body).await;
        assert_eq!(
            again["data"]["queryId"], first["data"]["queryId"],
            "{again}"
        );
        assert_eq!(server.rows(&token).await, "1");

        // Another statement or other binds under the same id aren't recorded: they run.
        let other = json!({ "sqlText": "insert into d.public.t values (2)" });
        server.answered(&token, &request("r", false), other).await;
        let bound = |v: &str| {
            json!({ "sqlText": "insert into d.public.t values (?)",
                    "bindings": {"1": {"type": "FIXED", "value": v}} })
        };
        for value in ["3", "3", "4"] {
            server
                .answered(&token, &request("b", false), bound(value))
                .await;
        }
        assert_eq!(server.rows(&token).await, "4");
    });
}

/// While the first one runs, too.
#[test]
fn a_request_without_the_mark_waits_for_the_one_that_runs() {
    run(async {
        let server = Server::new();
        let token = server.with_table().await;
        let held = server.held(&token).await;
        let url = server.start(&token, INSERT, "r").await;
        let again = server
            .post(&request("r", false), &token, json!({ "sqlText": INSERT }))
            .await;
        assert_eq!(again["data"]["getResultUrl"], url.as_str(), "{again}");
        drop(held);
        server.result(&url, &token).await;
        assert_eq!(server.rows(&token).await, "1");
    });
}

/// What Snowflake does after a failed one isn't recorded: it runs.
#[test]
fn a_request_without_the_mark_runs_again_after_a_failure() {
    run(async {
        let server = Server::new();
        let token = server.with_table().await;
        let body = json!({"sqlText": "insert into d.public.later values (1)"});
        let failed = server
            .answered(&token, &request("f", false), body.clone())
            .await;
        assert_eq!(failed["success"], false, "{failed}");
        server
            .whole(&token, "create table d.public.later (a int)")
            .await;
        let again = server.answered(&token, &request("f", false), body).await;
        assert_eq!(again["success"], true, "{again}");
    });
}

#[test]
fn a_client_that_goes_away_can_send_its_request_again() {
    run(async {
        let server = Server::new();
        let token = server.with_table().await;
        let held = server.held(&token).await;
        let (app, sender) = (server.direct.clone(), token.clone());
        let body = json!({ "sqlText": INSERT }).to_string();
        let sent = {
            let body = body.clone();
            tokio::spawn(async move {
                Server::send(&app, Request::post(request("r", false)), &sender, &body).await
            })
        };
        while server.service.running_requests() < 2 {
            tokio::task::yield_now().await;
        }
        sent.abort();
        assert!(sent.await.unwrap_err().is_cancelled());
        drop(held);
        let again = Request::post(request("r", true));
        let answer = parsed(&Server::send(&server.direct, again, &token, &body).await);
        assert_eq!(answer["data"]["rowset"], json!([["1"]]), "{answer}");
        assert_eq!(server.rows(&token).await, "1");
    });
}

#[test]
fn a_result_that_was_too_large_to_keep_is_not_made_again() {
    run(async {
        let server = Server::new();
        let token = server.login("alice").await;
        let large = "select repeat('x', 1000000) from table(generator(rowcount => 70))";
        let body = json!({ "sqlText": large }).to_string();
        let send = async |again| {
            let request = Request::post(request("r", again));
            parsed(&Server::send(&server.direct, request, &token, &body).await)
        };
        assert_eq!(send(false).await["success"], true);
        let answer = send(true).await;
        assert_eq!(answer["code"], "SNOWMOCK-0005", "{answer}");
    });
}

/// A request that only describes asks for something else than one that runs.
#[test]
fn a_describe_is_not_a_resend_of_the_run() {
    run(async {
        let server = Server::new();
        let token = server.with_table().await;
        server
            .answered(&token, &request("r", false), json!({ "sqlText": INSERT }))
            .await;
        let body = json!({ "sqlText": INSERT, "describeOnly": true });
        let described = server.answered(&token, &request("r", false), body).await;
        assert_eq!(described["data"]["rowset"], json!([]), "{described}");
    });
}

/// A request of several statements is one request: sent again, none of them runs again.
#[test]
fn a_request_of_several_statements_that_is_sent_again_runs_none() {
    run(async {
        let server = Server::new();
        let token = server.with_table().await;
        let body = json!({
            "sqlText": format!("{INSERT}; {INSERT}"),
            "parameters": {"MULTI_STATEMENT_COUNT": 2},
        });
        let first = server
            .answered(&token, &request("m", false), body.clone())
            .await;
        assert_eq!(first["data"]["statementTypeId"], 40960, "{first}");
        assert_eq!(first["data"]["resultTypes"], "12544,12544", "{first}");
        for again in [true, false] {
            let answer = server
                .answered(&token, &request("m", again), body.clone())
                .await;
            assert_eq!(answer["data"]["resultIds"], first["data"]["resultIds"]);
        }
        assert_eq!(server.rows(&token).await, "2");
    });
}

/// One that failed after others had run does not run them again.
#[test]
fn a_request_of_several_statements_that_failed_in_the_middle_runs_none_again() {
    run(async {
        let server = Server::new();
        let token = server.with_table().await;
        let body = json!({
            "sqlText": format!("{INSERT}; select * from nope"),
            "parameters": {"MULTI_STATEMENT_COUNT": 0},
        });
        for again in [false, false, true] {
            let answer = server
                .answered(&token, &request("h", again), body.clone())
                .await;
            assert_eq!(answer["success"], false, "{answer}");
        }
        assert_eq!(server.rows(&token).await, "1");
    });
}
