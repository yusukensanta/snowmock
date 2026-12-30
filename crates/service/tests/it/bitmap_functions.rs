//! `BITMAP_AND`, `BITMAP_OR`, `BITMAP_AND_AGG`, `BITMAP_TO_ARRAY` and
//! `BITMAP_ABSOLUTE_POSITION` (#1204). The answers are in
//! `bitmap_functions_recorded.txt`.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

/// A value as the recorded file writes it.
fn cell(value: &Value) -> String {
    match value {
        Value::Null => "NULL".to_string(),
        Value::Number { unscaled, scale: 0 } => unscaled.to_string(),
        Value::Text(text) => text.split_whitespace().collect(),
        other => format!("{other:?}"),
    }
}

#[test]
fn the_bitmap_functions_answer_as_recorded() {
    let start = Timestamp::from_micros(0);
    let svc = Service::new(Arc::new(VirtualClock::starting_at(start)));
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let mut wrong = Vec::new();
    for line in include_str!("bitmap_functions_recorded.txt").lines() {
        if line.starts_with('#') {
            continue;
        }
        let mut fields: Vec<&str> = line.split('\t').collect();
        let types = fields.last().and_then(|f| f.strip_prefix("types="));
        if types.is_some() {
            fields.pop();
        }
        let (sql, wanted) = fields.split_first().unwrap();
        let wanted = wanted.join("\t");
        let (got, declared) = match svc.execute(&token, sql) {
            Ok(result) => {
                let rows = result.rows.iter();
                let rows: Vec<_> = rows
                    .map(|row| row.iter().map(cell).collect::<Vec<_>>().join("\t"))
                    .collect();
                let declared = result.columns.iter().map(|c| c.ty.to_string());
                (rows.join(" / "), declared.collect::<Vec<_>>().join(","))
            }
            Err(e) => (
                format!("!{} {}", e.error.code, e.error.sqlstate),
                String::new(),
            ),
        };
        if got != wanted {
            wrong.push(format!("{sql}: {got:?}, not {wanted:?}"));
        }
        if let Some(types) = types.filter(|t| *t != declared) {
            wrong.push(format!("{sql}: types {declared}, not {types}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
