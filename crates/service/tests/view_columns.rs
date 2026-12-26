//! The columns of a view are kept when it is created and listed like a table's
//! (issue #417), as recorded on Snowflake, 2026-12-26.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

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
    for sql in [
        "create database d",
        "use schema d.public",
        "create table vt (id int not null autoincrement, name varchar(20) not null default 'x' \
         comment 'of t', d date, constraint pk primary key (id))",
        "create view vw as select id, name, d, 1 as one from vt",
        "create view vv (a comment 'first', b) as select id, name from vw",
        "create temporary view tv as select d from vt",
    ] {
        svc.execute(&token, sql).unwrap();
    }
    (svc, token)
}

fn rows(svc: &Service, token: &str, sql: &str, names: &[&str]) -> Vec<String> {
    let out = svc
        .execute(token, sql)
        .unwrap_or_else(|e| panic!("{sql}: {}", e.error));
    let at: Vec<usize> = names
        .iter()
        .map(|n| out.columns.iter().position(|c| c.name == *n).unwrap())
        .collect();
    out.rows
        .iter()
        .map(|row| {
            let cell = |i: &usize| match &row[*i] {
                Value::Null => "-".to_string(),
                Value::Text(t) => t.clone(),
                Value::Number { unscaled, .. } => unscaled.to_string(),
                other => format!("{other:?}"),
            };
            at.iter().map(cell).collect::<Vec<_>>().join("|")
        })
        .collect()
}

const COLUMNS: [&str; 7] = [
    "COLUMN_NAME",
    "ORDINAL_POSITION",
    "COLUMN_DEFAULT",
    "IS_NULLABLE",
    "DATA_TYPE",
    "IS_IDENTITY",
    "COMMENT",
];

fn of_view(svc: &Service, token: &str, view: &str) -> Vec<String> {
    let sql = format!(
        "select * from information_schema.columns where table_name = '{view}' \
         order by ordinal_position"
    );
    rows(svc, token, &sql, &COLUMNS)
}

#[test]
fn information_schema_lists_the_columns_of_views() {
    let (svc, token) = session();
    let recorded = [
        "ID|1|-|NO|NUMBER|NO|-",
        "NAME|2|-|NO|TEXT|NO|-",
        "D|3|-|YES|DATE|NO|-",
        "ONE|4|-|YES|NUMBER|NO|-",
    ];
    assert_eq!(of_view(&svc, &token, "VW"), recorded);
    assert_eq!(
        of_view(&svc, &token, "VV"),
        ["A|1|-|NO|NUMBER|NO|first", "B|2|-|NO|TEXT|NO|-"]
    );
    assert_eq!(of_view(&svc, &token, "TV"), ["D|1|-|YES|DATE|NO|-"]);
    // As dbt's catalog query joins them.
    let joined = rows(
        &svc,
        &token,
        "select t.table_name, c.column_name from information_schema.tables t \
         join information_schema.columns c using (table_schema, table_name) \
         where t.table_type = 'VIEW' and table_name = 'VV' order by 2",
        &["TABLE_NAME", "COLUMN_NAME"],
    );
    assert_eq!(joined, ["VV|A", "VV|B"]);
}

#[test]
fn show_columns_and_describe_keep_the_list_of_the_create() {
    let (svc, token) = session();
    let names = [
        "table_name",
        "column_name",
        "null?",
        "kind",
        "comment",
        "autoincrement",
    ];
    let listed = [
        "VW|ID|NOT_NULL|COLUMN||",
        "VW|NAME|NOT_NULL|COLUMN||",
        "VW|D|true|COLUMN||",
        "VW|ONE|true|COLUMN||",
    ];
    assert_eq!(
        rows(&svc, &token, "show columns in view vw", &names),
        listed
    );
    let in_schema = rows(&svc, &token, "show columns in schema d.public", &names);
    assert!(
        listed
            .iter()
            .all(|row| in_schema.contains(&(*row).to_string()))
    );
    let described = rows(&svc, &token, "describe view vw", &["name", "type", "null?"]);
    svc.execute(&token, "alter table vt drop column d").unwrap();
    assert_eq!(
        rows(&svc, &token, "describe view vw", &["name", "type", "null?"]),
        described
    );
    assert_eq!(of_view(&svc, &token, "VW").len(), 4);
    // A replaced view has the new list, a dropped one none.
    svc.execute(&token, "create or replace view vw as select id from vt")
        .unwrap();
    assert_eq!(of_view(&svc, &token, "VW"), ["ID|1|-|NO|NUMBER|NO|-"]);
    svc.execute(&token, "alter view vw rename to vx").unwrap();
    assert_eq!(of_view(&svc, &token, "VX").len(), 1);
    svc.execute(&token, "drop view vx").unwrap();
    assert_eq!(of_view(&svc, &token, "VX"), [] as [String; 0]);
}

/// A table of a view's name is what the name means: the view adds no rows, and
/// gets no columns from the table.
#[test]
fn a_table_of_the_name_of_a_view() {
    let (svc, token) = session();
    for sql in [
        "create temporary table t (a int)",
        "create view t as select 'x' b",
    ] {
        svc.execute(&token, sql).unwrap();
    }
    assert_eq!(of_view(&svc, &token, "T"), ["A|1|-|YES|NUMBER|NO|-"]);
    svc.execute(&token, "drop table t").unwrap();
    assert_eq!(of_view(&svc, &token, "T"), [] as [String; 0]);
    let described = rows(&svc, &token, "describe view t", &["name"]);
    assert_eq!(described, ["B"]);
    svc.execute(&token, "create table vw (z int)").unwrap();
    assert_eq!(of_view(&svc, &token, "VW"), ["Z|1|-|YES|NUMBER|NO|-"]);
    let shown = rows(
        &svc,
        &token,
        "show columns in schema d.public",
        &["table_name", "column_name"],
    );
    let of_vw: Vec<&String> = shown.iter().filter(|row| row.starts_with("VW|")).collect();
    assert_eq!(of_vw, ["VW|Z"]);
}
