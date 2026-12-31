//! `SHOW AS RESOURCE`: an object as the REST API describes it, one JSON text a row.
//! `recorded_resources/` holds what Snowflake answered (recorded 2026-12-28 and
//! 2026-12-29, the role's name replaced) for the objects made below.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use serde_json::{Map, Value as Json};
use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

/// The fields of Snowflake's that snowmock leaves out: it keeps nothing they
/// could be filled from (`docs/internals/rest-api.md`).
const NOT_KEPT: [&str; 23] = [
    "default_ddl_collation",
    "log_level",
    "max_data_extension_time_in_days",
    "suspend_task_after_num_failures",
    "trace_level",
    "user_task_managed_initial_warehouse_size",
    "user_task_timeout_ms",
    "serverless_task_min_statement_size",
    "serverless_task_max_statement_size",
    "external_volume",
    "catalog",
    "iceberg_version_default",
    "time_travel_timestamp_source",
    "iceberg_merge_on_read_behavior",
    "storage_serialization_policy",
    "catalog_sync",
    "enable_data_compaction",
    "replace_invalid_characters",
    "iceberg_query_freshness_policy",
    "iceberg_query_refresh_seconds",
    "classification_profile",
    "catalog_sync_namespace_mode",
    "catalog_sync_namespace_flatten_delimiter",
];

fn session_at(at: Timestamp) -> (Service, String) {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(at)));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let token = svc
        .login(&credentials, &RequestedContext::default())
        .unwrap()
        .session_token;
    (svc, token)
}

fn session() -> (Service, String) {
    let (svc, token) = session_at(Timestamp::from_micros(1_798_490_729_320_000));
    for sql in [
        r#"create database "SNOWMOCK_REST1214 ""Q""""#,
        r#"create database "SNOWMOCK_REST1214 mixed""#,
        r#"create database "snowmock_rest1214_low""#,
        r#"create database snowmock_rest1214_a comment = 'it''s "quoted"'"#,
        "create transient database snowmock_rest1214_b data_retention_time_in_days = 0",
    ] {
        svc.execute(&token, sql).unwrap();
    }
    (svc, token)
}

fn resources(svc: &Service, token: &str, sql: &str) -> Vec<Map<String, Json>> {
    let out = svc.execute(token, sql).unwrap();
    let columns: Vec<_> = out.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(columns, ["As Resource"]);
    out.rows
        .iter()
        .map(|row| match &row[0] {
            Value::Text(text) => serde_json::from_str(text).unwrap(),
            other => panic!("{other:?}"),
        })
        .collect()
}

#[test]
fn databases_have_the_recorded_fields() {
    let (svc, token) = session();
    let got = resources(
        &svc,
        &token,
        "show as resource databases like 'snowmock_rest1214%' -- catalog api",
    );
    let recorded: Vec<Map<String, Json>> = include_str!("../recorded_resources/databases.jsonl")
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(got.len(), recorded.len());
    for (got, recorded) in got.iter().zip(&recorded) {
        for (field, value) in recorded {
            // When, and whose, are the account's; the session is in the last one made.
            let own = ["created_on", "owner", "is_current"].contains(&field.as_str());
            if NOT_KEPT.contains(&field.as_str()) {
                assert!(!got.contains_key(field), "{field}");
            } else if field == "object_visibility" || !own {
                assert_eq!(got.get(field), Some(value), "{field}");
            } else {
                assert!(got.contains_key(field), "{field}");
            }
        }
        assert!(
            got.keys().all(|field| recorded.contains_key(field)),
            "{got:?}"
        );
    }
    assert_eq!(got[2]["created_on"], "2026-12-28T20:45:29.320+00:00");
    // The last database made is the current one.
    assert_eq!(got[3]["is_current"], true);
}

#[test]
fn the_filters_are_those_of_show() {
    let (svc, token) = session();
    let sql = "show as resource databases starts with 'SNOWMOCK_REST1214' \
               limit 1 from 'SNOWMOCK_REST1214_A'";
    let got = resources(&svc, &token, sql);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0]["name"], "SNOWMOCK_REST1214_B");
    let none = resources(&svc, &token, "show as resource databases like 'none'");
    assert_eq!(none.len(), 0);
}

#[test]
fn schemas_have_the_recorded_fields() {
    let at = Timestamp::from_micros(1_798_565_812_413_000);
    let (svc, token) = session_at(at);
    for sql in [
        "create database snowmock_rest1214_s",
        r#"create schema a comment = 'it''s "quoted"'"#,
        "create transient schema b data_retention_time_in_days = 0",
        r#"create schema "mixed Case""#,
    ] {
        svc.execute(&token, sql).unwrap();
    }
    let got = resources(
        &svc,
        &token,
        "show as resource schemas in database snowmock_rest1214_s",
    );
    let recorded: Vec<Map<String, Json>> = include_str!("../recorded_resources/schemas.jsonl")
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(got.len(), recorded.len());
    for (got, recorded) in got.iter().zip(&recorded) {
        for (field, value) in recorded {
            let own = ["created_on", "owner", "is_current"].contains(&field.as_str());
            // Managed access, which the last schema had, is not kept.
            let managed = got["name"] == "\"mixed Case\""
                && ["options", "managed_access"].contains(&field.as_str());
            if field == "pipe_execution_paused" || NOT_KEPT.contains(&field.as_str()) {
                assert!(!got.contains_key(field), "{field}");
            } else if field == "object_visibility" || !(own || managed) {
                assert_eq!(got.get(field), Some(value), "{field} of {got:?}");
            } else {
                assert!(got.contains_key(field), "{field}");
            }
        }
        assert!(
            got.keys().all(|field| recorded.contains_key(field)),
            "{got:?}"
        );
    }
}

/// What only the account could say: when, whose, how large as stored, and the
/// names that it gave to constraints.
fn without_own(mut table: Map<String, Json>) -> Map<String, Json> {
    for field in ["created_on", "owner", "bytes"] {
        assert!(table.remove(field).is_some(), "{field}");
    }
    let constraints = table.get_mut("constraints").and_then(Json::as_array_mut);
    for constraint in constraints.into_iter().flatten() {
        let name = constraint["name"].as_str().unwrap();
        if name.starts_with("SYS_CONSTRAINT_") {
            constraint["name"] = "SYS_CONSTRAINT_".into();
        }
    }
    table
}

#[test]
fn tables_have_the_recorded_fields() {
    let (svc, token) = session();
    for sql in [
        "create database rec_db",
        "create schema rest1214_tables",
        "create sequence s",
        r#"create table a (id number(10,0) not null primary key,
            name varchar(20) default 'x' comment 'it''s', n int autoincrement start 5 increment 2,
            "low" timestamp_ntz, u varchar unique) comment = 'the a'"#,
        r#"create transient table "mixed Case" (i int, j float, k boolean, l date, m variant,
            constraint pk primary key (i, j)) cluster by (I, J) change_tracking = true
            data_retention_time_in_days = 0"#,
        "insert into a (id) values (1), (2)",
        "create table c (x number(10,0) references a(id), y int default s.nextval, b binary,
            t time(3), tz timestamp_tz, o object, r array, v varchar(5)) cluster by (SUBSTR(V, 1, 2))",
    ] {
        svc.execute(&token, sql).unwrap();
    }
    let got = resources(
        &svc,
        &token,
        "show as resource tables in schema rec_db.rest1214_tables",
    );
    let recorded: Vec<Map<String, Json>> = include_str!("../recorded_resources/tables.jsonl")
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(got.len(), recorded.len());
    for (got, mut recorded) in got.into_iter().zip(recorded) {
        for field in [
            "max_data_extension_time_in_days",
            "default_ddl_collation",
            "data_metric_schedule",
        ] {
            assert!(
                recorded.remove(field).is_some() && !got.contains_key(field),
                "{field}"
            );
        }
        // A collation is not kept.
        if recorded["name"] == "C" {
            recorded["columns"][7]["collate"] = Json::Null;
        }
        assert_eq!(without_own(got), without_own(recorded));
    }
}

/// A session's temporary table is kept apart from the others, and the views of
/// `INFORMATION_SCHEMA` are no tables.
#[test]
fn a_temporary_table_is_listed_and_information_schema_has_none() {
    let (svc, token) = session();
    for sql in ["create database d", "create temporary table t (i int)"] {
        svc.execute(&token, sql).unwrap();
    }
    let got = resources(&svc, &token, "show as resource tables");
    assert_eq!(
        (&got[0]["name"], &got[0]["kind"]),
        (&"T".into(), &"TEMPORARY".into())
    );
    let none = resources(
        &svc,
        &token,
        "show as resource tables in schema d.information_schema",
    );
    assert_eq!(none.len(), 0);
    for sql in [
        "show as resource tables in database d",
        "show as resource tables in account",
    ] {
        assert_eq!(resources(&svc, &token, sql).len(), 1, "{sql}");
    }
}

fn tables(svc: &Service, token: &str, statements: &[&str]) -> Vec<Map<String, Json>> {
    for sql in statements {
        svc.execute(token, sql).unwrap();
    }
    resources(svc, token, "show as resource tables")
}

/// `SHOW TABLES` still lists the table that a view of the same name hides.
#[test]
fn a_table_behind_a_temporary_view_is_listed() {
    let (svc, token) = session();
    let got = tables(
        &svc,
        &token,
        &[
            "create database d",
            "create table t (i int)",
            "create temporary view t as select 1 x",
        ],
    );
    assert_eq!(got.len(), 1);
    assert_eq!(got[0]["columns"][0]["name"], "I");
}

/// A foreign key whose table was dropped or made again is no key any more.
#[test]
fn a_foreign_key_without_its_table_is_not_listed() {
    let (svc, token) = session();
    let got = tables(
        &svc,
        &token,
        &[
            "create database d",
            "create table p (id int primary key)",
            "create table c (x int references p (id))",
            "drop table p",
        ],
    );
    assert_eq!(got[0]["constraints"], Json::Null);
}

#[test]
fn a_clustering_key_with_linear_written_is_its_parts() {
    let (svc, token) = session();
    let got = tables(
        &svc,
        &token,
        &[
            "create database d",
            "create table l (a int, b int) cluster by linear(a, b)",
            "create table m (a int, b int) cluster by LINEAR (a, b)",
            r#"create table n ("a" int, a int) cluster by (A)"#,
        ],
    );
    for table in &got[..2] {
        assert_eq!(table["cluster_by"], serde_json::json!(["A", "B"]));
        assert_eq!(table["cluster_by_raw"], "(a, b)");
    }
    assert_eq!(got[2]["cluster_by"], serde_json::json!(["A"]));
}

#[test]
fn views_have_the_recorded_fields() {
    let (svc, token) = session();
    for sql in [
        "create database rec_db",
        "create schema rest1214_views",
        "CREATE VIEW REC_DB.REST1214_VIEWS.A AS SELECT 1 AS ID, 'x' AS NAME, CAST(1.5 AS NUMBER(10,2)) AS N",
        r#"CREATE SECURE VIEW REC_DB.REST1214_VIEWS."mixed Case" (I COMMENT 'it''s', "low") comment = 'the b' AS SELECT 1, CURRENT_DATE"#,
        "CREATE RECURSIVE VIEW REC_DB.REST1214_VIEWS.R (N) AS SELECT 1 UNION ALL SELECT N + 1 FROM R WHERE N < 3",
        "create table t (i int)",
        "create or replace view REC_DB.REST1214_VIEWS.V copy grants as select * from REC_DB.REST1214_VIEWS.T;",
        // A view keeps its columns when what it reads is gone.
        "drop table t",
    ] {
        svc.execute(&token, sql).unwrap();
    }
    let got = resources(
        &svc,
        &token,
        "show as resource views in schema rec_db.rest1214_views",
    );
    let recorded: Vec<Map<String, Json>> = include_str!("../recorded_resources/views.jsonl")
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(got.len(), recorded.len());
    for (mut got, mut recorded) in got.into_iter().zip(recorded) {
        assert!(recorded.remove("data_metric_schedule").is_some());
        for field in ["created_on", "owner"] {
            assert!(
                got.remove(field).is_some() && recorded.remove(field).is_some(),
                "{field}"
            );
        }
        // A whole number that the query writes is as wide as it is on Snowflake,
        // and of the widest type here.
        for column in recorded["columns"].as_array_mut().unwrap() {
            if column["datatype"] == "NUMBER(1,0)" {
                column["datatype"] = "NUMBER(38,0)".into();
            }
        }
        assert_eq!(got, recorded);
    }
}

/// `SHOW VIEWS` lists the views of `INFORMATION_SCHEMA` too.
#[test]
fn a_view_of_information_schema_has_no_statement() {
    let (svc, token) = session();
    svc.execute(&token, "create database d").unwrap();
    let sql = "show as resource views like 'enabled_roles' in schema d.information_schema";
    let got = resources(&svc, &token, sql);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0]["query"], "");
    assert_eq!(got[0]["select_query"], Json::Null);
    assert_eq!(got[0]["created_on"], Json::Null);
    assert_eq!(got[0]["columns"][0]["name"], "ROLE_NAME");
}

/// A view can be made whose clauses before `AS` snowmock can't read; `SHOW
/// VIEWS` lists it, and so does this, without the query on its own.
#[test]
fn a_view_that_cannot_be_read_does_not_stop_the_others() {
    let (svc, token) = session();
    for sql in [
        "create database d",
        "create view good as select 1 a",
        "create view bad (a) change_tracking = true as select 1",
    ] {
        svc.execute(&token, sql).unwrap();
    }
    let got = resources(&svc, &token, "show as resource views in schema d.public");
    let selected: Vec<_> = got
        .iter()
        .map(|v| (&v["name"], &v["select_query"]))
        .collect();
    assert_eq!(
        selected,
        [
            (&"BAD".into(), &Json::Null),
            (&"GOOD".into(), &"select 1 a".into())
        ]
    );
    assert!(
        got[0]["query"]
            .as_str()
            .unwrap()
            .contains("change_tracking")
    );
}

#[test]
fn stages_have_the_recorded_fields() {
    let (svc, token) = session();
    for sql in [
        "create database d",
        "create stage a comment = 'it''s'",
        "create stage e",
        r#"create stage "mixed Case" url = 's3://snowmock-example-bucket/path/'
            file_format = (type = json) copy_options = (on_error = 'CONTINUE')"#,
    ] {
        svc.execute(&token, sql).unwrap();
    }
    let got = resources(&svc, &token, "show as resource stages in schema d.public");
    let recorded: Vec<Map<String, Json>> = include_str!("../recorded_resources/stages.jsonl")
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(got.len(), recorded.len());
    for (got, recorded) in got.iter().zip(&recorded) {
        let fields: Vec<&String> = got.keys().collect();
        assert_eq!(fields, recorded.keys().collect::<Vec<_>>());
        for (field, value) in recorded {
            // Whose and when; and the recording of 2026-12-29 has only the
            // type of the file format and one copy option.
            if !["owner", "created_on", "file_format", "copy_options"].contains(&field.as_str()) {
                assert_eq!(&got[field], value, "{field}");
            }
        }
        assert_eq!(got["file_format"]["type"], recorded["file_format"]["type"]);
        assert_eq!(
            got["copy_options"]["on_error"],
            recorded["copy_options"]["on_error"]
        );
    }
}

/// The `file_format` and `copy_options` of each type, as recorded on 2026-12-30.
#[test]
fn a_stage_has_the_options_of_its_type() {
    let (svc, token) = session();
    for sql in [
        "create database d",
        "create file format d.public.ff type = csv",
    ] {
        svc.execute(&token, sql).unwrap();
    }
    let copy = r#"{"on_error":"ABORT_STATEMENT","size_limit":null,"purge":false,"return_failed_only":false,"enforce_length":true,"truncatecolumns":false,"force":false}"#;
    for line in include_str!("../recorded_resources/stage_formats.txt").lines() {
        let (options, recorded) = line.split_once('\t').unwrap();
        svc.execute(
            &token,
            &format!("create or replace stage d.public.s {options}"),
        )
        .unwrap();
        let [got] = <[_; 1]>::try_from(resources(
            &svc,
            &token,
            "show as resource stages in schema d.public",
        ))
        .unwrap();
        let recorded: Json = serde_json::from_str(recorded).unwrap();
        assert_eq!(got["file_format"], recorded, "{options}");
        if !options.contains("copy_options") {
            let copy: Json = serde_json::from_str(copy).unwrap();
            assert_eq!(got["copy_options"], copy, "{options}");
        }
    }
}

/// As recorded on 2026-12-30: a word is kept as written, and so is
/// `REFRESH_ON_CREATE`.
#[test]
fn a_stage_keeps_what_its_statement_wrote() {
    let (svc, token) = session();
    for sql in [
        "create database d",
        "create stage d.public.s copy_options = (on_error = 'continue') \
         directory = (enable = true refresh_on_create = false)",
    ] {
        svc.execute(&token, sql).unwrap();
    }
    let got = resources(&svc, &token, "show as resource stages in schema d.public");
    assert_eq!(got[0]["copy_options"]["on_error"], "continue");
    assert_eq!(got[0]["directory_table"]["refresh_on_create"], false);
}

#[test]
fn a_stage_leaves_out_what_cannot_be_read_or_typed() {
    let (svc, token) = session();
    for sql in [
        "create database d",
        "create stage d.public.s file_format = (skip_header = 'abc') \
         copy_options = (size_limit = -1) directory = (enable)",
    ] {
        svc.execute(&token, sql).unwrap();
    }
    let got = resources(&svc, &token, "show as resource stages in schema d.public");
    for field in ["file_format", "copy_options", "directory_table"] {
        assert!(!got[0].contains_key(field), "{field}");
    }
}

/// Deprecated, so left out.
const DEPRECATED_OF_A_WAREHOUSE: [&str; 2] = ["warehouse_credit_limit", "target_statement_size"];

#[test]
fn warehouses_have_the_recorded_fields() {
    let (svc, token) = session();
    svc.execute(
        &token,
        "create warehouse rec_wh warehouse_size = 'xsmall' generation = '2' auto_suspend = 60
             enable_query_acceleration = true initially_suspended = true",
    )
    .unwrap();
    // The recorded one was the session's.
    svc.execute(&token, "use warehouse rec_wh").unwrap();
    let got = resources(&svc, &token, "show as resource warehouses like 'rec_wh'");
    let recorded: Map<String, Json> =
        serde_json::from_str(include_str!("../recorded_resources/warehouses.jsonl")).unwrap();
    let [got] = got.as_slice() else {
        panic!("{got:?}")
    };
    let expected: Vec<&String> = recorded
        .keys()
        .filter(|f| !DEPRECATED_OF_A_WAREHOUSE.contains(&f.as_str()))
        .collect();
    assert_eq!(got.keys().collect::<Vec<_>>(), expected);
    // The times and the role are the run's, and no warehouse is a user's default here.
    for field in expected.into_iter().filter(|f| {
        ![
            "created_on",
            "resumed_on",
            "updated_on",
            "is_default",
            "owner",
        ]
        .contains(&f.as_str())
    }) {
        assert_eq!(got.get(field), recorded.get(field), "{field}");
    }
}

#[test]
fn a_warehouse_has_what_its_statement_set() {
    let (svc, token) = session();
    svc.execute(
        &token,
        "create warehouse w comment = 'it''s' resource_monitor = m statement_timeout_in_seconds = 60
             max_concurrency_level = 2",
    )
    .unwrap();
    let got = resources(&svc, &token, "show as resource warehouses like 'w'");
    let got = &got[0];
    for (field, value) in [
        ("comment", Json::from("it's")),
        ("resource_monitor", Json::from("M")),
        ("statement_timeout_in_seconds", Json::from(60)),
        ("statement_queued_timeout_in_seconds", Json::from(0)),
        ("max_concurrency_level", Json::from(2)),
        ("state", Json::from("STARTED")),
    ] {
        assert_eq!(got[field], value, "{field}");
    }
}

/// It has no generation, as in `SHOW WAREHOUSES`.
#[test]
fn a_snowpark_warehouse_has_no_generation() {
    let (svc, token) = session();
    svc.execute(
        &token,
        "create warehouse w warehouse_type = 'snowpark-optimized'",
    )
    .unwrap();
    let got = resources(&svc, &token, "show as resource warehouses like 'w'");
    assert_eq!(got[0]["generation"], Json::Null);
}

/// The recorded tasks of one schema, with the database's name as it is here.
fn tasks_as_recorded(statements: &[&str], recorded: &str) {
    let (svc, token) = session();
    for sql in ["create database rec_db", "create warehouse rec_wh"]
        .iter()
        .chain(statements)
    {
        svc.execute(&token, sql).unwrap();
    }
    let got = resources(
        &svc,
        &token,
        "show as resource tasks in schema rec_db.public",
    );
    let recorded: Vec<Map<String, Json>> = recorded
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(got.len(), recorded.len());
    for (got, mut recorded) in got.into_iter().zip(recorded) {
        // snowmock numbers no tasks and runs none as a user.
        for field in ["id", "execute_as_user"] {
            assert!(
                recorded.remove(field).is_some() && !got.contains_key(field),
                "{field}"
            );
        }
        assert_eq!(
            got.keys().collect::<Vec<_>>(),
            recorded.keys().collect::<Vec<_>>()
        );
        for (field, value) in &recorded {
            // The time and the role are the run's.
            if !["created_on", "owner"].contains(&field.as_str()) {
                assert_eq!(&got[field], value, "{field} of {}", recorded["name"]);
            }
        }
    }
}

#[test]
fn tasks_have_the_recorded_fields() {
    tasks_as_recorded(
        &[
            "create task rec_db.public.a warehouse = rec_wh schedule = '60 minute' as SELECT 1",
            "create task rec_db.public.b warehouse = rec_wh comment = 'it''s' user_task_timeout_ms = 60000
                 after rec_db.public.a when 1 = 1 as SELECT 2",
            r#"create task rec_db.public."mixed Case" warehouse = rec_wh
                 schedule = 'USING CRON 0 9 * * * UTC' suspend_task_after_num_failures = 3
                 config = $${"k": 1}$$ allow_overlapping_execution = true as SELECT 3"#,
            r#"create task rec_db.public.c warehouse = rec_wh timezone = 'UTC' query_tag = 'x'
                 after rec_db.public."mixed Case" as SELECT 4"#,
        ],
        include_str!("../recorded_resources/tasks.jsonl"),
    );
}

#[test]
fn a_finalizer_and_its_root_name_each_other() {
    tasks_as_recorded(
        &[
            "create task rec_db.public.a warehouse = rec_wh schedule = '1 hours'
                 task_auto_retry_attempts = 2 statement_timeout_in_seconds = 100
                 use_cached_result = false as SELECT 1",
            "create task rec_db.public.f warehouse = rec_wh finalize = rec_db.public.a as SELECT 2",
        ],
        include_str!("../recorded_resources/finalizer_tasks.jsonl"),
    );
}

/// As recorded 2026-12-30: hours and seconds become minutes and seconds, and
/// the text of a cron expression is as written.
#[test]
fn a_schedule_is_minutes_or_cron() {
    let (svc, token) = session();
    svc.execute(&token, "create database d").unwrap();
    for (name, schedule) in [
        ("h", "2 HOURS"),
        ("m", "using cron  */5 * * * * America/Los_Angeles"),
        ("s", "90 SECONDS"),
    ] {
        let sql = format!("create task {name} schedule = '{schedule}' as select 1");
        svc.execute(&token, &sql).unwrap();
    }
    let got = resources(&svc, &token, "show as resource tasks in schema d.public");
    let schedules: Vec<&Json> = got.iter().map(|task| &task["schedule"]).collect();
    let minutes = |minutes: u32, seconds: u32| serde_json::json!({"schedule_type": "MINUTES_TYPE", "minutes": minutes, "seconds": seconds});
    let cron = serde_json::json!({"schedule_type": "CRON_TYPE", "cron_expr": " */5 * * * *",
        "timezone": "America/Los_Angeles"});
    assert_eq!(schedules, [&minutes(120, 0), &cron, &minutes(1, 30)]);
}

/// SQL takes any text for a parameter of a task, so it may not be of its type.
#[test]
fn a_parameter_of_another_type_is_still_json() {
    let (svc, token) = session();
    for sql in [
        "create database d",
        "create task t statement_timeout_in_seconds = 'x' use_cached_result = yes as select 1",
    ] {
        svc.execute(&token, sql).unwrap();
    }
    let got = resources(&svc, &token, "show as resource tasks in schema d.public");
    assert_eq!(
        got[0]["session_parameters"],
        serde_json::json!({"STATEMENT_TIMEOUT_IN_SECONDS": "x", "USE_CACHED_RESULT": "YES"})
    );
}

/// A name with a dot is not the end of a longer name, nor is another schema's.
#[test]
fn a_finalizer_has_the_root_of_that_name() {
    let (svc, token) = session();
    for sql in [
        "create database d",
        "create task b as select 1",
        r#"create task "x.B" as select 1"#,
        r#"create task f finalize = "x.B" as select 1"#,
        "create database other",
        "create task other.public.a as select 1",
        // Only a root whose clauses aren't read is taken from another schema.
        "create task other.public.b after other.public.a execute as user tester as select 1",
        "use schema d.public",
        "create task g finalize = other.public.b as select 1",
    ] {
        svc.execute(&token, sql).unwrap();
    }
    let got = resources(&svc, &token, "show as resource tasks in schema d.public");
    let roots: Vec<(&Json, &Json)> = got.iter().map(|t| (&t["name"], &t["finalize"])).collect();
    let none = Json::Null;
    let quoted = Json::from("\"x.B\"");
    assert_eq!(
        roots,
        [
            (&Json::from("B"), &none),
            (&Json::from("F"), &quoted),
            (&Json::from("G"), &none),
            (&quoted, &none),
        ]
    );
}

/// The recorded functions or procedures of one schema, without the fields that
/// snowmock keeps nothing for.
fn routines_as_recorded(what: &str, statements: &[&str], recorded: &str) {
    let (svc, token) = session();
    for sql in ["create database rec_db"].iter().chain(statements) {
        svc.execute(&token, sql).unwrap();
    }
    let sql = format!("show as resource {what} in schema rec_db.public");
    let got = resources(&svc, &token, &sql);
    let recorded: Vec<Map<String, Json>> = recorded
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(got.len(), recorded.len());
    for (got, mut recorded) in got.into_iter().zip(recorded) {
        for field in ["log_level", "trace_level"] {
            assert!(
                recorded.remove(field).is_some() && !got.contains_key(field),
                "{field}"
            );
        }
        assert_eq!(
            got.keys().collect::<Vec<_>>(),
            recorded.keys().collect::<Vec<_>>()
        );
        for (field, value) in &recorded {
            // The time and the role are the run's.
            if !["created_on", "owner"].contains(&field.as_str()) {
                assert_eq!(&got[field], value, "{field} of {}", recorded["name"]);
            }
        }
    }
}

#[test]
fn procedures_have_the_recorded_fields() {
    routines_as_recorded(
        "procedures",
        &[
            "create procedure rec_db.public.jp(x float) returns float language javascript strict
                 as 'return X;'",
            "create procedure rec_db.public.p(n number(10,2), b boolean default TRUE)
                 returns varchar not null language sql execute as caller as 'begin return ''ok''; end'",
            r#"create procedure rec_db.public."lower"() returns table (a number) language sql strict
                 comment = 'c' as 'declare r resultset default (select 1 a); begin return table(r); end'"#,
        ],
        include_str!("../recorded_resources/procedures.jsonl"),
    );
}

#[test]
fn user_functions_have_the_recorded_fields() {
    routines_as_recorded(
        "user functions",
        &[
            "create function rec_db.public.f(x number, y varchar default 'a') returns varchar
                 comment = 'it''s' as 'y || x'",
            r#"create secure function rec_db.public.t() returns table (a number, "b c" varchar(5))
                 language sql immutable as 'select 1, ''x'''"#,
        ],
        include_str!("../recorded_resources/user_functions.jsonl"),
    );
}

/// Each overload is its own object; a language that isn't SQL says what runs it.
#[test]
fn overloads_and_another_language() {
    let (svc, token) = session();
    for sql in [
        "create database d",
        "create function f(x int) returns int as 'x'",
        "create function f(x varchar) returns varchar language python runtime_version = '3.11'
             packages = ('numpy') handler = 'g' as 'def g(x): return x'",
        "create procedure r() returns int language sql execute as restricted caller
             as 'begin return 1; end'",
    ] {
        svc.execute(&token, sql).unwrap();
    }
    let got = resources(
        &svc,
        &token,
        "show as resource user functions in schema d.public",
    );
    let types: Vec<&Json> = got.iter().map(|f| &f["arguments"][0]["datatype"]).collect();
    assert_eq!(types, [&Json::from("NUMBER"), &Json::from("VARCHAR")]);
    assert_eq!(
        got[1]["language_config"],
        serde_json::json!({"language": "PYTHON", "runtime_version": "3.11",
            "called_on_null_input": true, "is_volatile": true, "packages": ["numpy"],
            "handler": "g"})
    );
    // Neither of the two values that the API has.
    let got = resources(
        &svc,
        &token,
        "show as resource procedures in schema d.public",
    );
    assert!(!got[0].contains_key("execute_as"));
}

#[test]
fn a_column_of_a_structured_type_is_one_column() {
    let (svc, token) = session();
    for sql in [
        "create database d",
        "create function f() returns table (o object(a varchar, b number), b int) as 'select 1, 2'",
    ] {
        svc.execute(&token, sql).unwrap();
    }
    let got = resources(
        &svc,
        &token,
        "show as resource user functions in schema d.public",
    );
    let columns = got[0]["return_type"]["column_list"].as_array().unwrap();
    let names: Vec<&Json> = columns.iter().map(|c| &c["name"]).collect();
    assert_eq!(names, [&Json::from("O"), &Json::from("B")]);
    assert_eq!(columns[1]["datatype"], "NUMBER");
}

/// The API's clients refuse a whole listing for one of these, so it isn't in it.
#[test]
fn a_routine_without_what_its_language_needs_is_not_listed() {
    let (svc, token) = session();
    for sql in [
        "create database d",
        "create function good() returns int as '1'",
        "create function no_version(x int) returns int language java handler = 'A.f' as 'x'",
        "create function no_handler() returns int language python runtime_version = '3.11' as 'x'",
    ] {
        svc.execute(&token, sql).unwrap();
    }
    // A statement runs on a thread of its own, so only the subscriber of the
    // whole process sees what it logs.
    let warnings = Warnings::default();
    tracing::subscriber::set_global_default(warnings.clone()).unwrap();
    let got = resources(
        &svc,
        &token,
        "show as resource user functions in schema d.public",
    );
    let names: Vec<&Json> = got.iter().map(|f| &f["name"]).collect();
    assert_eq!(names, [&Json::from("GOOD")]);
    // One warning each, with the name and nothing of the body.
    // Other tests of this process warn too.
    let warned = warnings.0.lock().unwrap();
    let warned: Vec<&String> = warned
        .iter()
        .filter(|w| w.contains("D.PUBLIC.NO_"))
        .collect();
    assert_eq!(warned.len(), 2, "{warned:?}");
    for (warning, name) in warned.iter().zip(["NO_HANDLER", "NO_VERSION"]) {
        assert!(warning.contains(&format!("D.PUBLIC.{name}")), "{warning}");
        assert!(!warning.contains("A.f"), "{warning}");
    }
}

/// The fields of each event, as one text.
#[derive(Default, Clone)]
struct Warnings(Arc<std::sync::Mutex<Vec<String>>>);

impl tracing::Subscriber for Warnings {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() == tracing::Level::WARN
    }

    fn event(&self, event: &tracing::Event<'_>) {
        struct Text(String);
        impl tracing::field::Visit for Text {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0 = format!("{} {}={value:?}", self.0, field.name());
            }
        }
        let mut text = Text(String::new());
        event.record(&mut text);
        self.0.lock().unwrap().push(text.0);
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

#[test]
fn what_is_not_served_is_refused() {
    let (svc, token) = session();
    for (sql, code) in [
        ("show as resource roles", "SNOWMOCK-0001"),
        // Snowflake has no `TERSE` here (recorded 2026-12-28).
        ("show terse as resource databases", "001003"),
    ] {
        assert_eq!(
            svc.execute(&token, sql).unwrap_err().error.code,
            code,
            "{sql}"
        );
    }
}

#[test]
fn client_version_info_names_no_client() {
    let (svc, token) = session();
    let out = svc
        .execute(&token, "SELECT SYSTEM$CLIENT_VERSION_INFO()")
        .unwrap();
    assert_eq!(out.rows, [[Value::text("[]")]]);
}
