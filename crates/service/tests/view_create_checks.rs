//! `CREATE VIEW` fails only where Snowflake's would: a view over what snowmock
//! keeps and can't read is created, and fails when it is read (#405).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn a_view_over_what_snowmock_cannot_read_is_created() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        1_798_200_000_000_000,
    ))));
    let token = svc
        .login(
            &Credentials {
                account: None,
                user: Some("views".into()),
            },
            &RequestedContext::default(),
        )
        .unwrap()
        .session_token;
    for sql in [
        "create database d",
        "use schema d.public",
        "create table t (a int)",
        "create stream st on table t",
        "create stage sg",
        "create view w1 as select * from st",
        "create view w2 as select * from snowflake.account_usage.query_history",
        "create view w3 as select * from snowflake_sample_data.tpch_sf1.nation",
        "create view w4 as select * from directory(@sg)",
    ] {
        if let Err(e) = svc.execute(&token, sql) {
            panic!("{sql}: {}", e.error.message);
        }
    }
}
