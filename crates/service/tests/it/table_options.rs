//! `CHANGE_TRACKING` and `ENABLE_SCHEMA_EVOLUTION` as `SHOW TABLES` has them
//! (issue #625), as recorded on Snowflake, 2026-12-27.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn show_tables_has_the_flags_of_a_table() {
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
    let run = |sql: &str| {
        svc.execute(&token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error))
    };
    for sql in [
        "create database d",
        "use schema d.public",
        "create table t1 (a int) change_tracking = true enable_schema_evolution = true",
        "create table t2 (a int) change_tracking = false",
        "create table t3 (a int)",
        "create stream s3 on table t3",
        "create table t5 like t1",
        "create table t6 clone t1",
        "create table t7 clone t1 change_tracking = false",
        "create table u (a int)",
        "create view w as select * from u",
        "create view x as select * from w",
        "create stream s on view x",
        "create schema c clone public",
    ] {
        run(sql);
    }
    let flags = |sql: &str| {
        let out = run(sql);
        let at = |name: &str| out.columns.iter().position(|c| c.name == name).unwrap();
        let cell = |row: &[Value], name: &str| match &row[at(name)] {
            Value::Text(text) => text.clone(),
            other => format!("{other:?}"),
        };
        out.rows
            .iter()
            .map(|row| {
                ["name", "change_tracking", "enable_schema_evolution"]
                    .map(|name| cell(row, name))
                    .join(" ")
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        flags("show tables in schema d.public"),
        [
            "T1 ON Y", "T2 OFF N", "T3 ON N", "T5 OFF N", "T6 ON N", "T7 OFF N", "U ON N"
        ]
    );
    assert_eq!(flags("show tables in schema d.c")[0], "T1 ON N");
}

/// The properties of `ALTER TABLE ... SET`, and the words of `CREATE TABLE` that
/// the parser doesn't read (#1716, recorded 2027-01-01).
#[test]
#[allow(clippy::too_many_lines)] // One list of statements and what each answers.
fn a_table_takes_and_refuses_the_words_as_snowflake_does() {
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
    let run = |sql: &str| {
        svc.execute(&token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error))
    };
    let code = |sql: &str| {
        svc.execute(&token, sql)
            .err()
            .unwrap_or_else(|| panic!("{sql} ran"))
            .error
            .code
    };
    for sql in [
        "create database d",
        "use schema d.public",
        "create table t (a int)",
        "create view v as select * from t",
        "alter table t set comment = MiXed",
        "alter table t set comment = 'a' comment = 'b', change_tracking = true;",
        "alter table if exists t set enable_schema_evolution = TRUE data_retention_time_in_days = 1 data_retention_time_in_days = 0",
        "alter table t set error_logging = false stage_file_format = (type = csv)",
        "alter table t set data_retention_time_in_days = null",
        "alter table t set enable_data_compaction = true",
        "alter table if exists nosuch set comment = x",
    ] {
        run(sql);
    }
    for sql in [
        "create or replace table c1 (a int) comment = MiXed",
        r#"create or replace table c2 (a int) comment = "Quo 'Ted\""#,
        "create or replace temporary table c3 (a int)\ncomment=x",
        "create or replace table c4 (a int) copy tags error_logging = false",
        "create or replace table c5 (a int) stage_file_format = (type = 'CSV') comment = x",
        "create or replace table c6 comment = x change_tracking = true enable_schema_evolution = true as select 1 a",
        "create or replace table c7 (comment varchar) as select 'comment = y'",
        "create or replace sequence q comment = MiXed",
        "alter sequence q set comment = other",
    ] {
        run(sql);
    }
    // The settings of a CTAS are kept.
    let out = run("show tables like 'c6' in schema d.public");
    for column in ["change_tracking", "enable_schema_evolution"] {
        let at = out.columns.iter().position(|c| c.name == column).unwrap();
        let on = if column == "change_tracking" {
            "ON"
        } else {
            "Y"
        };
        assert_eq!(out.rows[0][at], Value::Text(on.into()), "{column}");
    }
    let comment = |name: &str| {
        let out = run(&format!(
            "select comment from d.information_schema.tables where table_name = '{name}' \
             union all select comment from d.information_schema.sequences where sequence_name = '{name}'"
        ));
        out.rows[0][0].clone()
    };
    for (name, expected) in [
        ("T", "b"),
        ("C1", "MIXED"),
        ("C2", "Quo 'Ted\\"),
        ("C3", "X"),
        ("C5", "X"),
        ("C6", "X"),
        ("Q", "OTHER"),
    ] {
        assert_eq!(comment(name), Value::Text(expected.into()), "{name}");
    }
    // A long way from the key to the word, and the last of two settings.
    run(&format!(
        "create or replace table c8 (a int) comment = /* {} */ long",
        "x".repeat(70_000)
    ));
    assert_eq!(comment("C8"), Value::Text("LONG".into()));
    run("create stream s on table t");
    run("alter table t set change_tracking = false change_tracking = true");
    assert_eq!(
        code("create table e (a int); update t set comment = 1"),
        "000008"
    );
    // A `;` is no value: what follows it isn't this statement's to read.
    assert_ne!(
        code("create table e (a int) comment = ; update t set comment = 1"),
        "001008"
    );
    for (sql, expected) in [
        ("alter table t set nonsense = 1", "001420"),
        (
            "alter table t set change_tracking = 1, nonsense = 1",
            "001420",
        ),
        ("alter table t set directory = (enable = true)", "001420"),
        ("alter table t set file_format = (type = csv)", "000002"),
        ("alter table t set comment = 1", "001008"),
        ("alter table t set comment = true", "001008"),
        ("alter table t set change_tracking = 'TRUE'", "001008"),
        (
            "alter table t set data_retention_time_in_days = -1",
            "001008",
        ),
        (
            "alter table t set data_retention_time_in_days = 1.5",
            "001008",
        ),
        ("alter table t set comment = 'x',", "001003"),
        ("alter table t set comment = 'x' copy grants", "001003"),
        ("alter table v set change_tracking = true", "002203"),
        ("alter table v set error_logging = false", "002203"),
        ("alter table nosuch set comment = x", "002003"),
        ("alter table t set change_tracking = false", "SNOWMOCK-0001"),
        ("alter table t set error_logging = true", "SNOWMOCK-0001"),
        (
            "alter table t set default_ddl_collation = 'en'",
            "SNOWMOCK-0001",
        ),
        (
            "alter table t set stage_copy_options = (on_error = continue)",
            "SNOWMOCK-0001",
        ),
        ("create or replace table e (a int) comment = 1", "001008"),
        (
            "create or replace table e (a int) comment = select",
            "001003",
        ),
        (
            "create or replace table e (a int) error_logging = true",
            "SNOWMOCK-0001",
        ),
        (
            "create or replace table e (a int) stage_file_format = (type = json)",
            "SNOWMOCK-0001",
        ),
        ("create or replace sequence e comment = 1", "001008"),
    ] {
        assert_eq!(code(sql), expected, "{sql}");
    }
}
