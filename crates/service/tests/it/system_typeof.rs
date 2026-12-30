//! `SYSTEM$TYPEOF` says of an expression the type that its column has (#930).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

fn session() -> (Service, String) {
    let clock = VirtualClock::starting_at(Timestamp::from_micros(0));
    let svc = Service::new(Arc::new(clock));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for sql in [
        "create database d",
        "create table ty (i int, s varchar, s5 varchar(5))",
        "insert into ty values (100000, 'abc', 'ab')",
    ] {
        svc.execute(&token, sql).unwrap();
    }
    (svc, token)
}

/// The first value of the first row.
fn first(svc: &Service, token: &str, sql: &str) -> String {
    let out = svc.execute(token, sql);
    let out = out.unwrap_or_else(|e| panic!("{sql}: {}", e.error));
    match out.rows.first().map(|row| &row[0]) {
        Some(Value::Text(text)) => text.clone(),
        other => format!("{other:?}"),
    }
}

#[test]
fn it_says_the_type_of_the_column() {
    let (svc, token) = session();
    for expression in [
        "length(s)",
        "octet_length(s)",
        "regexp_count(s5, 'a')",
        "row_number() over (order by i)",
        "rank() over (order by i)",
        "ntile(2) over (order by i)",
        "position('a', s)",
        "charindex('a', s)",
        "ascii(s5)",
        "bit_length(s5)",
        "max(length(s))",
        "'abc'",
        "upper(s5)",
        "i",
    ] {
        let sql = format!("select {expression} from ty");
        let column = svc.execute(&token, &sql).unwrap().columns[0].ty;
        let said = first(
            &svc,
            &token,
            &format!("select system$typeof({expression}) from ty"),
        );
        assert_eq!(
            said.split('[').next().unwrap(),
            column.to_string(),
            "{expression}"
        );
    }
    let sql = "select system$typeof(x) from (select length(s) x from ty)";
    assert_eq!(first(&svc, &token, sql), "NUMBER(18,0)");
}

#[test]
fn a_literal_has_its_length_wherever_the_call_stands() {
    let (svc, token) = session();
    let lob = "VARCHAR(3)[LOB]";
    for sql in [
        "select system$typeof('abc')",
        "select system$typeof('abc') || '' from ty",
        "select system$typeof('abc') from ty group by 1",
        "select system$typeof('abc') from ty group by system$typeof('abc')",
        "select system$typeof('abc') from ty where system$typeof('abc') = 'VARCHAR(3)[LOB]'",
        "select array_construct(system$typeof('abc'))[0]::varchar from ty",
    ] {
        assert_eq!(first(&svc, &token, sql), lob, "{sql}");
    }
    let lower = "select lower(system$typeof('abc')) from ty";
    assert_eq!(first(&svc, &token, lower), lob.to_lowercase());
    svc.execute(
        &token,
        "create view vv as select lower(system$typeof('abc')) b from ty",
    )
    .unwrap();
    assert_eq!(first(&svc, &token, "select b from vv"), lob.to_lowercase());
}

/// Recorded on Snowflake, 2026-12-30 (#1362): the storage of a date, time or timestamp
/// is by its type and scale.
#[test]
fn dates_and_times_say_their_storage() {
    let (svc, token) = session();
    for (ty, answer) in [
        ("DATE", "DATE[SB4]"),
        ("TIME(0)", "TIME(0)[SB4]"),
        ("TIME(4)", "TIME(4)[SB4]"),
        ("TIME(5)", "TIME(5)[SB8]"),
        ("TIME(9)", "TIME(9)[SB8]"),
        ("TIMESTAMP_NTZ(0)", "TIMESTAMP_NTZ(0)[SB8]"),
        ("TIMESTAMP_NTZ(7)", "TIMESTAMP_NTZ(7)[SB8]"),
        ("TIMESTAMP_NTZ(8)", "TIMESTAMP_NTZ(8)[SB16]"),
        ("TIMESTAMP_LTZ(7)", "TIMESTAMP_LTZ(7)[SB8]"),
        ("TIMESTAMP_LTZ(9)", "TIMESTAMP_LTZ(9)[SB16]"),
        ("TIMESTAMP_TZ(3)", "TIMESTAMP_TZ(3)[SB8]"),
        ("TIMESTAMP_TZ(4)", "TIMESTAMP_TZ(4)[SB16]"),
    ] {
        let got = first(&svc, &token, &format!("select system$typeof(null::{ty})"));
        assert_eq!(got, answer, "{ty}");
    }
}
