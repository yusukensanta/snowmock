//! The snowmock HTTP server.
//!
//! Serves the Snowflake driver endpoints (see [`snowmock_protocol`] for the
//! wire format) plus `/healthz`. All the logic lives in [`snowmock_service`];
//! this crate only translates between HTTP and the service.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::DefaultBodyLimit;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Serialize;
use snowmock_core::SystemClock;
use snowmock_service::Service;
use tokio::sync::Notify;
use tower_http::decompression::RequestDecompressionLayer;
use tower_http::trace::TraceLayer;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::filter::{LevelFilter, ParseError};

use held::Held;
use open::Open;

mod client;
pub mod config;
mod go_names;
mod held;
#[cfg(test)]
mod held_tests;
mod open;
#[cfg(test)]
mod queue_tests;
mod rest;
mod rest_objects;
mod routes;
mod run;
mod storage;
mod wire;

pub use config::Config;

/// Version of this build, from `Cargo.toml`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Serialize)]
struct Health {
    status: &'static str,
    version: &'static str,
}

async fn healthz() -> Json<Health> {
    Json(Health {
        status: "ok",
        version: VERSION,
    })
}

/// Libraries whose debug lines repeat statements, secrets and literals
/// included: the parser its whole text, the engine its plans.
const QUOTING_TARGETS: [&str; 2] = ["sqlparser", "datafusion"];

/// The log filter of `spec` (`--log`). The `QUOTING_TARGETS` are at `warn` at
/// most, unless `spec` names them.
///
/// # Errors
/// When `spec` is not in the syntax of [`EnvFilter`].
pub fn log_filter(spec: &str) -> Result<EnvFilter, ParseError> {
    let mut filter = EnvFilter::try_new(spec)?;
    // One that lets nothing below `warn` through needs no cap, and a cap would
    // make those targets louder than asked.
    if filter
        .max_level_hint()
        .is_some_and(|l| l <= LevelFilter::WARN)
    {
        return Ok(filter);
    }
    for target in QUOTING_TARGETS {
        let named = spec
            .split(',')
            .any(|d| d.split('=').next().map(str::trim) == Some(target));
        if !named {
            filter = filter.add_directive(format!("{target}=warn").parse()?);
        }
    }
    Ok(filter)
}

/// The most bytes that the body of a statement may have, once decompressed. The
/// text of a large `INSERT` has megabytes, but as nobody is logged in yet while
/// the body is read, there has to be an end (#958).
pub(crate) const MAX_STATEMENT_BODY: usize = 64 * 1024 * 1024;

/// Builds the HTTP router around `service`. Kept separate from [`serve`] so
/// tests can call it without binding a port.
pub fn router(service: Arc<Service>) -> Router {
    router_with(service, Open::default(), Held::new(held::ANSWER_WITHIN))
}

/// Ends the statements that have run past their timeout.
async fn expire_statements(service: Arc<Service>) {
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    loop {
        tick.tick().await;
        service.expire_statements();
    }
}

/// [`router`], which holds a request for `within`.
#[cfg(test)]
fn router_answering_within(service: Arc<Service>, within: Duration) -> Router {
    router_with(service, Open::default(), Held::new(within))
}

/// [`router`], which counts the statements it runs in `open`.
fn router_with(service: Arc<Service>, open: Open, held: Held) -> Router {
    let state = routes::AppState {
        service,
        open,
        held,
    };
    // Uploads of staged files: as large as the file is, and stored as sent.
    let storage = Router::new()
        .route(
            &format!("{}/{{*key}}", wire::STORAGE_PATH),
            axum::routing::put(storage::put)
                .head(storage::head)
                .get(storage::get),
        )
        .layer(DefaultBodyLimit::disable())
        .with_state(state.clone());
    let query = post(routes::query).layer(DefaultBodyLimit::max(MAX_STATEMENT_BODY));
    Router::new()
        .route("/healthz", get(healthz))
        .route("/session/v1/login-request", post(routes::login))
        .route("/queries/v1/query-request", query)
        .route("/queries/{id}/result", get(routes::query_result))
        .route("/queries/v1/abort-request", post(routes::abort_request))
        .route("/queries/{id}/abort-request", post(routes::abort_query))
        .route("/monitoring/queries/{id}", get(routes::query_status))
        // The Python connector 5 asks with two slashes.
        .route("/monitoring/queries//{id}", get(routes::query_status))
        .route("/session/heartbeat", post(routes::heartbeat))
        .route("/session", post(routes::session))
        .route("/telemetry/send", post(routes::telemetry))
        .route(
            "/api/v2/{*path}",
            get(rest::get).post(rest::post).delete(rest_objects::delete),
        )
        .with_state(state)
        // Drivers gzip every request body.
        .layer(RequestDecompressionLayer::new())
        .merge(storage)
        .layer(TraceLayer::new_for_http())
}

/// File name of the metadata database inside `--data-dir`.
pub const METADATA_FILE: &str = "metadata.sqlite3";

/// Opens the metadata store: SQLite inside `data_dir` when one is given (so
/// objects survive restarts), otherwise in memory.
///
/// # Errors
/// When the directory cannot be created or the database cannot be opened.
pub fn open_catalog(
    data_dir: Option<&std::path::Path>,
) -> anyhow::Result<Arc<dyn snowmock_catalog::MetadataStore>> {
    Ok(match data_dir {
        Some(dir) => {
            std::fs::create_dir_all(dir)?;
            let path = dir.join(METADATA_FILE);
            tracing::info!(path = %path.display(), "using persistent metadata store");
            Arc::new(
                snowmock_catalog::SqliteStore::open(&path).map_err(|e| anyhow::anyhow!("{e}"))?,
            )
        }
        None => Arc::new(snowmock_catalog::MemoryStore::default()),
    })
}

/// Binds to `addr` and serves until Ctrl-C or SIGTERM. Metadata and table data
/// (Parquet micro-partitions under `partitions/`) live in `data_dir` when
/// given, otherwise in memory.
///
/// Statements that are open then have the time `wait` to end. The others go on in their
/// threads when this returns, so the caller has to end the process without waiting for
/// those. What a statement changed until then stays: all of it or nothing for one that
/// writes one table once, and some of it for others (`docs/internals/micro-partitions.md`).
pub async fn serve(
    addr: SocketAddr,
    data_dir: Option<&std::path::Path>,
    wait: Duration,
    max_staged_file_size: u64,
    answer_within: Duration,
) -> anyhow::Result<()> {
    let storage = match data_dir {
        Some(dir) => {
            snowmock_storage::PartitionStore::local(dir).map_err(|e| anyhow::anyhow!("{e}"))?
        }
        None => snowmock_storage::PartitionStore::in_memory(),
    };
    let service = Arc::new(
        Service::with_storage(Arc::new(SystemClock), open_catalog(data_dir)?, storage)
            .with_max_staged_file_size(max_staged_file_size),
    );
    service.check_data().map_err(|e| anyhow::anyhow!("{e}"))?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!(address = %listener.local_addr()?, version = VERSION, "snowmock listening");
    let open = Open::default();
    // Ends with the runtime.
    tokio::spawn(expire_statements(Arc::clone(&service)));
    let held = Held::new(answer_within);
    let app = router_with(service, open.clone(), held.clone())
        .into_make_service_with_connect_info::<std::net::SocketAddr>();
    let stopping = Arc::new(Notify::new());
    let signal = {
        let stopping = Arc::clone(&stopping);
        async move {
            shutdown_signal().await;
            held.stop();
            stopping.notify_one();
        }
    };
    let ended = async {
        axum::serve(listener, app)
            .with_graceful_shutdown(signal)
            .await?;
        // Those whose clients have gone.
        open.none_left().await;
        anyhow::Ok(())
    };
    let too_late = async {
        stopping.notified().await;
        tokio::time::sleep(wait).await;
    };
    tokio::select! {
        ended = ended => ended?,
        () = too_late => {
            let statements = open.words();
            if statements.is_empty() {
                tracing::warn!("connections were still open at the end of the wait");
            } else {
                tracing::warn!(
                    count = statements.len(),
                    statements = %statements.join(", "),
                    waited_seconds = wait.as_secs(),
                    "statements cut off"
                );
            }
        }
    }
    tracing::info!("snowmock stopped");
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::io::Write as _;

    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt;
    use serde_json::{Value, json};
    use snowmock_core::{Timestamp, VirtualClock};
    use tower::ServiceExt;

    fn app() -> Router {
        let clock = VirtualClock::starting_at(Timestamp::from_micros(1_700_000_000_000_000));
        router(Arc::new(Service::new(Arc::new(clock))))
    }

    /// Sends a request the way the Node.js driver does: gzip-compressed JSON.
    async fn call(app: &Router, uri: &str, token: Option<&str>, body: Option<Value>) -> Value {
        let mut req = Request::post(uri).header("Accept", "application/json");
        if let Some(t) = token {
            req = req.header("Authorization", format!("Snowflake Token=\"{t}\""));
        }
        let body = match body {
            Some(b) => {
                let mut gz =
                    flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
                gz.write_all(b.to_string().as_bytes()).unwrap();
                req = req
                    .header("Content-Type", "application/json")
                    .header("Content-Encoding", "gzip");
                Body::from(gz.finish().unwrap())
            }
            None => Body::empty(),
        };
        let res = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn login(app: &Router) -> String {
        let res = call(
            app,
            "/session/v1/login-request?requestId=1&databaseName=analytics",
            None,
            Some(json!({"data": {
                "CLIENT_APP_ID": "JavaScript", "CLIENT_APP_VERSION": "3.4.1",
                "ACCOUNT_NAME": "acme", "LOGIN_NAME": "alice", "PASSWORD": "x"
            }})),
        )
        .await;
        assert_eq!(res["success"], true, "{res}");
        // ANALYTICS does not exist yet, so like Snowflake there is no current database.
        assert_eq!(res["data"]["sessionInfo"]["databaseName"], Value::Null);
        res["data"]["token"].as_str().unwrap().to_string()
    }

    /// The body of a request may have more than the 2 MB that axum allows, and
    /// past the server's own limit the client is told (#958).
    #[tokio::test]
    async fn a_statement_of_several_megabytes_runs() {
        let app = app();
        let token = login(&app).await;
        let run = async |characters: usize| {
            let sql = format!("select length('{}') as n", "x".repeat(characters));
            let body = Some(json!({ "sqlText": sql }));
            call(&app, "/queries/v1/query-request", Some(&token), body).await
        };
        let res = run(3_000_000).await;
        assert_eq!(res["data"]["rowset"], json!([["3000000"]]), "{res}");
        let res = run(MAX_STATEMENT_BODY).await;
        assert_eq!(res["success"], false);
        assert_eq!(res["code"], "SNOWMOCK-0001", "{res}");
        assert!(res["message"].as_str().unwrap().contains("64 MB"), "{res}");
    }

    #[tokio::test]
    async fn healthz_reports_ok_and_version() {
        let response = app()
            .oneshot(Request::get("/healthz").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["status"], "ok");
        assert_eq!(json["version"], VERSION);
    }

    /// The value of the named parameter in a response's `data.parameters`.
    fn parameter<'a>(res: &'a Value, name: &str) -> Option<&'a Value> {
        res["data"]["parameters"]
            .as_array()?
            .iter()
            .find(|p| p["name"] == name)
            .map(|p| &p["value"])
    }

    #[tokio::test]
    async fn reports_snowflakes_stage_binding_threshold() {
        // Drivers upload array binds of this many cells to a stage (#91). They
        // read it at login and, for Node, again from every query response.
        let app = app();
        let res = call(
            &app,
            "/session/v1/login-request?requestId=1",
            None,
            Some(json!({"data": {"LOGIN_NAME": "alice", "PASSWORD": "x"}})),
        )
        .await;
        let threshold = json!(65280);
        assert_eq!(
            parameter(&res, "CLIENT_STAGE_ARRAY_BINDING_THRESHOLD"),
            Some(&threshold),
            "{res}"
        );

        let token = res["data"]["token"].as_str().unwrap().to_string();
        let res = call(
            &app,
            "/queries/v1/query-request?requestId=2",
            Some(&token),
            Some(json!({"sqlText": "select 1"})),
        )
        .await;
        assert_eq!(
            parameter(&res, "CLIENT_STAGE_ARRAY_BINDING_THRESHOLD"),
            Some(&threshold),
            "{res}"
        );
    }

    #[tokio::test]
    async fn login_select_one_and_close() {
        let app = app();
        let token = login(&app).await;

        let res = call(
            &app,
            "/queries/v1/query-request?requestId=2",
            Some(&token),
            Some(json!({"sqlText": "select 1", "disableOfflineChunks": false})),
        )
        .await;
        assert_eq!(res["success"], true, "{res}");
        assert_eq!(res["data"]["rowset"], json!([["1"]]));
        assert_eq!(res["data"]["rowtype"][0]["type"], "fixed");
        assert_eq!(res["data"]["rowtype"][0]["name"], "1");
        assert_eq!(res["data"]["statementTypeId"], 4096);
        assert_eq!(res["data"]["sendResultTime"], 1_700_000_000_000_i64);

        let res = call(&app, "/session/heartbeat", Some(&token), None).await;
        assert_eq!(res["success"], true);
        let res = call(&app, "/session?delete=true&requestId=3", Some(&token), None).await;
        assert_eq!(res["success"], true);

        let res = call(
            &app,
            "/queries/v1/query-request",
            Some(&token),
            Some(json!({"sqlText": "select 1"})),
        )
        .await;
        assert_eq!(res["success"], false);
        assert_eq!(res["code"], "390111");
    }

    async fn get_json(app: &Router, uri: &str, token: &str) -> Value {
        let request = Request::get(uri)
            .header("Authorization", format!("Snowflake Token=\"{token}\""))
            .body(Body::empty())
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn the_result_of_an_old_statement() {
        let app = app();
        let token = login(&app).await;
        let other = login(&app).await;
        let mut ids = Vec::new();
        for text in ["select 7 as n", "select 1/0"] {
            let body = Some(json!({"sqlText": text}));
            let res = call(&app, "/queries/v1/query-request", Some(&token), body).await;
            ids.push(res["data"]["queryId"].as_str().unwrap().to_string());
        }
        let res = get_json(&app, &format!("/queries/{}/result", ids[0]), &other).await;
        assert_eq!(res["success"], true, "{res}");
        assert_eq!(res["data"]["queryId"], ids[0].as_str(), "{res}");
        assert_eq!(res["data"]["rowtype"][0]["name"], "N", "{res}");
        assert_eq!(res["data"]["rowset"], json!([["7"]]), "{res}");
        for token in [&token, &other] {
            let res = get_json(&app, &format!("/queries/{}/result", ids[1]), token).await;
            assert_eq!(res["success"], false, "{res}");
        }
        let failed = get_json(&app, &format!("/queries/{}/result", ids[1]), &token).await;
        assert_eq!(failed["code"], "100051", "{failed}");
        let unknown = "01234567-89ab-cdef-0123-456789abcdef";
        let res = get_json(&app, &format!("/queries/{unknown}/result"), &token).await;
        assert_eq!(res["code"], "000709", "{res}");
        // Also from another session, a result that wasn't kept isn't "not found".
        for text in ["create database d", "create stage d.public.s"] {
            sql(&app, &token, text).await;
        }
        let request = Request::post("/queries/v1/query-request")
            .header("Authorization", format!("Snowflake Token=\"{token}\""))
            .header("Host", "localhost")
            .body(Body::from(
                json!({"sqlText": "put file:///tmp/a.csv @d.public.s"}).to_string(),
            ))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let put: Value = serde_json::from_slice(&bytes).unwrap();
        let id = put["data"]["queryId"].as_str().unwrap().to_string();
        let res = get_json(&app, &format!("/queries/{id}/result"), &other).await;
        assert_eq!(res["code"], "SNOWMOCK-0001", "{res}");
        // The connector 5 asks for a status with two slashes.
        let res = get_json(&app, &format!("/monitoring/queries//{}", ids[0]), &token).await;
        assert_eq!(res["data"]["queries"][0]["status"], "SUCCESS", "{res}");
    }

    #[tokio::test]
    async fn the_status_of_a_statement() {
        let app = app();
        let token = login(&app).await;
        let other = login(&app).await;
        let mut ids = Vec::new();
        for sql in ["select 1", "select 1/0"] {
            let res = call(
                &app,
                "/queries/v1/query-request",
                Some(&token),
                Some(json!({"sqlText": sql})),
            )
            .await;
            ids.push(res["data"]["queryId"].as_str().unwrap().to_string());
        }
        // Also from another session of the same user.
        for token in [&token, &other] {
            let res = get_json(&app, &format!("/monitoring/queries/{}", ids[0]), token).await;
            assert_eq!(res["data"]["queries"][0]["status"], "SUCCESS", "{res}");
            let res = get_json(&app, &format!("/monitoring/queries/{}", ids[1]), token).await;
            assert_eq!(
                res["data"]["queries"][0]["status"], "FAILED_WITH_ERROR",
                "{res}"
            );
        }
        let failed = get_json(&app, &format!("/monitoring/queries/{}", ids[1]), &token).await;
        assert_eq!(
            failed["data"]["queries"][0]["errorCode"], "100051",
            "{failed}"
        );
        assert_eq!(failed["data"]["sqlState"], "22012", "{failed}");
        let unknown = "01234567-89ab-cdef-0123-456789abcdef";
        let res = get_json(&app, &format!("/monitoring/queries/{unknown}"), &token).await;
        assert_eq!(res["data"]["queries"], json!([]), "{res}");
    }

    #[tokio::test]
    async fn literal_metadata_matches_snowflake() {
        // Recorded from Snowflake with the Python connector (#93).
        let app = app();
        let token = login(&app).await;
        let res = call(
            &app,
            "/queries/v1/query-request",
            Some(&token),
            Some(json!({"sqlText": "select 1, -2.50, 'ab', true, null, 1.5e3"})),
        )
        .await;
        assert_eq!(res["success"], true, "{res}");
        assert_eq!(
            res["data"]["rowset"],
            json!([["1", "-2.5", "ab", "1", null, "1500"]])
        );
        let rowtype = res["data"]["rowtype"].as_array().unwrap();
        let summary: Vec<Value> = rowtype
            .iter()
            .map(|c| {
                json!([
                    c["name"],
                    c["type"],
                    c["precision"],
                    c["scale"],
                    c["length"],
                    c["nullable"]
                ])
            })
            .collect();
        assert_eq!(
            summary,
            [
                json!(["1", "fixed", 1, 0, null, false]),
                json!(["-2.50", "fixed", 2, 1, null, false]),
                json!(["'AB'", "text", null, null, 2, false]),
                json!(["TRUE", "boolean", null, null, null, true]),
                json!(["NULL", "text", null, null, 0, true]),
                json!(["1.5E3", "fixed", 4, 0, null, false]),
            ]
        );
    }

    #[tokio::test]
    async fn sql_errors_come_back_as_failed_envelopes() {
        let app = app();
        let token = login(&app).await;
        let res = call(
            &app,
            "/queries/v1/query-request",
            Some(&token),
            Some(json!({"sqlText": "show databases history"})),
        )
        .await;
        assert_eq!(res["success"], false);
        assert_eq!(res["code"], "SNOWMOCK-0001");
        assert_eq!(res["data"]["sqlState"], "0A000");
        assert!(res["data"]["queryId"].is_string());
    }

    async fn sql(app: &Router, token: &str, text: &str) -> Value {
        let res = call(
            app,
            "/queries/v1/query-request",
            Some(token),
            Some(json!({"sqlText": text})),
        )
        .await;
        assert_eq!(res["success"], true, "{text}: {res}");
        res
    }

    #[tokio::test]
    async fn ddl_and_show_on_the_wire() {
        let app = app();
        let token = login(&app).await;
        let res = sql(&app, &token, "create database analytics").await;
        assert_eq!(res["data"]["statementTypeId"], 0x6100);
        assert_eq!(res["data"]["rowtype"][0]["name"], "status");
        assert_eq!(
            res["data"]["rowset"],
            json!([["Database ANALYTICS successfully created."]])
        );
        assert_eq!(res["data"]["finalDatabaseName"], "ANALYTICS");
        assert_eq!(res["data"]["finalSchemaName"], "PUBLIC");

        let res = sql(&app, &token, "show databases").await;
        assert_eq!(res["data"]["statementTypeId"], 0x4400);
        assert_eq!(res["data"]["rowtype"][0]["name"], "created_on");
        assert_eq!(res["data"]["rowtype"][0]["type"], "timestamp_ltz");
        assert_eq!(res["data"]["rowtype"][0]["scale"], 3);
        // Seconds since the epoch with milliseconds (the test clock's start).
        assert_eq!(res["data"]["rowset"][0][0], "1700000000.000");
        assert_eq!(res["data"]["rowset"][0][1], "ANALYTICS");
    }

    /// The `TIMEZONE` a response's `parameters` list reports.
    fn reported_time_zone(res: &Value) -> Value {
        reported(res, "TIMEZONE")
    }

    fn reported(res: &Value, name: &str) -> Value {
        res["data"]["parameters"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == name)
            .map_or(Value::Null, |p| p["value"].clone())
    }

    // Drivers render TIMESTAMP_LTZ in the time zone the response reports
    // (recorded, #103: with TIMEZONE=Asia/Tokyo sent at login, LTZ values come
    // back in Asia/Tokyo).
    #[tokio::test]
    async fn responses_report_the_session_time_zone() {
        let app = app();
        let login = |params: Value| {
            let app = app.clone();
            async move {
                call(
                    &app,
                    "/session/v1/login-request?requestId=1",
                    None,
                    Some(json!({"data": {
                        "LOGIN_NAME": "alice", "PASSWORD": "x",
                        "SESSION_PARAMETERS": params
                    }})),
                )
                .await
            }
        };
        for (params, expected) in [
            (json!({"timezone": "Asia/Tokyo"}), "Asia/Tokyo"),
            (json!({"TIMEZONE": "UTC"}), "UTC"),
            (json!({}), "America/Los_Angeles"),
        ] {
            let res = login(params.clone()).await;
            assert_eq!(res["success"], true, "{res}");
            assert_eq!(reported_time_zone(&res), expected, "login {params}");
            let token = res["data"]["token"].as_str().unwrap().to_string();
            let res = sql(&app, &token, "select 1").await;
            assert_eq!(reported_time_zone(&res), expected, "query {params}");
            // The response to ALTER SESSION already reports the new zone
            // (recorded, #255).
            let res = sql(&app, &token, "alter session set timezone = 'Asia/Kolkata'").await;
            assert_eq!(reported_time_zone(&res), "Asia/Kolkata", "{res}");
            let res = sql(&app, &token, "alter session unset timezone").await;
            assert_eq!(reported_time_zone(&res), "America/Los_Angeles", "{res}");
            assert_eq!(reported(&res, "DATE_OUTPUT_FORMAT"), "YYYY-MM-DD");
            assert_eq!(reported(&res, "TIMESTAMP_LTZ_OUTPUT_FORMAT"), "");
            let res = sql(
                &app,
                &token,
                "alter session set date_output_format = 'DD/MM'",
            )
            .await;
            assert_eq!(reported(&res, "DATE_OUTPUT_FORMAT"), "DD/MM");
        }
    }

    #[tokio::test]
    async fn responses_report_the_session_s_autocommit() {
        async fn answer(app: &Router, client: &str, token: &str, uri: &str, body: Value) -> Value {
            let req = Request::post(uri)
                .header("User-Agent", client)
                .header("Authorization", format!("Snowflake Token=\"{token}\""))
                .body(Body::from(body.to_string()))
                .unwrap();
            let res = app.clone().oneshot(req).await.unwrap();
            let body = res.into_body().collect().await.unwrap().to_bytes();
            serde_json::from_slice(&body).unwrap()
        }
        let autocommit = |res: &Value| {
            let parameters = res["data"]["parameters"].as_array().unwrap();
            let found = parameters.iter().find(|p| p["name"] == "AUTOCOMMIT");
            found.map_or(Value::Null, |p| p["value"].clone())
        };
        let app = app();
        let clients = [
            "JDBC/4.4.2 (Linux 6.8) JAVA/21.0.2",
            "PythonConnector/4.8.1 (Linux-6.8) CPython/3.12.3",
            "PythonConnector/5.4.0 (Linux-6.8) CPython/3.12.3",
            "Go/2.4.0 (linux-amd64) gc/go1.25",
            "JavaScript/3.5.0 (linux-6.8) NodeJS/22.0.0",
        ];
        let cases = [(json!({}), true), (json!({"AUTOCOMMIT": false}), false)];
        for (client, (sent, expected)) in clients
            .into_iter()
            .flat_map(|client| cases.clone().map(|case| (client, case)))
        {
            let login = json!({"data": {
                "LOGIN_NAME": "alice", "PASSWORD": "x", "SESSION_PARAMETERS": sent
            }});
            let uri = "/session/v1/login-request?requestId=1";
            let res = answer(&app, client, "", uri, login).await;
            // A boolean: the driver casts it to one.
            assert_eq!(autocommit(&res), expected, "{res}");
            let token = res["data"]["token"].as_str().unwrap().to_string();
            let uri = "/queries/v1/query-request?requestId=1";
            for (text, expected) in [
                ("select 1", expected),
                ("alter session set autocommit = false", false),
                ("alter session set autocommit = true", true),
            ] {
                let body = json!({"sqlText": text});
                let res = answer(&app, client, &token, uri, body).await;
                assert_eq!(autocommit(&res), expected, "{client} {text}: {res}");
            }
        }
    }

    #[tokio::test]
    async fn session_parameters_sent_at_login_show_at_session_level() {
        let app = app();
        let res = call(
            &app,
            "/session/v1/login-request?requestId=1",
            None,
            Some(json!({"data": {
                "LOGIN_NAME": "alice", "PASSWORD": "x",
                "SESSION_PARAMETERS": {
                    "timezone": "Asia/Tokyo",
                    "QUERY_TAG": "probe",
                    "CLIENT_PREFETCH_THREADS": "7",
                    "AUTOCOMMIT": 0,
                    "STATEMENT_TIMEOUT_IN_SECONDS": 60,
                    "CLIENT_RESULT_CHUNK_SIZE": "abc",
                    "LOCK_TIMEOUT": 2.5,
                    "NETWORK_POLICY": "nope",
                    "NOT_A_PARAMETER_XYZ": "x"
                }
            }})),
        )
        .await;
        assert_eq!(res["success"], true, "{res}");
        let token = res["data"]["token"].as_str().unwrap().to_string();
        let res = sql(&app, &token, "show parameters in session").await;
        let names: Vec<&str> = res["data"]["rowtype"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap())
            .collect();
        assert_eq!(names[..4], ["key", "value", "default", "level"]);
        let row = |key: &str| -> Value {
            res["data"]["rowset"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r[0] == key)
                .map_or(Value::Null, |r| json!([r[1], r[2], r[3]]))
        };
        assert_eq!(
            row("TIMEZONE"),
            json!(["Asia/Tokyo", "America/Los_Angeles", "SESSION"])
        );
        assert_eq!(row("QUERY_TAG"), json!(["probe", "", "SESSION"]));
        assert_eq!(row("CLIENT_PREFETCH_THREADS"), json!(["7", "4", "SESSION"]));
        assert_eq!(row("AUTOCOMMIT"), json!(["false", "true", "SESSION"]));
        assert_eq!(
            row("STATEMENT_TIMEOUT_IN_SECONDS"),
            json!(["60", "172800", "SESSION"])
        );
        assert_eq!(row("CLIENT_RESULT_CHUNK_SIZE"), json!(["160", "160", ""]));
        assert_eq!(row("LOCK_TIMEOUT"), json!(["43200", "43200", ""]));
        assert_eq!(row("NETWORK_POLICY"), Value::Null);
        assert_eq!(row("NOT_A_PARAMETER_XYZ"), Value::Null);
    }

    /// Recorded on a real account (2026-12-14, #121): only `true` (any case,
    /// or JSON `true`) is a true boolean, anything else is false; whole numbers
    /// are normalised, and JSON null is dropped.
    #[tokio::test]
    async fn login_parameters_are_parsed_as_snowflake_does() {
        let app = app();
        let res = call(
            &app,
            "/session/v1/login-request?requestId=1",
            None,
            Some(json!({"data": {
                "LOGIN_NAME": "alice", "PASSWORD": "x",
                "SESSION_PARAMETERS": {
                    "ABORT_DETACHED_QUERY": "1",
                    "TIMESTAMP_DAY_IS_ALWAYS_24H": "TRUE",
                    "STRICT_JSON_OUTPUT": true,
                    "USE_CACHED_RESULT": 1,
                    "STATEMENT_TIMEOUT_IN_SECONDS": "+7",
                    "LOCK_TIMEOUT": null
                }
            }})),
        )
        .await;
        assert_eq!(res["success"], true, "{res}");
        let token = res["data"]["token"].as_str().unwrap().to_string();
        let res = sql(&app, &token, "show parameters in session").await;
        let row = |key: &str| -> Value {
            res["data"]["rowset"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r[0] == key)
                .map_or(Value::Null, |r| json!([r[1], r[2], r[3]]))
        };
        assert_eq!(
            row("ABORT_DETACHED_QUERY"),
            json!(["false", "false", "SESSION"])
        );
        assert_eq!(
            row("TIMESTAMP_DAY_IS_ALWAYS_24H"),
            json!(["true", "false", "SESSION"])
        );
        assert_eq!(
            row("STRICT_JSON_OUTPUT"),
            json!(["true", "false", "SESSION"])
        );
        assert_eq!(
            row("USE_CACHED_RESULT"),
            json!(["false", "true", "SESSION"])
        );
        assert_eq!(
            row("STATEMENT_TIMEOUT_IN_SECONDS"),
            json!(["7", "172800", "SESSION"])
        );
        assert_eq!(row("LOCK_TIMEOUT"), json!(["43200", "43200", ""]));
    }

    #[tokio::test]
    async fn statement_type_ids_match_recorded_snowflake_traffic() {
        // Ids recorded from Snowflake with the Python connector 5.4.0: #99,
        // and the table in #116 (recorded 2026-12-14).
        let app = app();
        let token = login(&app).await;
        for (text, id) in [
            ("select 1", 0x1000),
            ("create database d", 0x6100),
            ("create warehouse w", 0x6100),
            ("create table t (id int)", 0x6101),
            ("create role r", 0x6105),
            ("create view v as select 1 as a", 0x6114),
            ("alter warehouse w set comment = 'x'", 0x6200),
            ("alter table t add column note varchar", 0x6202),
            ("alter table t drop column note", 0x6203),
            ("insert into t values (1)", 0x3100),
            ("show tables", 0x4400),
            ("show databases", 0x4400),
            ("show schemas", 0x4400),
            ("show warehouses", 0x4400),
            ("show parameters", 0x4400),
            ("show users", 0x4400),
            ("show roles", 0x4400),
            ("show views", 0x4400),
            ("describe table t", 0x4500),
            ("describe warehouse w", 0x4500),
            ("describe view v", 0x4500),
            ("use database d", 0x4300),
            ("use schema d.public", 0x4300),
            ("use role r", 0x4300),
            ("use warehouse w", 0x4300),
            ("commit", 0x5100),
            ("rollback", 0x5200),
            ("drop view v", 0x6300),
            ("drop table t", 0x6300),
            ("create schema s", 0x6100),
            ("drop schema s", 0x6300),
            ("drop database d", 0x6300),
            // Recorded 2026-12-23 (#255).
            ("alter session set query_tag = 'x'", 0x4100),
            ("alter session unset query_tag", 0x4100),
            // Recorded 2026-12-30: a role has ids of its own for these.
            ("alter role r rename to r2", 0x640B),
            ("drop role r2", 0x6305),
            ("drop role if exists r2", 0x6305),
        ] {
            let res = sql(&app, &token, text).await;
            assert_eq!(res["data"]["statementTypeId"], id, "{text}: {res}");
        }
    }

    #[tokio::test]
    async fn a_block_has_its_own_statement_type_id_and_a_call_has_not() {
        // A block's is recorded (2026-12-30). A CALL's isn't.
        let app = app();
        let token = login(&app).await;
        sql(&app, &token, "create database d").await;
        let create = "create procedure p() returns int language sql as 'begin return 1; end'";
        let res = sql(&app, &token, create).await;
        assert_eq!(res["success"], true, "{res}");
        for (text, id) in [
            ("execute immediate $$ begin return 1; end $$", 0x9000),
            ("begin return 1; end", 0x9000),
            ("execute immediate 'select 1'", 0x1000),
            ("call p()", 0x1000),
        ] {
            let res = sql(&app, &token, text).await;
            assert_eq!(res["data"]["statementTypeId"], id, "{text}: {res}");
            assert_eq!(res["data"]["rowset"], json!([["1"]]), "{text}: {res}");
        }
    }

    #[tokio::test]
    async fn unrecorded_statement_variants_share_the_recorded_value() {
        // Not recorded; the choices are listed in docs/internals/catalog.md.
        let app = app();
        let token = login(&app).await;
        for (text, id) in [
            ("create database d", 0x6100),
            ("create table t (id int)", 0x6101),
            // A temporary one, which alone can be undropped.
            ("create temporary stage st", 0x6100),
            ("create database role dr", 0x6100),
            ("create materialized view mv as select 1 as a", 0x6100),
            ("alter table t rename to t2", 0x6200),
            ("alter stage st set comment = 'x'", 0x6200),
            ("alter stage st unset comment", 0x6200),
            ("show stages", 0x4400),
            ("describe stage st", 0x4500),
            ("drop stage st", 0x6300),
            ("undrop stage st", 0x6800),
        ] {
            let res = sql(&app, &token, text).await;
            assert_eq!(res["data"]["statementTypeId"], id, "{text}: {res}");
        }
    }

    #[tokio::test]
    async fn describe_only_reports_the_statement_type_id_of_the_statement() {
        let app = app();
        let token = login(&app).await;
        sql(&app, &token, "create database d").await;
        sql(&app, &token, "create table t (id int)").await;
        for (text, id) in [
            ("drop table t", 0x6300),
            ("show tables", 0x4400),
            ("describe table t", 0x4500),
            ("use database d", 0x4300),
            ("create role r", 0x6105),
            ("alter table t drop column id", 0x6203),
            ("rollback", 0x5200),
        ] {
            let res = call(
                &app,
                "/queries/v1/query-request",
                Some(&token),
                Some(json!({"sqlText": text, "describeOnly": true})),
            )
            .await;
            assert_eq!(res["data"]["statementTypeId"], id, "{text}: {res}");
        }
    }

    #[tokio::test]
    async fn binds_on_the_wire() {
        let app = app();
        let token = login(&app).await;
        let res = call(
            &app,
            "/queries/v1/query-request",
            Some(&token),
            Some(json!({
                "sqlText": "select ? as a, ? as b",
                "bindings": {"1": {"type": "FIXED", "value": "42"}, "2": {"type": "TEXT", "value": "x"}}
            })),
        )
        .await;
        assert_eq!(res["success"], true, "{res}");
        assert_eq!(res["data"]["rowset"], json!([["42", "x"]]));
        assert_eq!(res["data"]["numberOfBinds"], 2);

        // Array binds only make sense for INSERT ... VALUES.
        let res = call(
            &app,
            "/queries/v1/query-request",
            Some(&token),
            Some(json!({
                "sqlText": "select ?",
                "bindings": {"1": {"type": "TEXT", "value": ["a", "b"]}}
            })),
        )
        .await;
        assert_eq!(res["code"], "SNOWMOCK-0001");
    }

    #[tokio::test]
    async fn describe_only_answers_with_the_shape_and_runs_nothing() {
        let app = app();
        let token = login(&app).await;
        sql(&app, &token, "create database d").await;
        sql(&app, &token, "create table t (id int, note varchar(10))").await;
        // What the Python connector's executemany sends first: no bindings.
        let describe = |text: &'static str| {
            let app = app.clone();
            let token = token.clone();
            async move {
                call(
                    &app,
                    "/queries/v1/query-request",
                    Some(&token),
                    Some(json!({"sqlText": text, "describeOnly": true})),
                )
                .await
            }
        };
        let res = describe("insert into t values (?, ?)").await;
        assert_eq!(res["success"], true, "{res}");
        assert_eq!(res["data"]["arrayBindSupported"], true);
        assert_eq!(res["data"]["numberOfBinds"], 2);
        assert_eq!(res["data"]["statementTypeId"], 0x3100);
        assert_eq!(res["data"]["rowset"], json!([]));
        assert_eq!(res["data"]["rowtype"][0]["name"], "number of rows inserted");

        let res = describe("select note from t where id = ?").await;
        assert_eq!(res["data"]["arrayBindSupported"], false);
        assert_eq!(res["data"]["rowtype"][0]["name"], "NOTE");
        assert_eq!(res["data"]["rowtype"][0]["length"], 10);

        let res = describe("drop table t").await;
        assert_eq!(res["data"]["rowtype"][0]["name"], "status");
        let res = sql(&app, &token, "select count(*) from t").await;
        assert_eq!(
            res["data"]["rowset"],
            json!([["0"]]),
            "nothing inserted or dropped"
        );
    }

    #[test]
    fn data_dir_selects_a_persistent_store() {
        let dir = std::env::temp_dir().join(format!("snowmock-test-{}", std::process::id()));
        let store = open_catalog(Some(&dir)).unwrap();
        assert!(dir.join(METADATA_FILE).exists());
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn missing_token_is_rejected() {
        let res = call(
            &app(),
            "/queries/v1/query-request",
            None,
            Some(json!({"sqlText": "select 1"})),
        )
        .await;
        assert_eq!(res["success"], false);
        assert_eq!(res["code"], "390101");
    }

    #[tokio::test]
    async fn an_abort_of_what_does_not_run_says_so() {
        let app = app();
        let token = login(&app).await;
        for (uri, body) in [
            (
                "/queries/v1/abort-request?requestId=a",
                json!({"requestId": "b", "sqlText": "x"}),
            ),
            ("/queries/0/abort-request", json!({})),
        ] {
            let answer = call(&app, uri, Some(&token), Some(body)).await;
            assert_eq!(
                (answer["success"].as_bool(), answer["code"].as_str()),
                (Some(false), Some("000605")),
                "{uri}"
            );
        }
    }
}
