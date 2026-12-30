//! `TYPE = COLUMNS | STAGE` of `DESCRIBE TABLE | VIEW` (#871, #1194). Snowflake's answers
//! are recorded (2026-12-26).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{SfError, Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, QueryOutcome, RequestedContext, Service};

#[test]
fn type_columns_describes_the_columns() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let token = svc
        .login(&credentials, &RequestedContext::default())
        .unwrap()
        .session_token;
    let run = |sql: &str| svc.execute(&token, sql).map_err(|e| e.error);
    for sql in [
        "create database d",
        "create table d.public.r (id int primary key, s varchar(10) not null)",
        "create view d.public.vr as select id, s from d.public.r",
        "create table d.public.\"a \"\"b\" (type int)",
    ] {
        run(sql).unwrap();
    }
    for (with, without) in [
        (
            "DESC /* sqlalchemy:_get_schema_columns */ TABLE d.public.r TYPE = COLUMNS",
            "desc table d.public.r",
        ),
        (
            "describe table d.public.r type='columns';",
            "desc table d.public.r",
        ),
        (
            "desc table d.public.vr type = columns",
            "desc table d.public.vr",
        ),
        (
            "DESC VIEW d.public.vr TYPE = COLUMNS",
            "desc view d.public.vr",
        ),
        (
            "desc table d.public.\"a \"\"b\" type = columns",
            "desc table d.public.\"a \"\"b\"",
        ),
    ] {
        let expected = run(without).unwrap().rows;
        assert!(!expected.is_empty(), "{without}");
        assert_eq!(run(with).unwrap().rows, expected, "{with}");
    }
    let error = run("desc table d.public.r type = nonsense").err().unwrap();
    assert_eq!(error.code, "001008");
    assert_eq!(
        error.message,
        "SQL compilation error:\ninvalid value [nonsense] for parameter 'TYPE'"
    );
    stage_of_tables_and_views(&run);
    // A table of that name is no clause.
    run("create table d.public.type (x int)").unwrap();
    run("use schema d.public").unwrap();
    assert_eq!(run("desc table type").unwrap().rows.len(), 1);
}

/// The stage of a table, and of a view (recorded 2026-12-28, #1194).
fn stage_of_tables_and_views(run: &dyn Fn(&str) -> Result<QueryOutcome, SfError>) {
    let stage = run("desc table d.public.r type = stage").unwrap();
    let names: Vec<_> = stage.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "parent_property",
            "property",
            "property_type",
            "property_value",
            "property_default"
        ]
    );
    assert_eq!(stage.rows.len(), 32);
    let row = |parent: &str, property: &str, ty: &str, value: &str| {
        [parent, property, ty, value, value]
            .map(Value::text)
            .to_vec()
    };
    assert_eq!(
        stage.rows[11],
        row(
            "STAGE_FILE_FORMAT",
            "ESCAPE_UNENCLOSED_FIELD",
            "String",
            r"\\"
        )
    );
    assert_eq!(
        stage.rows[24],
        row(
            "STAGE_COPY_OPTIONS",
            "ON_ERROR",
            "String",
            "ABORT_STATEMENT"
        )
    );
    let location = row("STAGE_LOCATION", "URL", "String", "");
    assert_eq!(stage.rows[31], location);
    assert_eq!(
        run("DESC VIEW d.public.r TYPE = STAGE").unwrap().rows,
        stage.rows
    );
    for view in [
        "desc view d.public.vr type = stage",
        "desc table d.public.vr type = stage",
    ] {
        assert_eq!(
            run(view).unwrap().rows,
            std::slice::from_ref(&location),
            "{view}"
        );
    }
    let error = run("desc table d.public.nope type = stage").err().unwrap();
    assert_eq!(error.code, "002003");
}

/// Repeated clauses (recorded 2026-12-30, #1342).
#[test]
fn a_repeated_type_is_read_and_the_last_one_counts() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let token = svc
        .login(&credentials, &RequestedContext::default())
        .unwrap()
        .session_token;
    let run = |sql: &str| svc.execute(&token, sql).map_err(|e| e.error);
    run("create database d").unwrap();
    run("create table d.public.r (id int)").unwrap();
    let rows = |clauses: &str| {
        let sql = format!("desc table d.public.r {clauses}");
        run(&sql).unwrap().rows.len()
    };
    assert_eq!(rows("type=columns type=columns"), 1);
    assert_eq!(rows("type=columns type=stage"), 32);
    assert_eq!(rows("TYPE=stage Type=columns;"), 1);
    assert_eq!(rows(&"type=columns ".repeat(20_000)), 1);
    let error = |clauses: &str| {
        let sql = format!("desc table d.public.r {clauses}");
        run(&sql).err().unwrap()
    };
    // The first value that is none is named.
    for (clauses, value) in [
        ("type=one type=two", "one"),
        ("type=columns type=bogus", "bogus"),
    ] {
        let error = error(clauses);
        assert_eq!(error.code, "001008", "{clauses}");
        assert!(error.message.contains(&format!("[{value}]")), "{clauses}");
    }
    assert_eq!(error("type=columns; type=columns").code, "001003");
    // Two statements stay two statements.
    let two = run("desc table d.public.r; desc table d.public.r type=columns");
    assert_eq!(two.err().unwrap().code, "000008");
    assert_eq!(error(&"type=columns; ".repeat(20_000)).code, "001003");
}
