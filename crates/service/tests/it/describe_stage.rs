//! `DESCRIBE STAGE` (#1317). `recorded_stages/desc_stage.tsv` holds what Snowflake
//! answered on 2026-12-30 for the stages made below: the stage, then the five
//! columns. The row `DIRECTORY LAST_REFRESHED_ON` of the one with a directory
//! table is left out, as snowmock refreshes none.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

fn session() -> (Service, String) {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let token = svc
        .login(&credentials, &RequestedContext::default())
        .unwrap()
        .session_token;
    for sql in [
        "create database d",
        "create schema d.s",
        "use schema d.s",
        "create file format ff type = csv skip_header = 2",
    ] {
        svc.execute(&token, sql).unwrap();
    }
    (svc, token)
}

fn describe(svc: &Service, token: &str, stage: &str) -> Vec<Vec<String>> {
    let out = svc.execute(token, &format!("desc stage {stage}")).unwrap();
    let columns: Vec<_> = out.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(
        columns,
        [
            "parent_property",
            "property",
            "property_type",
            "property_value",
            "property_default"
        ]
    );
    out.rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|value| match value {
                    Value::Text(text) => text.clone(),
                    other => panic!("{other:?}"),
                })
                .collect()
        })
        .collect()
}

#[test]
fn a_stage_is_described_as_recorded() {
    let (svc, token) = session();
    for (name, options) in [
        ("plain", ""),
        ("t_json", "file_format = (type = JSON)"),
        ("t_avro", "file_format = (type = AVRO)"),
        ("t_orc", "file_format = (type = ORC)"),
        ("t_parquet", "file_format = (type = PARQUET)"),
        ("t_xml", "file_format = (type = XML)"),
        (
            "csv_set",
            r#"file_format = (type = CSV record_delimiter = '\r\n' field_delimiter = '|'
               file_extension = 'txt' skip_header = 1 date_format = 'YYYYMMDD' time_format = 'HH24MI'
               timestamp_format = 'YYYY' binary_format = BASE64 escape = '^'
               escape_unenclosed_field = NONE trim_space = TRUE field_optionally_enclosed_by = '"'
               null_if = ('a', 'b,c', '') compression = gzip error_on_column_count_mismatch = FALSE
               skip_blank_lines = TRUE empty_field_as_null = FALSE encoding = 'iso-8859-1'
               multi_line = FALSE replace_invalid_characters = TRUE skip_byte_order_mark = FALSE)
               copy_options = (on_error = 'skip_file_3%' size_limit = 100 purge = TRUE
               return_failed_only = TRUE enforce_length = FALSE truncatecolumns = TRUE force = TRUE
               match_by_column_name = CASE_INSENSITIVE)
               directory = (enable = TRUE) comment = 'c'"#,
        ),
        ("named", "file_format = (format_name = 'ff')"),
        ("ext", "url = 's3://snowmock-example-bucket/p/'"),
    ] {
        svc.execute(&token, &format!("create stage {name} {options}"))
            .unwrap();
        let recorded: Vec<Vec<&str>> = include_str!("../recorded_stages/desc_stage.tsv")
            .lines()
            .map(|line| line.split('\t').collect::<Vec<_>>())
            .filter(|row| row[0] == name.to_uppercase())
            .map(|row| row[1..].to_vec())
            .collect();
        assert!(!recorded.is_empty(), "{name}");
        assert_eq!(describe(&svc, &token, name), recorded, "{name}");
    }
}

/// The values of these properties, as `property=value`.
fn values(svc: &Service, token: &str, options: &str, properties: &[&str]) -> Vec<String> {
    svc.execute(token, &format!("create or replace stage w {options}"))
        .unwrap();
    describe(svc, token, "w")
        .into_iter()
        .filter(|row| properties.contains(&row[1].as_str()))
        .map(|row| format!("{}={}", row[1], row[3]))
        .collect()
}

#[test]
fn values_are_shown_as_recorded() {
    let (svc, token) = session();
    let got = values(
        &svc,
        &token,
        "file_format = (type = 'json' compression = 'Gzip' trim_space = TRUE \
         null_if = ('a\\\\b', 'c\\td', 'e\"f', 'it''s'))",
        &["TYPE", "TRIM_SPACE", "NULL_IF", "COMPRESSION"],
    );
    assert_eq!(
        got,
        [
            "TYPE=json",
            "TRIM_SPACE=true",
            r#"NULL_IF=[a\\b, c\td, e\"f, it's]"#,
            "COMPRESSION=Gzip"
        ]
    );
    let got = values(
        &svc,
        &token,
        "file_format = (field_delimiter = '\\t' escape = none skip_header = 007) \
         copy_options = (purge = TRUE size_limit = null)",
        &[
            "FIELD_DELIMITER",
            "ESCAPE",
            "SKIP_HEADER",
            "PURGE",
            "SIZE_LIMIT",
        ],
    );
    assert_eq!(
        got,
        [
            r"FIELD_DELIMITER=\t",
            "SKIP_HEADER=7",
            "ESCAPE=NONE",
            "SIZE_LIMIT=",
            "PURGE=true"
        ]
    );
    // Beside a `FORMAT_NAME`, only what the statement wrote.
    let got = values(
        &svc,
        &token,
        "file_format = (format_name = 'ff' field_delimiter = ';') \
         copy_options = (match_by_column_name = none on_error = continue)",
        &[
            "TYPE",
            "FORMAT_NAME",
            "FIELD_DELIMITER",
            "SKIP_HEADER",
            "ON_ERROR",
            "MATCH_BY_COLUMN_NAME",
        ],
    );
    assert_eq!(
        got,
        [
            "FORMAT_NAME=ff",
            "FIELD_DELIMITER=;",
            "ON_ERROR=continue",
            "MATCH_BY_COLUMN_NAME=NONE"
        ]
    );
}

#[test]
fn keys_are_not_shown() {
    let (svc, token) = session();
    let secret = format!("made-up-{}", std::process::id());
    svc.execute(
        &token,
        &format!(
            "create stage k url = 's3://snowmock-example-bucket/' \
             credentials = (aws_key_id = '{secret}' aws_secret_key = '{secret}') \
             encryption = (type = 'AWS_CSE' master_key = '{secret}')"
        ),
    )
    .unwrap();
    let rows = describe(&svc, &token, "k");
    assert!(!format!("{rows:?}").contains(&secret), "{rows:?}");
    assert!(
        rows.iter().all(|row| row[0] != "STAGE_CREDENTIALS"),
        "{rows:?}"
    );
}
