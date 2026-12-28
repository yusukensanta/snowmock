//! The secrets of a stage are in no file of the data directory, in no answer and
//! in no log line (ADR 0017). Alone in its file: its log subscriber is the one
//! of the whole process, so that no thread's lines are missed.

#![allow(clippy::unwrap_used)]

use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use snowmock_core::{Timestamp, VirtualClock};
use snowmock_server::{log_filter, open_catalog, router};
use snowmock_service::Service;
use tower::ServiceExt;

/// Log output, kept to be read.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Whether a file under `dir` holds `text`.
fn holds(dir: &Path, text: &str) -> bool {
    std::fs::read_dir(dir).unwrap().any(|entry| {
        let path = entry.unwrap().path();
        if path.is_dir() {
            return holds(&path, text);
        }
        let bytes = std::fs::read(path).unwrap();
        bytes.windows(text.len()).any(|w| w == text.as_bytes())
    })
}

async fn call(app: &Router, uri: &str, token: Option<&str>, body: Value) -> Value {
    let mut request = Request::post(uri)
        .header("Accept", "application/json")
        .header("Content-Type", "application/json");
    if let Some(token) = token {
        request = request.header("Authorization", format!("Snowflake Token=\"{token}\""));
    }
    let request = request.body(Body::from(body.to_string())).unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn a_stages_secrets_are_neither_kept_nor_logged() {
    let log = Log::default();
    let writer = log.clone();
    tracing_subscriber::fmt()
        .with_env_filter(log_filter("trace").unwrap())
        .with_writer(move || writer.clone())
        .init();
    let dir = std::env::temp_dir().join(format!("snowmock-secrets-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let clock = VirtualClock::starting_at(Timestamp::from_micros(1_700_000_000_000_000));
    let app = router(Arc::new(Service::with_storage(
        Arc::new(clock),
        open_catalog(Some(&dir)).unwrap(),
        snowmock_storage::PartitionStore::local(&dir).unwrap(),
    )));
    let login = json!({"data": {"LOGIN_NAME": "alice", "PASSWORD": "x"}});
    let res = call(&app, "/session/v1/login-request?requestId=1", None, login).await;
    let token = res["data"]["token"].as_str().unwrap().to_string();

    // Built here, so that no text in the repository looks like a key.
    let secret = format!("dummy{:08x}", std::process::id());
    let s = &secret;
    let stage = "url='s3://made-up-bucket/'";
    let mut answers = String::new();
    for sql in [
        "create database d".to_string(),
        format!(
            "create stage a {stage} credentials=(aws_key_id='{s}' aws_secret_key='{s}') \
             encryption=(master_key='{s}')"
        ),
        format!("alter stage a set credentials=(aws_token='{s}')"),
        format!("alter stage a set encryption=(type='AWS_CSE' master_key='{s}')"),
        format!("create stage a {stage} credentials=(aws_key_id='{s}')"),
        format!("create stage b credentials=(aws_key_id='{s}') nonsense nonsense"),
        format!("create stage c {stage} credentials=(aws_key_id='{s}"),
        format!(
            "create task t schedule='1 minute' as create stage e {stage} \
             credentials=(aws_key_id='{s}')"
        ),
        format!("set q = $$create stage f {stage} credentials=(aws_key_id='{s}')$$"),
        "execute immediate $q".to_string(),
        format!("create user u password = '{s}'"),
        format!("alter user u set password = '{s}'"),
        "describe user u".to_string(),
        format!(
            "create api integration i api_provider=aws_api_gateway api_key='{s}' \
             api_allowed_prefixes=('https://made-up.example/') enabled=true"
        ),
        format!("alter api integration i set api_key = '{s}'"),
        "describe integration i".to_string(),
        "describe stage a".to_string(),
        "describe stage f".to_string(),
        "show stages".to_string(),
        "describe task t".to_string(),
    ] {
        let body = json!({ "sqlText": sql });
        let res = call(&app, "/queries/v1/query-request", Some(&token), body).await;
        answers.push_str(&res.to_string());
    }
    // An ordinary statement, for what the engine logs of its own.
    let literal = format!("literal{:08x}", std::process::id());
    for sql in [
        "create table d.public.t (c string)".to_string(),
        format!("insert into d.public.t values ('{literal}')"),
        format!("select c from d.public.t where c = '{literal}'"),
    ] {
        let body = json!({ "sqlText": sql });
        let res = call(&app, "/queries/v1/query-request", Some(&token), body).await;
        assert_eq!(res["success"], true, "{res}");
    }
    assert!(answers.contains("********"), "{answers}");
    assert!(!answers.contains(s), "{answers}");
    let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert!(log.contains("create stage a"), "{log}");
    assert!(!log.contains(s), "{log}");
    // A literal of an ordinary statement is in snowmock's own line alone.
    for line in log.lines().filter(|l| l.contains(&literal)) {
        assert!(line.contains("snowmock_server::routes"), "{line}");
    }
    // The variable of `SET` lives in memory only.
    assert!(!holds(&dir, s));
    std::fs::remove_dir_all(&dir).unwrap();
}
