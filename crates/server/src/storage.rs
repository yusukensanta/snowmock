//! Where drivers upload the files of a `PUT` and download those of a `GET`.
//!
//! The answer to a `PUT` names this server as a Google Cloud Storage endpoint
//! (ADR 0011), so a driver sends each file as it would send it to Google: an
//! optional `HEAD` to find out whether the file is already there, and one
//! `PUT` with the file as the body. A download is one `GET`, or for a large
//! file several with a `Range`. These are the requests of GCS's XML API that
//! drivers make, and nothing else of it:
//!
//! - `HEAD /storage/<key>`: 200 with the file's size and the digest that was
//!   uploaded with it in `x-goog-meta-sfc-digest`, or 404.
//! - `GET /storage/<key>`: the same with the file's bytes; with a `Range` of
//!   the form `bytes=<first>-<last>`, 206 and those bytes.
//! - `PUT /storage/<key>`: stores the body. With `x-goog-if-generation-match:
//!   0` the file must be new, or the answer is 412 and nothing changes. With
//!   `?ifGenerationMatch=0`, which only the URLs of single uploads have
//!   (see `client.rs`), nothing changes either, but the answer is 200:
//!   they don't ask first, and take a 412 for a failed upload.
//!
//! Bodies are not decompressed here: a driver gzips a file before it uploads
//! it, and the stage keeps what was uploaded.

use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use snowmock_service::Stored;

use crate::routes::AppState;

/// The digest of the file a driver uploaded, which it compares before it
/// uploads the same file again.
const DIGEST: &str = "x-goog-meta-sfc-digest";
/// `0` in this header: store the file only if there is none.
const IF_GENERATION_MATCH: &str = "x-goog-if-generation-match";
/// The query of an upload's URL that keeps a file that is already there, for
/// drivers that use the URL as it is.
pub(crate) const ONLY_NEW: &str = "?ifGenerationMatch=0";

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
            let mut headers = file_headers(file.digest.as_deref());
            headers.insert(header::CONTENT_LENGTH, HeaderValue::from(file.size));
            (StatusCode::OK, headers).into_response()
        }
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(response) => response,
    }
}

/// The headers that say what a staged file is.
fn file_headers(digest: Option<&str>) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if let Some(digest) = digest.and_then(|d| HeaderValue::from_str(d).ok()) {
        headers.insert(DIGEST, digest);
    }
    headers
}

/// The bytes a `Range` header asks for, as indexes into a file of `len`
/// bytes: `bytes=<first>-<last>` or `bytes=<first>-`, the only forms drivers
/// send. `Err` when the range is not one of them or starts after the end.
fn byte_range(range: &str, len: usize) -> Result<std::ops::Range<usize>, ()> {
    let (first, last) = range
        .strip_prefix("bytes=")
        .and_then(|r| r.split_once('-'))
        .ok_or(())?;
    let first: usize = first.trim().parse().map_err(|_| ())?;
    let last: usize = match last.trim() {
        "" => len.saturating_sub(1),
        last => last.parse().map_err(|_| ())?,
    };
    if first >= len || last < first {
        return Err(());
    }
    Ok(first..last.min(len - 1) + 1)
}

/// `GET /storage/{*key}`
pub(crate) async fn get(
    State(state): State<AppState>,
    Path(key): Path<String>,
    request: HeaderMap,
) -> Response {
    let service = state.service.clone();
    let (file, bytes) = match blocking(move || service.stage_read(&key)).await {
        Ok(Some(found)) => found,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(response) => return response,
    };
    let mut headers = file_headers(file.digest.as_deref());
    let Some(range) = request.get(header::RANGE).and_then(|v| v.to_str().ok()) else {
        return (StatusCode::OK, headers, bytes).into_response();
    };
    let Ok(range) = byte_range(range, bytes.len()) else {
        let total = format!("bytes */{}", bytes.len());
        if let Ok(value) = HeaderValue::from_str(&total) {
            headers.insert(header::CONTENT_RANGE, value);
        }
        return (StatusCode::RANGE_NOT_SATISFIABLE, headers).into_response();
    };
    let content = format!("bytes {}-{}/{}", range.start, range.end - 1, bytes.len());
    if let Ok(value) = HeaderValue::from_str(&content) {
        headers.insert(header::CONTENT_RANGE, value);
    }
    (StatusCode::PARTIAL_CONTENT, headers, bytes[range].to_vec()).into_response()
}

/// `PUT /storage/{*key}`
pub(crate) async fn put(
    State(state): State<AppState>,
    Path(key): Path<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let text = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    let digest = text(DIGEST).map(str::to_string);
    let url_only_new = query.as_deref() == ONLY_NEW.strip_prefix('?');
    let only_new = url_only_new || text(IF_GENERATION_MATCH) == Some("0");
    let service = state.service.clone();
    tracing::info!(key = %key, bytes = body.len(), only_new, "stage upload");
    let open = state.open.statement("PUT");
    let put = move || {
        let _open = open;
        service.stage_put(&key, body.to_vec(), digest, only_new)
    };
    match blocking(put).await {
        Ok(Stored::Created) => StatusCode::OK.into_response(),
        Ok(Stored::Exists) if url_only_new => StatusCode::OK.into_response(),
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
        post_as(app, "PythonConnector/5.4.0", uri, token, body).await
    }

    async fn post_as(
        app: &Router,
        client: &str,
        uri: &str,
        token: Option<&str>,
        body: Value,
    ) -> Value {
        let mut req = Request::post(uri)
            .header("Host", "snowmock.test:8085")
            .header("User-Agent", client)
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

    /// What the Python connector 4.x sends, and gets.
    async fn sql_4x(app: &Router, token: &str, text: &str) -> Value {
        post_as(
            app,
            "PythonConnector/4.8.1 (Linux-6.8-x86_64) CPython/3.12.3",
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
    async fn get_answers_with_a_download_from_this_server() {
        let app = app();
        let token = session(&app).await;
        let put = sql(&app, &token, "PUT file:///tmp/a.csv @s").await;
        let location = put["data"]["stageInfo"]["location"]
            .as_str()
            .unwrap()
            .to_string();
        for name in ["a.csv.gz", "in/b.csv.gz"] {
            let path = format!("/storage/{location}/{name}");
            assert_eq!(upload(&app, &path, b"x", &[]).await, StatusCode::OK);
        }
        let res = sql(&app, &token, "GET @s file:///tmp/out PARALLEL = 2").await;
        assert_eq!(res["success"], true, "{res}");
        let data = &res["data"];
        assert_eq!(data["command"], "DOWNLOAD");
        assert_eq!(data["src_locations"], json!(["a.csv.gz", "in/b.csv.gz"]));
        assert_eq!(data["localLocation"], "/tmp/out");
        assert_eq!(data["parallel"], 2);
        assert_eq!(data["stageInfo"], put["data"]["stageInfo"]);
        assert_eq!(data.get("encryptionMaterial"), None);
        // Nothing to download: a transfer of no files (recorded 2026-12-30).
        for text in [
            "GET @s/nope file:///tmp/out",
            "GET @s file:///tmp/out PATTERN = 'nope'",
            "/* a comment */ GET @s/nope file:///tmp/out",
        ] {
            let none = sql(&app, &token, text).await;
            assert_eq!(none["data"]["command"], "DOWNLOAD", "{text}: {none}");
            assert_eq!(none["data"]["src_locations"], json!([]), "{text}");
            assert_eq!(none["data"].get("rowset"), None, "{text}");
        }
        let missing = sql(&app, &token, "GET @nope file:///tmp/out").await;
        assert_eq!(missing["code"], "002003", "{missing}");
    }

    #[tokio::test]
    async fn statement_type_ids_of_file_statements() {
        // Recorded for PUT, GET, LIST and REMOVE; see docs/internals/stages.md.
        let app = app();
        let token = session(&app).await;
        // A transfer that the driver is to make has none.
        for text in ["PUT file:///tmp/a.csv @s", "GET @s file:///tmp/out"] {
            if text.starts_with("GET") {
                let put = sql(&app, &token, "PUT file:///tmp/a.csv @s").await;
                let stage = put["data"]["stageInfo"]["location"].as_str().unwrap();
                let path = format!("/storage/{stage}/a.csv");
                assert_eq!(upload(&app, &path, b"x", &[]).await, StatusCode::OK);
            }
            let res = sql(&app, &token, text).await;
            assert!(res["data"]["command"].is_string(), "{text}: {res}");
            assert_eq!(res["data"].get("statementTypeId"), None, "{text}: {res}");
        }
        for (text, id) in [
            ("LIST @s", 0x4400),
            ("REMOVE @s", 0),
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
        let missing = Request::get("/storage/named/D/PUBLIC/S/1/nope.csv")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            app.clone().oneshot(missing).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );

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
    async fn a_download_gives_the_bytes_or_a_range_of_them() {
        let app = app();
        let token = session(&app).await;
        let res = sql(&app, &token, "PUT file:///tmp/a.csv @s").await;
        let location = res["data"]["stageInfo"]["location"].as_str().unwrap();
        let path = format!("/storage/{location}/a.csv");
        let digest = [("x-goog-meta-sfc-digest", "abc=")];
        assert_eq!(
            upload(&app, &path, b"1,one\n", &digest).await,
            StatusCode::OK
        );
        // A download gives the bytes, or a range of them.
        let get = |range: Option<&'static str>| {
            let (app, path) = (app.clone(), path.clone());
            async move {
                let mut req = Request::get(path);
                if let Some(range) = range {
                    req = req.header("Range", range);
                }
                let res = app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
                let status = res.status();
                let content_range = res
                    .headers()
                    .get("content-range")
                    .map(|v| v.to_str().unwrap().to_string());
                let digest = res.headers().get("x-goog-meta-sfc-digest").is_some();
                let body = res.into_body().collect().await.unwrap().to_bytes().to_vec();
                (
                    status,
                    content_range,
                    digest,
                    String::from_utf8(body).unwrap(),
                )
            }
        };
        assert_eq!(
            get(None).await,
            (StatusCode::OK, None, true, "1,one\n".to_string())
        );
        assert_eq!(
            get(Some("bytes=2-4")).await,
            (
                StatusCode::PARTIAL_CONTENT,
                Some("bytes 2-4/6".to_string()),
                true,
                "one".to_string()
            )
        );
        assert_eq!(get(Some("bytes=4-99")).await.3, "e\n");
        assert_eq!(get(Some("bytes=5-")).await.3, "\n");
        for bad in ["bytes=6-7", "bytes=3-2", "bytes=-2", "lines=1-2"] {
            let (status, content_range, _, _) = get(Some(bad)).await;
            assert_eq!(status, StatusCode::RANGE_NOT_SATISFIABLE, "{bad}");
            assert_eq!(content_range.as_deref(), Some("bytes */6"), "{bad}");
        }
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

    /// The path and query of a URL at this server, as a driver sends them.
    fn target(url: &Value) -> &str {
        url.as_str()
            .and_then(|u| u.strip_prefix("http://snowmock.test:8085"))
            .unwrap()
    }

    #[tokio::test]
    async fn connector_4_gets_a_url_for_each_upload() {
        let app = app();
        let token = session(&app).await;
        let put = "PUT 'file://a b#1.csv' @s/in";
        let res = sql_4x(&app, &token, put).await;
        let stage = &res["data"]["stageInfo"];
        assert_eq!(stage["locationType"], "GCS");
        // With a token it would build an https:// URL from `endPoint`.
        assert_eq!(stage["creds"], json!({}));
        assert_eq!(
            stage["presignedUrl"],
            "http://snowmock.test:8085/storage/named/D/PUBLIC/S/1700000000000000/in/\
             a%20b%231.csv?ifGenerationMatch=0"
        );
        let path = target(&stage["presignedUrl"]);
        assert_eq!(upload(&app, path, b"1,one\n", &[]).await, StatusCode::OK);
        // This connector doesn't ask whether the file is there, and takes an
        // answer other than 200 for a failure: the staged file stays.
        assert_eq!(upload(&app, path, b"longer\n", &[]).await, StatusCode::OK);
        let listed = sql(&app, &token, "LIST @s").await;
        assert_eq!(listed["data"]["rowset"][0][0], "s/in/a b#1.csv");
        assert_eq!(listed["data"]["rowset"][0][1], "6");

        let res = sql_4x(&app, &token, &format!("{put} OVERWRITE = TRUE")).await;
        let path = target(&res["data"]["stageInfo"]["presignedUrl"]);
        assert_eq!(upload(&app, path, b"longer\n", &[]).await, StatusCode::OK);
        let listed = sql(&app, &token, "LIST @s").await;
        assert_eq!(listed["data"]["rowset"][0][1], "7");
    }

    #[tokio::test]
    async fn jdbc_keeps_the_directories_of_an_upload_s_name() {
        let app = app();
        let token = session(&app).await;
        // `uploadStream` puts the name in the stage where the local path was.
        for source in ["a/x.csv", "b/10:00/x.csv", "/tmp/c/y.csv", "C:\\d\\z.csv"] {
            let uri = "/queries/v1/query-request?requestId=1";
            let text = json!({"sqlText": format!("put 'file://{source}' @s overwrite=true")});
            let res = post_as(&app, "JDBC/4.4.2", uri, Some(&token), text).await;
            let path = target(&res["data"]["stageInfo"]["presignedUrl"]);
            assert_eq!(upload(&app, path, b"x", &[]).await, StatusCode::OK);
        }
        let listed = sql(&app, &token, "LIST @s").await;
        let rows = listed["data"]["rowset"].as_array().unwrap();
        let names: Vec<&str> = rows.iter().map(|r| r[0].as_str().unwrap()).collect();
        assert_eq!(
            names,
            ["s/a/x.csv", "s/b/10:00/x.csv", "s/y.csv", "s/z.csv"]
        );
    }

    #[tokio::test]
    async fn node_uploads_to_a_stage_whose_name_is_escaped() {
        let app = app();
        let token = session(&app).await;
        sql(&app, &token, "create stage \"a $b\"").await;
        let uri = "/queries/v1/query-request?requestId=1";
        let text = json!({"sqlText": "PUT file://1'@\"a $b\"/dir' overwrite=true"});
        let res = post_as(&app, "JavaScript/3.5.0", uri, Some(&token), text).await;
        // The driver puts these together as they are.
        let location = res["data"]["stageInfo"]["location"].as_str().unwrap();
        let path = format!("/storage/{location}/1");
        assert_eq!(upload(&app, &path, b"x", &[]).await, StatusCode::OK);
        let listed = sql(&app, &token, "LIST @\"a $b\"").await;
        assert_eq!(listed["data"]["rowset"][0][0], "a $b/dir/1");
    }

    #[tokio::test]
    async fn go_s_uploads_get_the_file_s_name() {
        let app = app();
        let token = session(&app).await;
        let (linux, windows) = ("Go/2.4.1 (linux-amd64)", "Go/2.4.1 (windows-amd64)");
        for (client, source) in [
            (linux, "/tmp/part_*part_0.csv"),
            (linux, "/tmp/my\\my_file.csv"),
            (linux, "data/my\\_*my_a.csv"),
            (linux, "data/report\\[*report[1].csv"),
            (windows, "C:\\d\\c*c1.csv"),
            (windows, "/C:\\d\\c2.csv"),
            (windows, "d\\c3.csv"),
        ] {
            let uri = "/queries/v1/query-request?requestId=1";
            let text = json!({"sqlText": format!("PUT 'file://{source}' @s")});
            let res = post_as(&app, client, uri, Some(&token), text).await;
            let path = target(&res["data"]["stageInfo"]["presignedUrl"]);
            assert_eq!(upload(&app, path, b"x", &[]).await, StatusCode::OK);
        }
        let listed = sql(&app, &token, "LIST @s").await;
        let rows = listed["data"]["rowset"].as_array().unwrap();
        let names: Vec<&str> = rows.iter().map(|r| r[0].as_str().unwrap()).collect();
        let expected = [
            "s/c1.csv",
            "s/c2.csv",
            "s/c3.csv",
            "s/my_a.csv",
            "s/my_file.csv",
            "s/part_0.csv",
            "s/report[1].csv",
        ];
        assert_eq!(names, expected);
    }

    #[tokio::test]
    async fn connector_4_can_t_upload_many_files_to_one_url() {
        let app = app();
        let token = session(&app).await;
        let url = |res: &Value| target(&res["data"]["stageInfo"]["presignedUrl"]).to_string();
        for pattern in ["/tmp/x/*", "/tmp/x/a[12].csv", "*.csv", "a?.csv"] {
            let res = sql_4x(&app, &token, &format!("PUT 'file://{pattern}' @s")).await;
            let status = upload(&app, &url(&res), b"x", &[]).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{pattern}");
        }
        // The name of one file, in the PUT that the connector sends for it.
        let res = sql_4x(&app, &token, "PUT 'file://a[1].csv' @s").await;
        let status = upload(&app, &url(&res), b"x", &[]).await;
        assert_eq!(status, StatusCode::OK);
        let listed = sql(&app, &token, "LIST @s").await;
        assert_eq!(listed["data"]["rowset"][0][0], "s/a[1].csv");
    }

    #[tokio::test]
    async fn connector_4_gets_a_url_for_each_download() {
        let app = app();
        let token = session(&app).await;
        for (name, dir) in [("a.csv", ""), ("b c.csv", "in")] {
            let put = format!("PUT 'file://{name}' @s/{dir}");
            let res = sql_4x(&app, &token, &put).await;
            let path = target(&res["data"]["stageInfo"]["presignedUrl"]);
            let body = name.as_bytes();
            assert_eq!(upload(&app, path, body, &[]).await, StatusCode::OK);
        }
        let res = sql_4x(&app, &token, "GET @s file:///tmp/out").await;
        let data = &res["data"];
        assert_eq!(data["src_locations"], json!(["a.csv", "in/b c.csv"]));
        let urls = data["presignedUrls"].as_array().unwrap();
        assert_eq!(urls.len(), 2, "{res}");
        for (name, url) in ["a.csv", "b c.csv"].iter().zip(urls) {
            let req = Request::get(target(url)).body(Body::empty()).unwrap();
            let res = app.clone().oneshot(req).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            let body = res.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(body, name.as_bytes());
        }
        // Later versions don't get them.
        let res = sql(&app, &token, "GET @s file:///tmp/out").await;
        assert_eq!(res["data"].get("presignedUrls"), None);
    }

    #[tokio::test]
    async fn connector_4_gets_error_codes_that_are_numbers() {
        let app = app();
        let token = session(&app).await;
        let text = "COPY INTO t FROM @s FILE_FORMAT = (TYPE = AVRO)";
        let usual = sql(&app, &token, text).await;
        assert_eq!(usual["code"], "SNOWMOCK-0001");
        let message = usual["message"].as_str().unwrap();
        let res = sql_4x(&app, &token, text).await;
        assert_eq!(res["code"], "000013");
        assert_eq!(res["data"]["errorCode"], "000013");
        assert_eq!(res["data"]["sqlState"], usual["data"]["sqlState"]);
        assert_eq!(res["message"], format!("SNOWMOCK-0001: {message}"));
        // Snowflake's own codes stay as they are.
        let missing = "select * from no_such_table";
        let mut usual = sql(&app, &token, missing).await;
        let mut res = sql_4x(&app, &token, missing).await;
        for answer in [&mut usual, &mut res] {
            answer["data"]["queryId"] = Value::Null;
        }
        assert_eq!(res, usual);
    }
}
