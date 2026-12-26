//! `CLUSTER BY` and the retention time are kept and shown (issue #451),
//! as recorded on Snowflake, 2026-12-26.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, QueryOutcome, RequestedContext, Service};

fn session() -> (Service, String) {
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
    (svc, token)
}

fn run(svc: &Service, token: &str, sql: &str) -> QueryOutcome {
    svc.execute(token, sql)
        .unwrap_or_else(|e| panic!("{sql}: {}", e.error))
}

fn text(value: &Value) -> String {
    match value {
        Value::Null => "NULL".into(),
        Value::Text(t) => t.clone(),
        Value::Number { unscaled, .. } => unscaled.to_string(),
        other => format!("{other:?}"),
    }
}

/// `cluster_by|automatic_clustering|retention_time` of `SHOW TABLES`, and the
/// same from `INFORMATION_SCHEMA.TABLES`.
fn shown(svc: &Service, token: &str, table: &str) -> [String; 2] {
    let out = run(svc, token, &format!("show tables like '{table}'"));
    let cell = |name: &str| {
        let at = out.columns.iter().position(|c| c.name == name).unwrap();
        text(&out.rows[0][at])
    };
    let show = ["cluster_by", "automatic_clustering", "retention_time"]
        .map(cell)
        .join("|");
    let out = run(
        svc,
        token,
        &format!(
            "select clustering_key, auto_clustering_on, retention_time \
             from information_schema.tables where table_name = '{table}'"
        ),
    );
    let info: Vec<String> = out.rows[0].iter().map(text).collect();
    [show, info.join("|")]
}

#[test]
fn create_and_alter_keep_the_settings() {
    let (svc, token) = session();
    let check = |sql: &str, table: &str, key: &str, on: bool, days: &str| {
        run(&svc, &token, sql);
        let null = if key.is_empty() { "NULL" } else { key };
        let (show, info) = if on { ("ON", "YES") } else { ("OFF", "NO") };
        assert_eq!(
            shown(&svc, &token, table),
            [
                format!("{key}|{show}|{days}"),
                format!("{null}|{info}|{days}")
            ],
            "{sql}"
        );
    };
    check(
        "create table c (id int, s string, \"lo\" date) cluster by (id, upper(s),  \"lo\")",
        "C",
        "LINEAR(id, upper(s),  \"lo\")",
        true,
        "1",
    );
    check(
        "alter table c cluster by linear(date_trunc('month', \"lo\"), substr( s,1,2 ))",
        "C",
        "linear(date_trunc('month', \"lo\"), substr( s,1,2 ))",
        true,
        "1",
    );
    check(
        "alter table c suspend recluster",
        "C",
        "linear(date_trunc('month', \"lo\"), substr( s,1,2 ))",
        false,
        "1",
    );
    check(
        "alter table c resume recluster",
        "C",
        "linear(date_trunc('month', \"lo\"), substr( s,1,2 ))",
        true,
        "1",
    );
    check("alter table c drop clustering key", "C", "", false, "1");
    check(
        "alter table c set data_retention_time_in_days = 0",
        "C",
        "",
        false,
        "0",
    );
    check(
        "alter table c unset data_retention_time_in_days",
        "C",
        "",
        false,
        "1",
    );
    check(
        "create table c6 (id int, s string) cluster by LINEAR (  id ,\n s  ) data_retention_time_in_days = 0",
        "C6",
        "LINEAR (  id ,\n s  )",
        true,
        "0",
    );
    // `LIKE` takes the key and not the retention.
    check(
        "create table c7 like c6",
        "C7",
        "LINEAR (  id ,\n s  )",
        true,
        "1",
    );
    check(
        "create transient table c3 cluster by (lower(x)) data_retention_time_in_days = 0 as select 'a' as x",
        "C3",
        "LINEAR(lower(x))",
        true,
        "0",
    );
    check(
        "create table c9 (id int) cluster by   (  id  )",
        "C9",
        "LINEAR(  id  )",
        true,
        "1",
    );
}

/// The words for parts of a date are no columns, and an `ALTER` keeps the text
/// as written too.
#[test]
fn date_parts_and_strings_in_a_key() {
    let (svc, token) = session();
    run(&svc, &token, "create table t (d date, s string)");
    for key in [
        "trunc(d, month), last_day(d, year)",
        r"position('\n', s), replace(s, '''', '\\')",
    ] {
        run(&svc, &token, &format!("alter table t cluster by ({key})"));
        let [show, _] = shown(&svc, &token, "T");
        assert_eq!(show, format!("LINEAR({key})|ON|1"));
        run(
            &svc,
            &token,
            &format!("create or replace table u (d date, s string) cluster by ({key})"),
        );
        let [show, _] = shown(&svc, &token, "U");
        assert_eq!(show, format!("LINEAR({key})|ON|1"));
    }
    let error = svc.execute(&token, "alter table t\n cluster by (nope)");
    let message = error.map(|_| ()).unwrap_err().error.message;
    assert!(message.contains("line 2 at position 13"), "{message}");
}

#[test]
fn what_cannot_be_is_refused() {
    let (svc, token) = session();
    run(&svc, &token, "create table t (a int, b variant)");
    run(&svc, &token, "create table u (a int) cluster by (a)");
    for (sql, code, message) in [
        (
            "alter table t resume recluster",
            "003205",
            "Table 'T' is not clustered",
        ),
        (
            "alter table t cluster by (nope)",
            "000904",
            "invalid identifier 'NOPE'",
        ),
        (
            "alter table t cluster by (sum(a) + 1)",
            "003215",
            "Invalid clustering key (sum(a) + 1)",
        ),
        (
            "alter table t cluster by (random())",
            "003215",
            "Invalid clustering key RANDOM()",
        ),
        (
            "alter table t cluster by (b)",
            "003300",
            "Unsupported type 'VARIANT' for clustering keys",
        ),
        (
            "alter table u drop column a",
            "003203",
            "Cannot drop column 'A' which belongs to a clustering key",
        ),
        (
            "create transient table v (a int) data_retention_time_in_days = 2",
            "001008",
            "invalid value [2]",
        ),
        (
            "alter table t set data_retention_time_in_days = 91",
            "001048",
            "(90 day(s))",
        ),
    ] {
        let error = svc.execute(&token, sql).map(|_| ()).err().map(|e| e.error);
        let error = error.unwrap_or_else(|| panic!("{sql}: works"));
        assert_eq!(error.code, code, "{sql}: {}", error.message);
        assert!(error.message.contains(message), "{sql}: {}", error.message);
    }
}
