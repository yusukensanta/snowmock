//! A typed `COPY` holds a set multiple of its file at most (#1179). Alone in
//! its file: the allocator that counts is the one of the whole process.

#![allow(clippy::unwrap_used)]

use std::fmt::Write;
use std::sync::Arc;

use peak_alloc::PeakAlloc;
use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service, Transfer};

#[global_allocator]
static HEAP: PeakAlloc = PeakAlloc;

const ROWS: usize = 100_000;

/// The most that a load may hold at once, for each byte of the file.
const MULTIPLE: usize = 60;

#[test]
fn a_typed_load_holds_a_set_multiple_of_its_file() {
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
        "create stage s",
        "create table t (id number, name varchar, amount float, d date)",
    ] {
        run(sql);
    }
    let mut file = String::new();
    for i in 0..ROWS {
        writeln!(file, "{i},name-{i},{}.5,2024-01-{:02}", i / 2, i % 28 + 1).unwrap();
    }
    let size = file.len();
    let put = run("put file:///tmp/big.csv @s auto_compress = false");
    let Some(Transfer::Upload(upload)) = put.transfer else {
        panic!("no upload");
    };
    let key = format!("{}/big.csv", upload.location);
    svc.stage_put(&key, file.into_bytes(), None, true).unwrap();

    let before = HEAP.current_usage();
    HEAP.reset_peak_usage();
    run("copy into t from @s file_format = (type = csv)");
    let held = HEAP.peak_usage() - before;

    let count = run("select count(*) from t").rows;
    assert!(matches!(count[0][0], Value::Number { unscaled, .. } if unscaled == ROWS as i128));
    println!("{held} bytes for a file of {size}: {} times", held / size);
    assert!(
        held <= MULTIPLE * size,
        "{held} bytes held for a file of {size}"
    );
}
