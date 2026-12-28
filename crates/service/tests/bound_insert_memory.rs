//! A bulk `INSERT` of bound text arrays (#1184), and one of a `VALUES` list of
//! constants (#1192), hold a set multiple of their values at most. Alone in its
//! file, with one test: the allocator that counts is the one of the whole
//! process.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;

use peak_alloc::PeakAlloc;
use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Bind, Credentials, RequestedContext, Service};

#[global_allocator]
static HEAP: PeakAlloc = PeakAlloc;

const ROWS: usize = 100_000;

/// The most that the insert may hold at once, for each byte of the values.
const MULTIPLE: usize = 30;

/// The same for each byte of a statement that holds its values: more, since the
/// parser's tokens and tree are of the whole text. One tree of it, not two
/// (#1227).
const MULTIPLE_OF_TEXT: usize = 100;

#[test]
fn a_bulk_insert_holds_a_set_multiple_of_its_values() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        1_700_000_000_000_000,
    ))));
    let user = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let token = svc
        .login(&user, &RequestedContext::default())
        .unwrap()
        .session_token;
    let run = |sql: &str| {
        svc.execute(&token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {:?}", e.error))
    };
    for sql in [
        "create database d",
        "create table t (id number, name varchar, amount float, d date)",
    ] {
        run(sql);
    }
    let columns: [fn(usize) -> String; 4] = [
        |i| i.to_string(),
        |i| format!("name-{i}"),
        |i| format!("{}.5", i / 2),
        |i| format!("2024-01-{:02}", i % 28 + 1),
    ];
    let mut size = 0;
    let binds: BTreeMap<usize, Bind> = columns
        .iter()
        .enumerate()
        .map(|(n, value)| {
            let values: Vec<Option<String>> = (0..ROWS).map(|i| Some(value(i))).collect();
            size += values.iter().flatten().map(String::len).sum::<usize>();
            (n + 1, Bind::array("TEXT", values))
        })
        .collect();

    let before = HEAP.current_usage();
    HEAP.reset_peak_usage();
    svc.execute_with_binds(&token, "insert into t values (?, ?, ?, ?)", &binds)
        .unwrap_or_else(|e| panic!("{:?}", e.error));
    let held = HEAP.peak_usage() - before;

    let count = run("select count(*) from t").rows;
    assert!(matches!(count[0][0], Value::Number { unscaled, .. } if unscaled == ROWS as i128));
    println!("{held} bytes for values of {size}: {} times", held / size);
    assert!(
        held <= MULTIPLE * size,
        "{held} bytes held for values of {size}"
    );
    drop(binds);

    // The same rows as a statement's text, as a driver sends them that writes
    // the values into it.
    let rows: Vec<String> = (0..ROWS)
        .map(|i| {
            format!(
                "({i}, 'name-{i}', {}.5, '2024-01-{:02}', X'{i:08x}')",
                i / 2,
                i % 28 + 1
            )
        })
        .collect();
    // With bytes too, as a driver writes them.
    run("create table u (id number, name varchar, amount float, d date, b binary)");
    let sql = format!("insert into u values {}", rows.join(", "));
    drop(rows);
    let before = HEAP.current_usage();
    HEAP.reset_peak_usage();
    run(&sql);
    let held = HEAP.peak_usage() - before;
    let size = sql.len();
    println!(
        "{held} bytes for a statement of {size}: {} times",
        held / size
    );
    assert!(
        held <= MULTIPLE_OF_TEXT * size,
        "{held} bytes held for a statement of {size}"
    );
}
