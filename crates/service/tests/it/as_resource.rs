//! `SHOW AS RESOURCE`: an object as the REST API describes it, one JSON text a row.
//! `recorded_resources/` holds what Snowflake answered (recorded 2026-12-28 and
//! 2026-12-29, the role's name replaced) for the objects made below.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use serde_json::{Map, Value as Json};
use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

/// The fields of Snowflake's that snowmock leaves out: it keeps nothing they
/// could be filled from (`docs/internals/rest-api.md`).
const NOT_KEPT: [&str; 23] = [
    "default_ddl_collation",
    "log_level",
    "max_data_extension_time_in_days",
    "suspend_task_after_num_failures",
    "trace_level",
    "user_task_managed_initial_warehouse_size",
    "user_task_timeout_ms",
    "serverless_task_min_statement_size",
    "serverless_task_max_statement_size",
    "external_volume",
    "catalog",
    "iceberg_version_default",
    "time_travel_timestamp_source",
    "iceberg_merge_on_read_behavior",
    "storage_serialization_policy",
    "catalog_sync",
    "enable_data_compaction",
    "replace_invalid_characters",
    "iceberg_query_freshness_policy",
    "iceberg_query_refresh_seconds",
    "classification_profile",
    "catalog_sync_namespace_mode",
    "catalog_sync_namespace_flatten_delimiter",
];

fn session_at(at: Timestamp) -> (Service, String) {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(at)));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let token = svc
        .login(&credentials, &RequestedContext::default())
        .unwrap()
        .session_token;
    (svc, token)
}

fn session() -> (Service, String) {
    let (svc, token) = session_at(Timestamp::from_micros(1_798_490_729_320_000));
    for sql in [
        r#"create database "SNOWMOCK_REST1214 ""Q""""#,
        r#"create database "SNOWMOCK_REST1214 mixed""#,
        r#"create database "snowmock_rest1214_low""#,
        r#"create database snowmock_rest1214_a comment = 'it''s "quoted"'"#,
        "create transient database snowmock_rest1214_b data_retention_time_in_days = 0",
    ] {
        svc.execute(&token, sql).unwrap();
    }
    (svc, token)
}

fn resources(svc: &Service, token: &str, sql: &str) -> Vec<Map<String, Json>> {
    let out = svc.execute(token, sql).unwrap();
    let columns: Vec<_> = out.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(columns, ["As Resource"]);
    out.rows
        .iter()
        .map(|row| match &row[0] {
            Value::Text(text) => serde_json::from_str(text).unwrap(),
            other => panic!("{other:?}"),
        })
        .collect()
}

#[test]
fn databases_have_the_recorded_fields() {
    let (svc, token) = session();
    let got = resources(
        &svc,
        &token,
        "show as resource databases like 'snowmock_rest1214%' -- catalog api",
    );
    let recorded: Vec<Map<String, Json>> = include_str!("../recorded_resources/databases.jsonl")
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(got.len(), recorded.len());
    for (got, recorded) in got.iter().zip(&recorded) {
        for (field, value) in recorded {
            // When, and whose, are the account's; the session is in the last one made.
            let own = ["created_on", "owner", "is_current"].contains(&field.as_str());
            if NOT_KEPT.contains(&field.as_str()) {
                assert!(!got.contains_key(field), "{field}");
            } else if field == "object_visibility" || !own {
                assert_eq!(got.get(field), Some(value), "{field}");
            } else {
                assert!(got.contains_key(field), "{field}");
            }
        }
        assert!(
            got.keys().all(|field| recorded.contains_key(field)),
            "{got:?}"
        );
    }
    assert_eq!(got[2]["created_on"], "2026-12-28T20:45:29.320+00:00");
    // The last database made is the current one.
    assert_eq!(got[3]["is_current"], true);
}

#[test]
fn the_filters_are_those_of_show() {
    let (svc, token) = session();
    let sql = "show as resource databases starts with 'SNOWMOCK_REST1214' \
               limit 1 from 'SNOWMOCK_REST1214_A'";
    let got = resources(&svc, &token, sql);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0]["name"], "SNOWMOCK_REST1214_B");
    let none = resources(&svc, &token, "show as resource databases like 'none'");
    assert_eq!(none.len(), 0);
}

#[test]
fn schemas_have_the_recorded_fields() {
    let at = Timestamp::from_micros(1_798_565_812_413_000);
    let (svc, token) = session_at(at);
    for sql in [
        "create database snowmock_rest1214_s",
        r#"create schema a comment = 'it''s "quoted"'"#,
        "create transient schema b data_retention_time_in_days = 0",
        r#"create schema "mixed Case""#,
    ] {
        svc.execute(&token, sql).unwrap();
    }
    let got = resources(
        &svc,
        &token,
        "show as resource schemas in database snowmock_rest1214_s",
    );
    let recorded: Vec<Map<String, Json>> = include_str!("../recorded_resources/schemas.jsonl")
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(got.len(), recorded.len());
    for (got, recorded) in got.iter().zip(&recorded) {
        for (field, value) in recorded {
            let own = ["created_on", "owner", "is_current"].contains(&field.as_str());
            // Managed access, which the last schema had, is not kept.
            let managed = got["name"] == "\"mixed Case\""
                && ["options", "managed_access"].contains(&field.as_str());
            if field == "pipe_execution_paused" || NOT_KEPT.contains(&field.as_str()) {
                assert!(!got.contains_key(field), "{field}");
            } else if field == "object_visibility" || !(own || managed) {
                assert_eq!(got.get(field), Some(value), "{field} of {got:?}");
            } else {
                assert!(got.contains_key(field), "{field}");
            }
        }
        assert!(
            got.keys().all(|field| recorded.contains_key(field)),
            "{got:?}"
        );
    }
}

#[test]
fn what_is_not_served_is_refused() {
    let (svc, token) = session();
    for (sql, code) in [
        ("show as resource warehouses", "SNOWMOCK-0001"),
        // Snowflake has no `TERSE` here (recorded 2026-12-28).
        ("show terse as resource databases", "001003"),
    ] {
        assert_eq!(
            svc.execute(&token, sql).unwrap_err().error.code,
            code,
            "{sql}"
        );
    }
}

#[test]
fn client_version_info_names_no_client() {
    let (svc, token) = session();
    let out = svc
        .execute(&token, "SELECT SYSTEM$CLIENT_VERSION_INFO()")
        .unwrap();
    assert_eq!(out.rows, [[Value::text("[]")]]);
}
