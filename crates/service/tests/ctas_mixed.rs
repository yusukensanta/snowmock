//! A column list of `CREATE TABLE … AS SELECT` in which some names have no type
//! (issue #712), as recorded on Snowflake, 2026-12-27.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn a_name_without_a_type_has_the_type_of_the_query() {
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
    let columns = |create: &str| {
        run(create);
        let out = run(
            "select column_name, data_type, coalesce(character_maximum_length, numeric_precision), \
             coalesce(numeric_scale, 0), coalesce(comment, '') from information_schema.columns \
             where table_name = 'C' order by ordinal_position",
        );
        out.rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(|cell| match cell {
                        Value::Text(text) => text.clone(),
                        Value::Number { unscaled, .. } => unscaled.to_string(),
                        other => format!("{other:?}"),
                    })
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect::<Vec<_>>()
    };
    run("create database d");
    run("use schema d.public");
    assert_eq!(
        columns("create or replace table c (a int, b) as select '1', 2::number(1,0)"),
        ["A NUMBER 38 0 ", "B NUMBER 1 0 "]
    );
    assert_eq!(
        columns("create or replace table c (a, b varchar(3) comment 'x') as select 1.5, 2"),
        ["A NUMBER 2 1 ", "B TEXT 3 0 x"]
    );
    assert_eq!(
        columns(
            "create or replace table c (a comment 'ca', \"b\") as select 1::number(1,0), 2::number(1,0)"
        ),
        ["A NUMBER 1 0 ca", "b NUMBER 1 0 "]
    );
    // Another constraint on such a name is Snowflake's syntax error.
    let error = svc
        .execute(
            &token,
            "create or replace table c (a not null, b) as select 1, 2",
        )
        .unwrap_err()
        .error;
    assert_eq!(error.code, "001003", "{}", error.message);
    // A table's keys count for a name without a type too.
    run("create table p (id number(1,0) primary key)");
    run(
        "create or replace table c (a, b int, foreign key (a) references p (id)) \
         as select 1::number(1,0), 2",
    );
    let error = svc
        .execute(
            &token,
            "create or replace table c (id, n int, primary key (id)) as select null, 1",
        )
        .unwrap_err()
        .error;
    assert_eq!(error.code, "100072", "{}", error.message);
}
