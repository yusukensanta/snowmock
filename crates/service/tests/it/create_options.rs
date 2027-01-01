//! An option of a `CREATE` or `ALTER` that snowmock doesn't keep is refused,
//! not dropped (#986).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

struct Session(Service, String);

impl Session {
    fn new() -> Self {
        let clock = VirtualClock::starting_at(Timestamp::from_micros(0));
        let service = Service::new(Arc::new(clock));
        let credentials = Credentials {
            account: None,
            user: Some("options".into()),
        };
        let login = service.login(&credentials, &RequestedContext::default());
        let session = Self(service, login.unwrap().session_token);
        session.run("create database d");
        session.run("use schema d.public");
        session
    }

    fn run(&self, sql: &str) {
        self.0.execute(&self.1, sql).unwrap();
    }

    fn code(&self, sql: &str) -> String {
        match self.0.execute(&self.1, sql) {
            Ok(_) => "ok".to_string(),
            Err(failed) => failed.error.code,
        }
    }
}

#[test]
fn an_option_that_is_not_kept_is_refused() {
    let s = Session::new();
    s.run("create table base (a int primary key, b int)");
    for sql in [
        "create database x max_data_extension_time_in_days = 7",
        "create database x external_volume = 'v'",
        "create database x catalog = 'c'",
        "create database x replace_invalid_characters = true",
        "create database x default_ddl_collation = 'en'",
        "create database x storage_serialization_policy = optimized",
        "create database x catalog_sync = 'c'",
        "create database x with tag (t = 'v')",
        "create database x with contact (a = b)",
        "create schema x with managed access",
        "create schema x with (a = 'b')",
        "create schema x options (a = 'b')",
        "create schema x default collate 'en'",
        "create table x (a int) max_data_extension_time_in_days = 7",
        "create table x (a int) default_ddl_collation = 'en'",
        "create table x (a int) with tag (t = 'v')",
        "create table x (a int) with row access policy p on (a)",
        "create table x (a int) with aggregation policy p",
        "create table x (a int) with storage lifecycle policy p on (a)",
        "create table x (a int) external_volume = 'v'",
        "create table x (a int) base_location = 'b'",
        "create table x (a int) catalog = 'c'",
        "create table x (a int) catalog_sync = 'c'",
        "create table x (a int) storage_serialization_policy = optimized",
        "create table x (a int) target_lag = '1 minute'",
        "create table x (a int) warehouse = w",
        "create table x (a int) refresh_mode = auto",
        "create table x (a int) initialize = on_create",
        "create table x (a int) require user",
        "create table x (a int) on commit drop",
        "create unlogged table x (a int)",
        "create multiset table x (a int)",
        "alter table base drop primary key restrict",
        "alter table base drop column b restrict",
    ] {
        assert_eq!(s.code(sql), "SNOWMOCK-0001", "{sql}");
    }
}

/// A value that is the default loses nothing.
#[test]
fn the_default_of_an_option_is_taken() {
    let s = Session::new();
    for sql in [
        "create database a data_retention_time_in_days = 1",
        "create schema b data_retention_time_in_days = 1 comment = 'c'",
        "create table c (a int) change_tracking = false enable_schema_evolution = false",
        "create table e (a int, b int, primary key (a))",
        "create table f like e change_tracking = false",
        "create volatile table g as select 1 a",
        "create volatile table h like e",
        "alter table e drop column b cascade",
        "alter table e drop primary key cascade",
    ] {
        assert_eq!(s.code(sql), "ok", "{sql}");
    }
}

/// `VOLATILE` is another word for `TEMPORARY` (recorded 2026-12-27).
#[test]
fn a_volatile_table_is_temporary() {
    let s = Session::new();
    s.run("create volatile table v (a int)");
    let shown = s.0.execute(&s.1, "show tables like 'v'").unwrap();
    let kind = shown.columns.iter().position(|c| c.name == "kind").unwrap();
    assert_eq!(shown.rows[0][kind], snowmock_core::Value::text("TEMPORARY"));
}

/// These four take no `WITH`, also not in front of their tags (recorded 2027-01-01).
#[test]
fn no_with_for_rules_and_login_policies() {
    let svc = snowmock_service::Service::new(std::sync::Arc::new(
        snowmock_core::VirtualClock::starting_at(snowmock_core::Timestamp::from_micros(0)),
    ));
    let credentials = snowmock_service::Credentials {
        account: None,
        user: Some("with".into()),
    };
    let login = svc.login(&credentials, &snowmock_service::RequestedContext::default());
    let token = login.unwrap().session_token;
    svc.execute(&token, "create database d").unwrap();
    let rule = "mode = egress type = host_port value_list = ('example.com:443')";
    for (kind, properties) in [
        ("network rule", rule),
        ("password policy", "password_min_length = 10"),
        ("session policy", "session_idle_timeout_mins = 30"),
        ("authentication policy", "comment = 'c'"),
    ] {
        let create = format!("create or replace {kind} d.public.x");
        let sql = format!("{create} {properties} comment = 'with'");
        if kind != "authentication policy" {
            assert!(svc.execute(&token, &sql).is_ok(), "{sql}");
        }
        for (front, behind) in [
            ("", "with comment = 'c'"),
            ("with tag (d.public.g = 'v')", ""),
            ("", "with"),
        ] {
            let sql = format!("{create} {front} {properties} {behind}");
            let at = sql.find("with").unwrap();
            assert_eq!(
                svc.execute(&token, &sql).unwrap_err().error.message,
                format!(
                    "SQL compilation error:\nsyntax error line 1 at position {at} unexpected 'with'."
                ),
                "{sql}"
            );
        }
    }
}
