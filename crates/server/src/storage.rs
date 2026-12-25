//! Where drivers upload the files of a `PUT`.
//!
//! The answer to a `PUT` names this server as a Google Cloud Storage endpoint
//! (ADR 0011), so a driver sends each file as it would send it to Google: an
//! optional `HEAD` to find out whether the file is already there, and one
//! `PUT` with the file as the body. These are the two requests of GCS's XML
//! API that drivers make, and nothing else of it:
//!
//! - `HEAD /storage/<key>`: 200 with the digest that was uploaded with the
//!   file in `x-goog-meta-sfc-digest`, or 404.
//! - `PUT /storage/<key>`: stores the body. With `x-goog-if-generation-match:
//!   0` the file must be new, or the answer is 412 and nothing changes.
//!
//! Bodies are not decompressed here: a driver gzips a file before it uploads
//! it, and the stage keeps what was uploaded.

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use snowmock_service::Stored;

use crate::routes::AppState;

/// The digest of the file a driver uploaded, which it compares before it
/// uploads the same file again.
const DIGEST: &str = "x-goog-meta-sfc-digest";
/// `0` in this header: store the file only if there is none.
const IF_GENERATION_MATCH: &str = "x-goog-if-generation-match";

fn failed(e: &snowmock_core::SfError) -> Response {
    // A key that is no file key is the client's mistake; the rest is storage failing.
    let status = if e.message.contains("invalid file key") {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    };
    (status, e.message.clone()).into_response()
}

/// Runs `job`, which blocks, off the async workers.
async fn blocking<T: Send + 'static>(
    job: impl FnOnce() -> snowmock_core::SfResult<T> + Send + 'static,
) -> Result<T, Response> {
    match tokio::task::spawn_blocking(job).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(e)) => Err(failed(&e)),
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response()),
    }
}

/// `HEAD /storage/{*key}`
pub(crate) async fn head(State(state): State<AppState>, Path(key): Path<String>) -> Response {
    let service = state.service.clone();
    match blocking(move || service.stage_head(&key)).await {
        Ok(Some(file)) => {
            let mut headers = HeaderMap::new();
            if let Some(digest) = file.digest.and_then(|d| HeaderValue::from_str(&d).ok()) {
                headers.insert(DIGEST, digest);
            }
            (StatusCode::OK, headers).into_response()
        }
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(response) => response,
    }
}

/// `PUT /storage/{*key}`
pub(crate) async fn put(
    State(state): State<AppState>,
    Path(key): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let text = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    let digest = text(DIGEST).map(str::to_string);
    let only_new = text(IF_GENERATION_MATCH) == Some("0");
    let service = state.service.clone();
    tracing::info!(key = %key, bytes = body.len(), only_new, "stage upload");
    match blocking(move || service.stage_put(&key, body.to_vec(), digest, only_new)).await {
        Ok(Stored::Created) => StatusCode::OK.into_response(),
        Ok(Stored::Exists) => StatusCode::PRECONDITION_FAILED.into_response(),
        Err(response) => response,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::Arc;

    use axum::Router;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt;
    use serde_json::{Value, json};
    use snowmock_core::{Timestamp, VirtualClock};
    use snowmock_service::Service;
    use tower::ServiceExt;

    fn app() -> Router {
        let clock = VirtualClock::starting_at(Timestamp::from_micros(1_700_000_000_000_000));
        crate::router(Arc::new(Service::new(Arc::new(clock))))
    }

    async fn post(app: &Router, uri: &str, token: Option<&str>, body: Value) -> Value {
        let mut req = Request::post(uri)
            .header("Host", "snowmock.test:8085")
            .header("Content-Type", "application/json");
        if let Some(t) = token {
            req = req.header("Authorization", format!("Snowflake Token=\"{t}\""));
        }
        let res = app
            .clone()
            .oneshot(req.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap()
    }

    /// A session in the database `D`, where the stage `S` and the table `T` are.
    async fn session(app: &Router) -> String {
        let login =
            json!({"data": {"ACCOUNT_NAME": "acme", "LOGIN_NAME": "alice", "PASSWORD": "x"}});
        let res = post(app, "/session/v1/login-request", None, login).await;
        let token = res["data"]["token"].as_str().unwrap().to_string();
        for text in [
            "create database d",
            "create stage s",
            "create table t (id int, name varchar)",
        ] {
            assert_eq!(sql(app, &token, text).await["success"], true);
        }
        token
    }

    async fn sql(app: &Router, token: &str, text: &str) -> Value {
        post(
            app,
            "/queries/v1/query-request?requestId=1",
            Some(token),
            json!({"sqlText": text}),
        )
        .await
    }

    async fn upload(app: &Router, path: &str, body: &[u8], headers: &[(&str, &str)]) -> StatusCode {
        let mut req = Request::put(path);
        for (name, value) in headers {
            req = req.header(*name, *value);
        }
        let req = req.body(Body::from(body.to_vec())).unwrap();
        app.clone().oneshot(req).await.unwrap().status()
    }

    #[tokio::test]
    async fn put_answers_with_an_upload_to_this_server() {
        let app = app();
        let token = session(&app).await;
        let res = sql(
            &app,
            &token,
            "PUT file:///tmp/a*.csv @s/in OVERWRITE = TRUE",
        )
        .await;
        assert_eq!(res["success"], true, "{res}");
        let data = &res["data"];
        assert_eq!(data["command"], "UPLOAD");
        assert_eq!(data["src_locations"], json!(["/tmp/a*.csv"]));
        assert_eq!(data["parallel"], 4);
        assert_eq!(data["autoCompress"], true);
        assert_eq!(data["overwrite"], true);
        assert_eq!(data["sourceCompression"], "auto_detect");
        assert_eq!(
            data["stageInfo"],
            json!({
                "locationType": "GCS",
                "location": "named/D/PUBLIC/S/1700000000000000/in",
                "region": "snowmock",
                "endPoint": "http://snowmock.test:8085/storage",
                "creds": {"GCS_ACCESS_TOKEN": "snowmock"},
                "isClientSideEncrypted": false
            })
        );
        // No key: the driver sends the file as it is.
        assert_eq!(data.get("encryptionMaterial"), None);
        assert_eq!(data["finalDatabaseName"], "D");
        assert!(data["queryId"].is_string());
    }

    #[tokio::test]
    async fn unrecorded_statement_type_ids_are_the_jdbc_driver_s() {
        // Not recorded; listed in docs/internals/stages.md.
        let app = app();
        let token = session(&app).await;
        for (text, id) in [
            ("PUT file:///tmp/a.csv @s", 0x7102),
            ("LIST @s", 0x7103),
            ("COPY INTO t FROM @s", 0x3600),
        ] {
            let res = sql(&app, &token, text).await;
            assert_eq!(res["data"]["statementTypeId"], id, "{text}: {res}");
        }
    }

    #[tokio::test]
    async fn an_uploaded_file_is_listed_and_loaded() {
        let app = app();
        let token = session(&app).await;
        let res = sql(&app, &token, "PUT file:///tmp/a.csv @s").await;
        let stage = &res["data"]["stageInfo"];
        // What a driver builds: the endpoint's path, the location, the file name.
        let path = format!("/storage/{}/a%20b.csv", stage["location"].as_str().unwrap());

        let head = |path: String| {
            let app = app.clone();
            async move {
                let req = Request::head(path).body(Body::empty()).unwrap();
                let res = app.oneshot(req).await.unwrap();
                let digest = res
                    .headers()
                    .get("x-goog-meta-sfc-digest")
                    .map(|v| v.to_str().unwrap().to_string());
                (res.status(), digest)
            }
        };
        assert_eq!(head(path.clone()).await, (StatusCode::NOT_FOUND, None));

        let new_only = [
            ("x-goog-if-generation-match", "0"),
            ("x-goog-meta-sfc-digest", "abc="),
        ];
        assert_eq!(
            upload(&app, &path, b"1,one\n", &new_only).await,
            StatusCode::OK
        );
        assert_eq!(
            head(path.clone()).await,
            (StatusCode::OK, Some("abc=".to_string()))
        );
        // The file is there: a conditional upload changes nothing.
        assert_eq!(
            upload(&app, &path, b"2,two\n", &new_only).await,
            StatusCode::PRECONDITION_FAILED
        );
        let listed = sql(&app, &token, "LIST @s").await;
        assert_eq!(listed["data"]["rowset"][0][0], "s/a b.csv");
        assert_eq!(listed["data"]["rowset"][0][1], "6");
        // An unconditional one replaces it.
        assert_eq!(
            upload(&app, &path, b"2,two\n3,three\n", &[]).await,
            StatusCode::OK
        );
        assert_eq!(head(path).await, (StatusCode::OK, None));

        let copied = sql(&app, &token, "COPY INTO t FROM @s").await;
        assert_eq!(
            copied["data"]["rowset"][0].as_array().unwrap()[..4],
            [json!("s/a b.csv"), json!("LOADED"), json!("2"), json!("2")]
        );
        let rows = sql(&app, &token, "select id, name from t order by id").await;
        assert_eq!(
            rows["data"]["rowset"],
            json!([["2", "two"], ["3", "three"]])
        );
    }

    #[tokio::test]
    async fn uploads_are_stored_as_sent_and_may_be_large() {
        let app = app();
        let token = session(&app).await;
        let res = sql(&app, &token, "PUT file:///tmp/big.csv @s").await;
        let location = res["data"]["stageInfo"]["location"]
            .as_str()
            .unwrap()
            .to_string();
        // Larger than the 2 MB that request bodies are limited to elsewhere.
        let big = vec![b'x'; 3 * 1024 * 1024];
        let path = format!("/storage/{location}/big.csv");
        // A body that says it is gzip is not unpacked.
        assert_eq!(
            upload(&app, &path, &big, &[("content-encoding", "gzip")]).await,
            StatusCode::OK
        );
        let listed = sql(&app, &token, "LIST @s").await;
        assert_eq!(
            listed["data"]["rowset"][0][1],
            (3 * 1024 * 1024).to_string()
        );
    }

    #[tokio::test]
    async fn keys_that_leave_the_stage_are_refused() {
        let app = app();
        for path in [
            "/storage/named/../x",
            "/storage/a/%2E%2E/b",
            "/storage/a//b",
        ] {
            assert_eq!(
                upload(&app, path, b"x", &[]).await,
                StatusCode::BAD_REQUEST,
                "{path}"
            );
        }
    }
}
