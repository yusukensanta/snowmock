//! Text functions and `LIKE` read a number as `::VARCHAR` writes it (#1271).
//! The answers are in `text_numbers_recorded.txt`.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

fn text(value: &Value) -> String {
    match value {
        Value::Null => "NULL".to_string(),
        Value::Text(text) => text.clone(),
        Value::Boolean(b) => b.to_string(),
        Value::Number { unscaled, scale: 0 } => unscaled.to_string(),
        other => format!("{other:?}"),
    }
}

#[test]
fn a_number_is_read_as_its_text() {
    let start = Timestamp::from_micros(0);
    let svc = Service::new(Arc::new(VirtualClock::starting_at(start)));
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let run = |sql: &str| svc.execute(&token, sql).map_err(|e| e.error);
    for sql in [
        "create database d",
        "create table d.public.t(id int, n number(10,2), i int, f float)",
        "insert into d.public.t select column1, column2, column3, column4 from values \
         (1, 1.5, 100, 1.5::float), (2, -0.5, -7, -2.25::float), \
         (3, 100, 0, 1e20::float), (4, null, null, null)",
    ] {
        run(sql).unwrap();
    }
    let mut wrong = Vec::new();
    for line in include_str!("text_numbers_recorded.txt").lines() {
        if line.starts_with('#') {
            continue;
        }
        let mut fields = line.split('\t');
        let expression = fields.next().unwrap();
        let wanted: Vec<&str> = fields.collect();
        let from = if wanted.len() > 1 {
            " from d.public.t order by id"
        } else {
            ""
        };
        let got = run(&format!("select {expression}{from}")).map(|result| {
            let rows = result.rows.iter();
            rows.map(|row| text(&row[0])).collect::<Vec<_>>()
        });
        match got {
            Ok(got) if got == wanted => {}
            got => wrong.push(format!("{expression}: {got:?}, not {wanted:?}")),
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
