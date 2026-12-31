//! `DESCRIBE STAGE` and `SHOW STAGES` (#1317). `recorded_stages/desc_stage.tsv` holds what Snowflake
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

/// The columns of `SHOW STAGES` behind `schema_name`, but for `owner` and
/// `owner_role_type`, of the stage `name`.
fn shown(svc: &Service, token: &str, name: &str) -> String {
    let out = svc
        .execute(token, &format!("show stages like '{name}'"))
        .unwrap();
    assert_eq!(out.rows.len(), 1, "{name}");
    out.columns
        .iter()
        .zip(&out.rows[0])
        .skip(4)
        .filter(|(column, _)| !column.name.starts_with("owner"))
        .map(|(_, value)| match value {
            Value::Text(text) => text.clone(),
            Value::Null => "null".to_string(),
            other => panic!("{other:?}"),
        })
        .collect::<Vec<_>>()
        .join("|")
}

#[test]
fn stages_are_shown_as_recorded() {
    let (svc, token) = session();
    // url, has_credentials, has_encryption_key, comment, region, type, cloud,
    // notification_channel, storage_integration, endpoint, directory_enabled
    for (name, create, recorded) in [
        (
            "plain",
            "stage plain",
            "|N|N||null|INTERNAL|null|null|null|null|N",
        ),
        (
            "csv_set",
            "stage csv_set directory = (enable = TRUE) comment = 'c'",
            "|N|N|c|null|INTERNAL|null|null|null|null|Y",
        ),
        (
            "dir_off",
            "stage dir_off directory = (enable = FALSE) encryption = (type = 'SNOWFLAKE_SSE')",
            "|N|N||null|INTERNAL NO CSE|null|null|null|null|N",
        ),
        (
            "full",
            "stage full encryption = (type = 'SNOWFLAKE_FULL')",
            "|N|N||null|INTERNAL|null|null|null|null|N",
        ),
        (
            "tmp",
            "temporary stage tmp",
            "|N|N||null|INTERNAL TEMPORARY|null|null|null|null|N",
        ),
        (
            "ts",
            "temporary stage ts encryption = (type = 'SNOWFLAKE_SSE')",
            "|N|N||null|INTERNAL NO CSE TEMPORARY|null|null|null|null|N",
        ),
        (
            "ext",
            "stage ext url = 's3://snowmock-example-bucket/p/'",
            "s3://snowmock-example-bucket/p/|N|N||null|EXTERNAL|AWS|null|null|null|N",
        ),
        (
            "az",
            "stage az url = 'azure://snowmockexample.blob.core.windows.net/c/'",
            "azure://snowmockexample.blob.core.windows.net/c/|N|N||unknown|EXTERNAL|AZURE|null|null|null|N",
        ),
    ] {
        svc.execute(&token, &format!("create {create}")).unwrap();
        assert_eq!(shown(&svc, &token, name), recorded, "{name}");
    }
}

#[test]
fn a_stage_with_keys_says_so_and_no_more() {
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
    assert_eq!(
        shown(&svc, &token, "k"),
        "s3://snowmock-example-bucket/|Y|Y||null|EXTERNAL|AWS|null|null|null|N"
    );
}

/// `ALTER STAGE … SET DIRECTORY` changes the properties that it names and keeps
/// the others (#1574, recorded 2026-12-31).
#[test]
fn setting_a_property_of_the_directory_table_keeps_the_others() {
    let (svc, token) = session();
    let run = |sql: &str| {
        svc.execute(&token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error))
    };
    run("create table t (a int)");
    for (statement, enable, auto_refresh) in [
        (
            "create stage s directory = (enable = true)",
            "true",
            "false",
        ),
        (
            "alter stage s set directory = (auto_refresh = false)",
            "true",
            "false",
        ),
        (
            "alter stage s set directory = (enable = false)",
            "false",
            "false",
        ),
        (
            "alter stage s set directory = (auto_refresh = true)",
            "false",
            "true",
        ),
        ("create or replace stage s", "false", "false"),
        (
            "alter stage s set directory = (auto_refresh = false)",
            "false",
            "false",
        ),
        (
            "alter stage s set directory = (enable = true)",
            "true",
            "false",
        ),
        ("alter stage s set comment = 'c'", "true", "false"),
    ] {
        run(statement);
        let rows = describe(&svc, &token, "s");
        let shown: Vec<&str> = rows
            .iter()
            .filter(|row| row[0] == "DIRECTORY")
            .map(|row| row[3].as_str())
            .collect();
        assert_eq!(shown, [enable, auto_refresh], "{statement}");
        let flag = if enable == "true" { "Y" } else { "N" };
        let show = run("show stages like 's'");
        let at = show
            .columns
            .iter()
            .position(|c| c.name == "directory_enabled")
            .unwrap();
        assert_eq!(show.rows[0][at], Value::Text(flag.into()), "{statement}");
        let listed = run("select directory_enabled from information_schema.stages \
             where stage_name = 'S'");
        // NULL for a stage that was created without the option.
        let want = if statement == "create or replace stage s" {
            Value::Null
        } else {
            Value::Boolean(enable == "true")
        };
        assert_eq!(listed.rows[0][0], want, "{statement}");
    }
    // A quoted value is kept as one, and a comment doesn't hide `ENABLE`.
    run(
        "create or replace stage s directory = (enable = /* on */ true -- c\n \
         auto_refresh = true notification_integration = 'N')",
    );
    let enabled = "select directory_enabled from information_schema.stages \
                   where stage_name = 'S'";
    assert_eq!(run(enabled).rows[0][0], Value::Boolean(true));
    run("alter stage s set directory = (auto_refresh = 'false')");
    assert_eq!(run(enabled).rows[0][0], Value::Boolean(true));
    // A stage that only had another property set has no directory table.
    run("create or replace stage s");
    run("alter stage s set directory = (auto_refresh = true)");
    let error = svc.execute(&token, "create stream x on stage s");
    assert_eq!(error.map(|_| ()).unwrap_err().error.code, "393901");
}
