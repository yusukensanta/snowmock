//! What `CREATE STAGE` and `CREATE FILE FORMAT` take behind the name (#1716), as
//! recorded on Snowflake, 2027-01-01.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

fn run(kind: &str, forms: &[&str], refused: &[(&str, &str)]) {
    let clock = VirtualClock::starting_at(Timestamp::from_micros(1_798_200_000_000_000));
    let svc = Service::new(Arc::new(clock));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let token = svc
        .login(&credentials, &RequestedContext::default())
        .unwrap()
        .session_token;
    for sql in ["create database d", "use schema d.public"] {
        svc.execute(&token, sql).unwrap();
    }
    for sql in [
        "create file format j type = json",
        "create stage named file_format = (format_name = j strip_outer_array = true)",
    ] {
        svc.execute(&token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error));
    }
    for clauses in forms {
        let sql = format!("create or replace {kind} o {clauses};");
        svc.execute(&token, &sql)
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error));
    }
    for (clauses, code) in refused {
        let sql = format!("create or replace {kind} o {clauses}");
        let failed = svc.execute(&token, &sql).err();
        let failed = failed.unwrap_or_else(|| panic!("{sql} ran"));
        assert_eq!(failed.error.code, *code, "{sql}: {}", failed.error);
    }
}

#[test]
fn a_stage_takes_and_refuses_the_words_as_snowflake_does() {
    run(
        "stage",
        &[
            "",
            "comment = 'as ), garbage'",
            "with comment = x",
            "comment = 'x' comment = 'y'",
            "file_format = (type = csv skip_header = 1), comment = 'c', directory = (enable = true)",
            "encryption = (type = 'snowflake_sse') copy_options = (on_error = continue)",
            "url = 's3://b/p/' credentials = (aws_key_id = 'k' aws_secret_key = 's')",
            "url = 's3://b/p/' use_privatelink_endpoint = false",
            "file_format = (type = csv type = csv trim_space = true trim_space = TRUE)",
            "file_format = (type = csv) file_format = (type = csv)",
        ],
        &[
            ("garbage", "001003"),
            ("comment 'x'", "001003"),
            (", comment = 'x'", "001003"),
            ("comment = 'x',", "001003"),
            ("copy grants", "001003"),
            ("with", "001003"),
            ("start = 5", "001003"),
            ("()", "001003"),
            ("comment = 1", "001008"),
            ("nonsense = 1", "001420"),
            ("data_retention_time_in_days = 1", "001420"),
            ("type = json", "001420"),
            ("file_format = (type = nope)", "001008"),
            ("encryption = (type = 'nope')", "001008"),
            ("directory = (nope = true)", "001006"),
            ("directory = (enable = 1)", "001008"),
            ("copy_options = (max_file_size = 10)", "002307"),
            (
                "file_format = (type = csv) file_format = (type = json)",
                "002308",
            ),
            ("file_format = (skip_header = 1 skip_header = 2)", "002308"),
        ],
    );
}

#[test]
fn a_file_format_takes_and_refuses_the_words_as_snowflake_does() {
    run(
        "file format",
        &[
            "",
            "with type = csv",
            "type = 'csv', skip_header = 1, comment = 'c'",
            "field_delimiter = '|' null_if = ('a', 'b')",
            "type = $$csv$$ skip_header = 1",
            "field_delimiter = none compression = 'gzip'",
            "type = json strip_outer_array = true null_if = 'x'",
            "type = parquet binary_as_text = false",
            "parse_header = true skip_header = 0 binary_format = utf8",
            "comment = 'a' comment = 'b' type = csv",
            "skip_header = 1 skip_header = 01",
            "type = CSV type = 'CSV' field_delimiter = 'a' field_delimiter = 'A'",
            "type = csv type = csv null_if = ('a') null_if = 'a' compression = gzip compression = 'gzip'",
        ],
        &[
            ("garbage", "001003"),
            ("copy grants", "001003"),
            ("tag (t = 'x')", "001003"),
            ("type = csv,", "001003"),
            ("comment = 'x'", "002029"),
            ("comment = 1", "001008"),
            ("nonsense = 1", "001420"),
            ("type = nope", "001008"),
            ("type = $$nope$$", "001008"),
            ("field_delimiter = 1", "001008"),
            ("skip_header = -1", "001008"),
            ("skip_header = '1'", "001008"),
            ("skip_blank_lines = 'true'", "001008"),
            ("compression = nope", "001008"),
            ("type = json skip_header = 1", "002135"),
            ("strip_outer_array = true", "002135"),
            ("type = csv binary_as_text = true", "002135"),
            ("type = csv header = true", "001006"),
            ("type = csv type = json", "002308"),
            ("type = csv type = CSV", "002308"),
            ("compression = gzip compression = 'GZIP'", "002308"),
            ("binary_format = hex binary_format = 'HEX'", "002308"),
            ("null_if = ('a') null_if = ('b')", "002308"),
            ("binary_format = nosuch", "002104"),
            ("parse_header = true skip_header = 1", "002350"),
        ],
    );
}
