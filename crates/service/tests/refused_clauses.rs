//! Clauses of other databases on `INSERT`, `UPDATE` and `DELETE`, which
//! snowmock ran without them: `SQLAlchemy`'s `insert().returning()` answered the
//! count of rows where an id was asked for (#871). All are syntax errors on
//! Snowflake (recorded 2026-12-26).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

const R: &str = "SNOWMOCK_CLAUDE_DB.VERIFY_ALCHEMY.R";

#[test]
fn a_clause_snowflake_does_not_have_is_a_syntax_error() {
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
        "create database SNOWMOCK_CLAUDE_DB".to_string(),
        "create schema SNOWMOCK_CLAUDE_DB.VERIFY_ALCHEMY".to_string(),
        format!(
            "CREATE OR REPLACE TABLE {R} (id int, v int DEFAULT 5, s varchar(10) NOT NULL, ts datetime, f float, PRIMARY KEY (id))"
        ),
    ] {
        run(&sql).unwrap();
    }
    let insert = format!("INSERT INTO {R} (id, s) VALUES (1, 'a')");
    for (sql, position, word) in [
        (format!("{insert} RETURNING id"), 72, "RETURNING"),
        (format!("{insert} ON CONFLICT DO NOTHING"), 72, "ON"),
        (
            format!("{insert} ON DUPLICATE KEY UPDATE s = 'b'"),
            72,
            "ON",
        ),
        (
            format!("INSERT OR REPLACE INTO {R} (id, s) VALUES (2, 'a')"),
            7,
            "OR",
        ),
        (
            format!("INSERT INTO {R} (id, s) OVERRIDING SYSTEM VALUE VALUES (2, 'a')"),
            56,
            "OVERRIDING",
        ),
        (
            format!("INSERT INTO {R} PARTITION (id) VALUES (2, 1, 'a', null, null)"),
            48,
            "PARTITION",
        ),
        (
            format!("UPDATE {R} SET v = 1 WHERE id = 0 RETURNING id"),
            66,
            "RETURNING",
        ),
        (
            format!("DELETE FROM {R} WHERE id = 0 RETURNING id"),
            61,
            "RETURNING",
        ),
        (
            format!("INSERT REPLACE INTO {R} (id, s) VALUES (2, 'a')"),
            7,
            "REPLACE",
        ),
        (
            format!("INSERT INTO {R} (id, s) OUTPUT id VALUES (2, 'a')"),
            56,
            "OUTPUT",
        ),
    ] {
        let error = run(&sql).err().unwrap_or_else(|| panic!("{sql} ran"));
        assert_eq!(
            (error.code.clone(), error.message),
            (
                "001003".to_string(),
                format!(
                    "SQL compilation error:\nsyntax error line 1 at position {position} unexpected '{word}'."
                )
            ),
            "{sql}"
        );
    }
    let count = run(&format!("select count(*) from {R}")).unwrap();
    assert_eq!(
        count.rows[0][0],
        Value::Number {
            unscaled: 0,
            scale: 0
        }
    );
    // `ON` and `OR` of the query stay what they are.
    run(&format!(
        "insert into {R} (id, s) select 3, a.s from (select 'r' as s) a join (select 1 as n) b on b.n = 1 or b.n = 2"
    ))
    .unwrap();
}
