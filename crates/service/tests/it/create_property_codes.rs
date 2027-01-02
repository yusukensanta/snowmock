//! The codes of a `CREATE` that fails for a property, and what a table, a tag and
//! a stream refuse that ran (#1716), as recorded on Snowflake, 2027-01-01.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn a_property_fails_with_snowflakes_code() {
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
    for sql in [
        "create database d",
        "use schema d.public",
        "create table base (id int)",
        // Forms that stay.
        "create or replace table t (a int default 1, b varchar comment 'x') comment = 'y' \
         data_retention_time_in_days = 1 cluster by (a)",
        "create or replace table t comment = 'a () b' as select 1 as a, current_date() as d",
        "create or replace table c (a int) data_retention_time_in_days = 1, comment = 'c'",
        "create or replace table c (a int) comment = 'c', change_tracking = false,",
        "create or replace table c (a int) enable_data_compaction = true",
        "create or replace table c comment = 'c', change_tracking = true as select 1 as a",
        "select 1 ->> create or replace table identifier('c') (a int)",
        "create or replace sequence q with start = 1 increment = 1 comment = 'c'",
        "create or replace tag g comment = 'c'",
        "create or replace stream s on table base data_retention_time_in_days = 1",
    ] {
        svc.execute(&token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error));
    }
    for (sql, code) in [
        ("create table e (a int) nonsense = 1", "001420"),
        ("create table e (a int) change_tracking = 'yes'", "001008"),
        (
            "create table e (a int) file_format = (type = csv)",
            "000002",
        ),
        ("create table e (a int) start = 5", "001003"),
        ("create table e (a int) comment 'x'", "001003"),
        ("create table e (a int) ()", "001003"),
        ("create table e (a int) (b int)", "001003"),
        (
            "create table e (a int) enable_data_compaction = true enable_data_compaction = true",
            "001424",
        ),
        ("create table e (a int), comment = 'c'", "001003"),
        (
            "create table e (a int) cluster by (a), comment = 'c'",
            "001003",
        ),
        (
            "create table e (a int) copy grants, comment = 'c'",
            "001003",
        ),
        ("create table e () as select 1", "001003"),
        (
            "create table e (a int) comment = 'x' comment = 'y'",
            "001424",
        ),
        ("create sequence e nonsense = 1", "001420"),
        ("create sequence e comment = 'x', nonsense = 1", "001420"),
        (
            "create sequence e data_retention_time_in_days = 0",
            "001009",
        ),
        (
            "create sequence e data_retention_time_in_days = '1'",
            "001008",
        ),
        ("create sequence e with", "001003"),
        ("create tag e data_retention_time_in_days = 0", "001009"),
        ("create tag e default_ddl_collation = 'en'", "001009"),
        ("create tag e comment = 1", "001008"),
        (
            "create tag e change_tracking = true data_retention_time_in_days = 1",
            "001420",
        ),
        ("create tag e start = 5", "001003"),
        (
            "create stream e on table base default_ddl_collation = 'en'",
            "001009",
        ),
        (
            "create stream e on table base data_retention_time_in_days = '1'",
            "001008",
        ),
    ] {
        let failed = svc.execute(&token, sql).err();
        let failed = failed.unwrap_or_else(|| panic!("{sql} ran"));
        assert_eq!(failed.error.code, code, "{sql}: {}", failed.error);
    }
}
