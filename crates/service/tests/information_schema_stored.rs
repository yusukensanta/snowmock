//! Relations that are only stored are in `INFORMATION_SCHEMA.TABLES` (issue
//! #712), as recorded on Snowflake, 2026-12-27.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn materialized_dynamic_and_event_tables_are_listed() {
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
        "create table t (a int)",
        "create materialized view mv comment = 'm' as select a from t",
        "create dynamic table dt target_lag = 'downstream' warehouse = w as select a from t",
        "create transient dynamic table tdt target_lag = 'downstream' warehouse = w as select a from t",
        "create event table et",
        "create database long data_retention_time_in_days = 10",
        "create dynamic table long.public.a target_lag = 'downstream' warehouse = w as select 1 a",
        "create transient dynamic table long.public.b target_lag = 'downstream' warehouse = w as select 1 a",
        "create event table long.public.c data_retention_time_in_days = 5",
        "use schema d.public",
    ] {
        run(sql);
    }
    let out = run(
        "select table_name, table_type, is_dynamic, is_insertable_into, is_transient, comment \
         from information_schema.tables where table_schema = 'PUBLIC' order by table_name",
    );
    let rows: Vec<String> = out
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|cell| match cell {
                    Value::Text(text) => text.clone(),
                    _ => "-".to_string(),
                })
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect();
    assert_eq!(
        rows,
        [
            "DT|BASE TABLE|YES|NO|NO|-",
            "ET|EVENT TABLE|NO|YES|-|-",
            "MV|MATERIALIZED VIEW|NO|NO|-|m",
            "T|BASE TABLE|NO|YES|NO|-",
            "TDT|BASE TABLE|YES|NO|YES|-",
        ]
    );
    let days = run("select retention_time from long.information_schema.tables \
                    where table_schema = 'PUBLIC' order by table_name");
    let days: Vec<String> = days
        .rows
        .iter()
        .map(|row| format!("{:?}", row[0]))
        .collect();
    assert!(
        days[0].contains("10") && !days[1].contains("10") && days[2].contains('5'),
        "{days:?}"
    );
}
