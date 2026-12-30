//! A bound row count of more than 2^62 - 1 is refused, and the error names the
//! placeholder, not the value (recorded 2026-12-30, #1310).

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Bind, Credentials, RequestedContext, Service};

fn session() -> (Service, String) {
    let clock = Arc::new(VirtualClock::starting_at(Timestamp::from_micros(0)));
    let service = Service::new(clock);
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let login = service.login(&credentials, &RequestedContext::default());
    (service, login.unwrap().session_token)
}

#[test]
fn a_bound_row_count_over_the_bound_is_refused() {
    let (service, token) = session();
    let over = "4611686018427387904";
    let run = |sql: &str, binds: &[(&str, &str)]| {
        let binds: BTreeMap<_, _> = (1..)
            .zip(binds)
            .map(|(position, (ty, value))| (position, Bind::new(*ty, Some(*value))))
            .collect();
        match service.execute_with_binds(&token, sql, &binds) {
            Ok(out) => Ok(out.rows.len()),
            Err(failed) => Err((failed.error.code, failed.error.message)),
        }
    };
    let refused = |code: &str, written: &str, clause: &str| {
        let message =
            format!("SQL compilation error:\nInvalid row count '{written}' in {clause} clause");
        Err((code.to_string(), message))
    };

    for ty in ["FIXED", "TEXT"] {
        assert_eq!(
            run("select 1 limit ?", &[(ty, over)]),
            refused("002010", "?", "limit"),
            "{ty}"
        );
    }
    assert_eq!(
        run(
            "select 1 limit ? offset ?",
            &[("FIXED", "1"), ("FIXED", over)]
        ),
        refused("002011", "?", "result offset")
    );
    assert_eq!(
        run("select 1 fetch first :1 rows only", &[("FIXED", over)]),
        refused("002010", ":1", "limit")
    );
    // Up to the bound it runs, and elsewhere the number is only a number.
    let most = "4611686018427387903";
    assert_eq!(run("select 1 limit ?", &[("FIXED", most)]), Ok(1));
    assert_eq!(run("select ?", &[("FIXED", over)]), Ok(1));

    run(&format!("set v = {over}"), &[]).unwrap();
    assert_eq!(
        run("select 1 limit $v", &[]),
        refused("002010", "$V", "limit")
    );
    assert_eq!(run("select $v", &[]), Ok(1));
}

/// A variable of a block is named as it is written there.
#[test]
fn a_block_names_its_variable() {
    let (service, token) = session();
    for (query, code, clause) in [
        ("select 1 into :c limit :n", "002010", "limit"),
        (
            "select 1 into :c limit 1 offset :n",
            "002011",
            "result offset",
        ),
        (
            "select count(*) into :c from (select 1 limit :n)",
            "002010",
            "limit",
        ),
    ] {
        let block = format!(
            "execute immediate $$ declare n integer default 4611686018427387904; c integer; \
             begin {query}; return c; end $$"
        );
        let error = service.execute(&token, &block).err().unwrap().error;
        assert_eq!(error.code, code, "{query}");
        let message = format!("Invalid row count ':n' in {clause} clause");
        assert!(
            error.message.ends_with(&message),
            "{query}: {}",
            error.message
        );
    }
}
