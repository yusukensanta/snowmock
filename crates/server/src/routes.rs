//! The Snowflake driver endpoints.
//!
//! Every endpoint answers HTTP 200 with the `{data, code, message, success}`
//! envelope, including for SQL errors, because that is what drivers expect.
//! Request bodies arrive gzip-compressed; the router's decompression layer
//! takes care of that before these handlers run.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;

use std::future::{Future as _, poll_fn};
use std::task::Poll;

use axum::Json;
use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;
use snowmock_core::SfError;
use snowmock_protocol::Envelope;
use snowmock_protocol::login::{LoginQuery, LoginRequest, LoginResponseData};
use snowmock_protocol::query::{QueryQuery, QueryRequest};
use snowmock_service::{
    Credentials, QueryError, QueryOutcome, QueryStatus, RequestedContext, Service, Transfer,
};

use crate::client::{Client, PeerAddress};
use crate::held::{self, Answer, Elapsed, Held, Waiter};
use crate::open::{self, Open};
use crate::run;
use crate::wire;

/// Shared state for all handlers.
#[derive(Debug, Clone)]
pub(crate) struct AppState {
    pub(crate) service: Arc<Service>,
    pub(crate) open: Open,
    pub(crate) held: Held,
}

fn error_response(client: Client, err: &SfError, query_id: Option<String>) -> Response {
    Json(Envelope::error(&client.readable(err), query_id)).into_response()
}

fn parse_body<T: for<'de> Deserialize<'de>>(body: &Bytes) -> Result<T, SfError> {
    serde_json::from_slice(body)
        .map_err(|e| SfError::new("390201", "08001", format!("Malformed request body: {e}")))
}

/// Why the body of a statement couldn't be read.
fn unread(rejection: &BytesRejection) -> SfError {
    if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
        return SfError::not_supported(format!(
            "a statement whose request has more than {} MB (load large data with PUT and COPY INTO)",
            crate::MAX_STATEMENT_BODY / (1024 * 1024)
        ));
    }
    SfError::new(
        "390201",
        "08001",
        format!("Malformed request body: {rejection}"),
    )
}

/// Reads the session token from `Authorization: Snowflake Token="…"`.
pub(crate) fn session_token(headers: &HeaderMap) -> Result<&str, SfError> {
    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Snowflake Token=\""))
        .and_then(|v| v.strip_suffix('"'))
        .ok_or_else(|| {
            SfError::new(
                "390101",
                "08001",
                "Authorization header not found in the request data.",
            )
        })
}

/// The URL the client reached this server by, from the request's `Host`. A
/// proxy that ends TLS says so in `X-Forwarded-Proto`.
fn base_url(headers: &HeaderMap) -> Result<String, SfError> {
    let host = headers
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .filter(|h| !h.is_empty())
        .ok_or_else(|| SfError::not_supported("PUT in a request without a Host header"))?;
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .filter(|p| p.eq_ignore_ascii_case("https"))
        .map_or("http", |_| "https");
    Ok(format!("{scheme}://{host}"))
}

/// `POST /session/v1/login-request`
pub(crate) async fn login(
    State(state): State<AppState>,
    Query(query): Query<LoginQuery>,
    client: Client,
    peer: PeerAddress,
    body: Bytes,
) -> Response {
    let req: LoginRequest = match parse_body(&body) {
        Ok(r) => r,
        Err(e) => return error_response(client, &e, None),
    };
    tracing::info!(
        user = req.data.login_name.as_deref().unwrap_or(""),
        client = req.data.client_app_id.as_deref().unwrap_or(""),
        version = req.data.client_app_version.as_deref().unwrap_or(""),
        "login"
    );
    let creds = Credentials {
        account: req.data.account_name.clone(),
        user: req.data.login_name.clone(),
    };
    let requested =
        RequestedContext {
            role: query.role_name,
            warehouse: query.warehouse,
            database: query.database_name,
            schema: query.schema_name,
            parameters: wire::parameter_texts(&req.data.session_parameters),
            client: req.data.client_app_id.as_deref().map(|app| {
                match &req.data.client_app_version {
                    Some(version) => format!("{app} {version}"),
                    None => app.to_string(),
                }
            }),
            ip_address: peer.0,
        };
    // It reads the metadata store, which a `CLONE` holds until it commits: waiting for
    // that on a worker would stall heartbeats and abort requests (#1301).
    let service = Arc::clone(&state.service);
    let done = tokio::task::spawn_blocking(move || service.login(&creds, &requested)).await;
    match done.unwrap_or_else(|e| Err(SfError::internal(format!("login: {e}")))) {
        Ok(out) => Json(Envelope::ok(LoginResponseData::new(
            out.session_token,
            out.master_token,
            out.session_id,
            &out.user,
            wire::session_info(&out.context),
            wire::session_parameters(&out.time_zone, &out.output_formats, out.autocommit),
        )))
        .into_response(),
        Err(e) => error_response(client, &e, None),
    }
}

/// Whether `sql` is a `PUT` or a `GET`, which the driver carries out with the answer.
fn moves_files(sql: &str) -> bool {
    let word = open::first_word(sql);
    ["PUT", "GET"].iter().any(|w| word.eq_ignore_ascii_case(w))
}

/// `POST /queries/v1/query-request`
pub(crate) async fn query(
    State(state): State<AppState>,
    Query(query): Query<QueryQuery>,
    client: Client,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let token = match session_token(&headers) {
        Ok(t) => t,
        Err(e) => return error_response(client, &e, None),
    };
    let body = match body.map_err(|e| unread(&e)) {
        Ok(b) => b,
        Err(e) => return error_response(client, &e, None),
    };
    let req: QueryRequest = match parse_body(&body) {
        Ok(r) => r,
        Err(e) => return error_response(client, &e, None),
    };
    // A statement can wait for its turn, with one copy of its text.
    let bytes = body.len();
    drop(body);
    // Debug level only: statement text can hold (test) credentials. The e2e
    // harnesses turn it on to record what a client really sends. The secrets
    // of a stage are masked (ADR 0017).
    tracing::debug!(sql = %snowmock_service::redact_for_log(&req.sql_text), "query");
    let binds = match wire::binds(req.bindings.as_ref()) {
        Ok(b) => b,
        Err(e) => return error_response(client, &e, None),
    };
    let sql = req.sql_text;
    let moves_files = moves_files(&sql);
    let always_transfers = client.always_transfers(&sql);
    // describeOnly: drivers preparing a statement (executemany, prepared
    // statements) want its result shape and arrayBindSupported, not a run.
    let describe_only = req.describe_only;
    let async_exec = req.async_exec;
    let sent: Vec<_> = req.parameters.into_iter().collect();
    // A describe-only request has no use for staged binds.
    let staged_at = req.bind_stage.filter(|_| !describe_only);
    let binds = if staged_at.is_some() {
        std::collections::BTreeMap::new()
    } else {
        binds
    };
    let session = match state.service.identify(token) {
        Ok((session, _)) => session,
        Err(e) => return error_response(client, &e, None),
    };
    let sent_as = query.request_id.clone().map(|id| (session, id));
    // Before the statement waits, so that it can be cancelled meanwhile.
    let mut admitted = match state.service.admit(token, query.request_id.as_deref()) {
        Ok(admitted) => admitted,
        Err(e) => return error_response(client, &e, None),
    };
    // Not once the server is stopping: it takes no connection to be asked on.
    let detaches = async_exec && !describe_only && !moves_files && !state.held.is_stopping();
    let open = state.open.statement(&sql);
    let request = run::Request {
        token: token.to_string(),
        sql,
        binds,
        staged_at,
        describe_only,
        parameters: wire::parameter_texts(&sent),
        bytes,
    };
    let (query_id, user) = (admitted.query_id().to_string(), admitted.user().to_string());
    if let Some(first) = ran_before(&state.held, sent_as.as_ref(), &query_id, &query, &request) {
        drop((admitted, open));
        return resent(&state, client, token, &first, detaches, async_exec).await;
    }
    if !describe_only {
        state
            .service
            .cancel_ahead(token, &mut admitted, &request.sql);
    }
    if detaches {
        admitted.detach();
    }
    let mut statement = Box::pin(run::statement(
        state.service.clone(),
        open,
        admitted,
        request,
    ));
    let (running, waiter) = state.held.add(&query_id, user);
    // Its first poll, where it takes its place in its session, is here.
    let first = poll_fn(|context| Poll::Ready(statement.as_mut().poll(context))).await;
    // A task of its own: a client that goes away can send the request again.
    let held = state.held.clone();
    let (service, sender, id) = (state.service.clone(), token.to_string(), query_id.clone());
    tokio::spawn(async move {
        let outcome = match first {
            Poll::Ready(outcome) => outcome,
            Poll::Pending => statement.await,
        };
        if let Some(sent_as) = sent_as {
            settle(&held, &sent_as, &id, describe_only, &outcome);
        }
        if let Err(e) = &outcome {
            service.failed_unrun(&sender, &id, &e.error);
        }
        let failed = outcome.is_err();
        let response = response_of(client, &headers, describe_only, always_transfers, outcome);
        running.ended(Answer::of(response).await, failed);
    });
    if detaches {
        waiter.detach();
        return held::in_progress(&query_id);
    }
    waited(&state, client, waiter, &query_id, async_exec).await
}

/// The answer to the request whose statement `waiter` waits for.
async fn waited(
    state: &AppState,
    client: Client,
    waiter: Waiter,
    query_id: &str,
    async_exec: bool,
) -> Response {
    let gone = || error_response(client, &SfError::internal("statement task failed"), None);
    match waiter.answer(Some(state.held.within())).await {
        Ok(answer) => {
            waiter.delivered();
            answer.unwrap_or_else(gone)
        }
        // A request that asked not to wait and wasn't detached, and every request once
        // the server is stopping, is answered when its statement has ended.
        Err(Elapsed) if async_exec || state.held.is_stopping() => {
            let answer = waiter.answer(None).await.ok().flatten();
            waiter.delivered();
            answer.unwrap_or_else(gone)
        }
        Err(Elapsed) => held::in_progress(query_id),
    }
}

/// Notes what became of the statement `id` that `request` ran, for one that is sent again.
fn settle(
    held: &Held,
    request: &held::Request,
    id: &str,
    describe_only: bool,
    outcome: &Result<QueryOutcome, QueryError>,
) {
    if can_run_again(describe_only, outcome) {
        held.forget(request);
    } else if outcome.as_ref().is_err_and(|failed| !failed.after_others) {
        held.failed(request, id);
    }
}

/// Whether a request whose statement ended with `outcome` changed nothing that running it
/// again would change twice: it only described, it moves files, or it never ran.
fn can_run_again(describe_only: bool, outcome: &Result<QueryOutcome, QueryError>) -> bool {
    match outcome {
        Ok(out) => describe_only || out.transfer.is_some(),
        Err(e) => ["SNOWMOCK-0003", "390111"].contains(&e.error.code.as_str()),
    }
}

/// The statement that `sent_as` ran before, if nothing is to run now.
fn ran_before(
    held: &Held,
    sent_as: Option<&held::Request>,
    query_id: &str,
    query: &QueryQuery,
    request: &run::Request,
) -> Option<String> {
    held.claim(sent_as?, query_id, query.is_resent(), content_of(request))
}

/// A hash of what a request asks to run: its statement and its binds.
fn content_of(request: &run::Request) -> u64 {
    let mut hasher = DefaultHasher::new();
    (&request.sql, &request.staged_at, request.describe_only).hash(&mut hasher);
    for (position, bind) in &request.binds {
        (position, &bind.bind_type, &bind.value, &bind.array).hash(&mut hasher);
    }
    hasher.finish()
}

/// The answer to a request that was sent before and ran `query_id`: nothing runs.
async fn resent(
    state: &AppState,
    client: Client,
    token: &str,
    query_id: &str,
    detaches: bool,
    async_exec: bool,
) -> Response {
    if detaches && let Ok(Some(QueryStatus::Running)) = state.service.query_status(token, query_id)
    {
        return held::in_progress(query_id);
    }
    let limit = (!async_exec && !state.held.is_stopping()).then(|| state.held.within());
    if let Ok((_, user)) = state.service.identify(token)
        && let Some(answer) = state.held.answer(query_id, &user, limit).await
    {
        return answer;
    }
    // Another statement of the session can keep the result waiting.
    let result = state.service.result_when_free(token, query_id);
    let result = match limit {
        Some(limit) => match tokio::time::timeout(limit.max(held::LEAST_HELD), result).await {
            Ok(result) => result,
            Err(_) => return held::in_progress(query_id),
        },
        None => result.await,
    };
    match result {
        Ok(out) => Json(Envelope::ok(wire::query_response(&out))).into_response(),
        Err(e) => {
            let failed = matches!(
                state.service.query_status(token, query_id),
                Ok(Some(QueryStatus::Failed(_)))
            );
            // The statement's own error, or that of the session.
            if failed || e.error.code == "390111" {
                return error_response(client, &e.error, e.query_id);
            }
            let error = SfError::new(
                "SNOWMOCK-0005",
                "55000",
                "this request has run its statement before, whose result isn't kept: it \
                 isn't run again",
            );
            error_response(client, &error, Some(query_id.to_string()))
        }
    }
}

/// The answer to a query request whose statement ended with `outcome`.
fn response_of(
    client: Client,
    headers: &HeaderMap,
    describe_only: bool,
    always_transfers: bool,
    outcome: Result<QueryOutcome, QueryError>,
) -> Response {
    match outcome {
        Ok(out) => {
            // Partition pruning, as a query profile would show it (absent when no table was read).
            tracing::info!(
                query_id = %out.query_id,
                rows = out.rows.len(),
                partitions_scanned = out.scan.map(|s| s.partitions_scanned),
                partitions_total = out.scan.map(|s| s.partitions_total),
                describe_only,
                "query ok"
            );
            // A PUT or a GET: the driver transfers to or from this server,
            // at the address it reached it by.
            let transfer = out.transfer.as_ref().filter(|transfer| match transfer {
                Transfer::Upload(_) => true,
                Transfer::Download(download) => !download.files.is_empty() || always_transfers,
            });
            let Some(transfer) = transfer else {
                return Json(Envelope::ok(wire::query_response(&out))).into_response();
            };
            let base = match base_url(headers) {
                Ok(base) => base,
                Err(e) => return error_response(client, &e, Some(out.query_id)),
            };
            match transfer {
                Transfer::Upload(upload) => Json(Envelope::ok(wire::upload_response(
                    &out, upload, &base, client,
                )))
                .into_response(),
                Transfer::Download(download) => Json(Envelope::ok(wire::download_response(
                    &out, download, &base, client,
                )))
                .into_response(),
            }
        }
        Err(e) => {
            tracing::info!(code = %e.error.code, query_id = ?e.query_id, "query failed");
            error_response(client, &e.error, e.query_id)
        }
    }
}

/// The body of an abort by request id. Drivers also send the statement's text.
#[derive(Debug, Deserialize)]
struct AbortRequest {
    #[serde(rename = "requestId")]
    request_id: String,
}

/// `POST /queries/v1/abort-request`: cancels what the session sent with a request id.
/// A driver sends this while it waits for that request, and has no query id yet.
pub(crate) async fn abort_request(
    State(state): State<AppState>,
    client: Client,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let aborted = session_token(&headers).and_then(|token| {
        let body = body.map_err(|e| unread(&e))?;
        let request: AbortRequest = parse_body(&body)?;
        state.service.abort_request(token, &request.request_id)
    });
    abort_response(client, aborted)
}

/// `POST /queries/{id}/abort-request`: cancels a statement by its query id.
pub(crate) async fn abort_query(
    State(state): State<AppState>,
    Path(id): Path<String>,
    client: Client,
    headers: HeaderMap,
) -> Response {
    let aborted = session_token(&headers).and_then(|t| state.service.abort_query(t, &id));
    abort_response(client, aborted)
}

fn abort_response(client: Client, aborted: snowmock_core::SfResult<bool>) -> Response {
    match aborted {
        Ok(true) => Json(Envelope::empty_ok()).into_response(),
        // The text of `SYSTEM$CANCEL_QUERY`; the code of this response isn't recorded.
        Ok(false) => error_response(
            client,
            &SfError::new(
                "000605",
                "01000",
                "Identified SQL statement is not currently executing.",
            ),
            None,
        ),
        Err(e) => error_response(client, &e, None),
    }
}

/// `GET /monitoring/queries/{id}`: whether a statement runs, or how it ended.
/// Drivers ask after an asynchronous one.
pub(crate) async fn query_status(
    State(state): State<AppState>,
    Path(id): Path<String>,
    client: Client,
    headers: HeaderMap,
) -> Response {
    let mut sql_state = None;
    let status = session_token(&headers).and_then(|t| state.service.query_status(t, &id));
    let queries = match status {
        Ok(None) => vec![],
        Ok(Some(QueryStatus::Running)) => vec![json!({"id": id, "status": "RUNNING"})],
        Ok(Some(QueryStatus::Succeeded)) => vec![json!({"id": id, "status": "SUCCESS"})],
        Ok(Some(QueryStatus::Failed(error))) => {
            sql_state = Some(error.sqlstate.clone());
            // The Python connector reads the code as a number.
            let (code, message) = match error.code.parse::<u32>() {
                Ok(code) => (code, error.message),
                Err(_) => (13, format!("{}: {}", error.code, error.message)),
            };
            vec![json!({
                "id": id,
                "status": "FAILED_WITH_ERROR",
                "errorCode": format!("{code:06}"),
                "errorMessage": message,
            })]
        }
        Err(e) => return error_response(client, &e, None),
    };
    Json(Envelope::ok(
        json!({ "queries": queries, "sqlState": sql_state }),
    ))
    .into_response()
}

/// `GET /queries/{id}/result`: the result of an earlier statement, which a
/// driver fetches by its id. It is answered like the statement was.
pub(crate) async fn query_result(
    State(state): State<AppState>,
    Path(id): Path<String>,
    client: Client,
    headers: HeaderMap,
) -> Response {
    let token = match session_token(&headers) {
        Ok(token) => token.to_string(),
        Err(e) => return error_response(client, &e, None),
    };
    // One that was answered as still running.
    if let Ok(user) = state.service.identify(&token).map(|(_, user)| user)
        && let Some(answer) = state
            .held
            .answer(&id, &user, Some(state.held.within()))
            .await
    {
        return answer;
    }
    // It waits while a statement of the session runs.
    match state.service.result_when_free(&token, &id).await {
        Ok(out) => Json(Envelope::ok(wire::query_response(&out))).into_response(),
        Err(e) => error_response(client, &e.error, e.query_id),
    }
}

/// `POST /session/heartbeat`
pub(crate) async fn heartbeat(
    State(state): State<AppState>,
    client: Client,
    headers: HeaderMap,
) -> Response {
    match session_token(&headers).and_then(|t| state.service.heartbeat(t)) {
        Ok(()) => Json(Envelope::empty_ok()).into_response(),
        Err(e) => error_response(client, &e, None),
    }
}

/// Query string of `POST /session`.
#[derive(Debug, Deserialize)]
pub(crate) struct SessionQuery {
    #[serde(default)]
    delete: bool,
}

/// `POST /session?delete=true` closes the session.
pub(crate) async fn session(
    State(state): State<AppState>,
    Query(q): Query<SessionQuery>,
    client: Client,
    headers: HeaderMap,
) -> Response {
    if !q.delete {
        return error_response(
            client,
            &SfError::not_supported("POST /session without delete=true"),
            None,
        );
    }
    let token = match session_token(&headers) {
        Ok(token) => token.to_string(),
        Err(e) => return error_response(client, &e, None),
    };
    // Nobody waits for a statement that was sent asynchronously, and neither does the
    // client that logs out.
    let mut detached = false;
    if let Ok((session, _)) = state.service.identify(&token) {
        state.held.forget_session(session);
        detached = state.service.runs_detached(session);
    }
    // It waits for a running statement, and removes files.
    let service = state.service.clone();
    // Its open transaction is undone.
    let open = state.open.statement("ROLLBACK");
    let mut closed = Box::pin(async move {
        let _open = open;
        let Some(closing) = service.closing(&token).await? else {
            return Ok(());
        };
        tokio::task::spawn_blocking(move || service.end(closing))
            .await
            .unwrap_or_else(|e| Err(SfError::internal(format!("closing a session: {e}"))))
    });
    // Its first poll, where the session stops being one, is here.
    let first = poll_fn(|context| Poll::Ready(closed.as_mut().poll(context))).await;
    // A task of its own: a session that is taken out is also ended when the client gives
    // the request up.
    let closed = tokio::spawn(async move {
        match first {
            Poll::Ready(closed) => closed,
            Poll::Pending => closed.await,
        }
    });
    if detached {
        return Json(Envelope::empty_ok()).into_response();
    }
    match closed
        .await
        .unwrap_or_else(|e| Err(SfError::internal(format!("closing a session: {e}"))))
    {
        Ok(()) => Json(Envelope::empty_ok()).into_response(),
        Err(e) => error_response(client, &e, None),
    }
}

/// `POST /telemetry/send`: drivers report client-side telemetry here. Accepted and dropped.
pub(crate) async fn telemetry() -> Response {
    Json(Envelope::empty_ok()).into_response()
}
