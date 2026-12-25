//! The text of floats, timestamps and times in statements (#394). What
//! Snowflake gives was recorded on 2026-12-25 on release 10.44, in a task.

use std::sync::Arc;

use snowmock_core::{SfError, Timestamp, Value, VirtualClock};

use crate::{Credentials, RequestedContext, Service};

/// A session with a table of two partitions. The timestamps of rows 1 and 2
/// differ by less than a millisecond.
fn session() -> (Service, String) {
    let clock = VirtualClock::starting_at(Timestamp::from_micros(0));
    let service = Service::new(Arc::new(clock));
    let user = Credentials {
        account: None,
        user: Some("alice".into()),
    };
    let login = service.login(&user, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for sql in [
        "create database d",
        "use schema d.public",
        "create table t (id int, n timestamp_ntz, f float, m time)",
        "insert into t values (1, '2026-01-01 10:00:00.1231', 0.1, '10:00:00.5'), \
         (2, '2026-01-01 10:00:00.1239', 1e15, '10:00:00.7')",
        "insert into t values (3, '2026-02-01 00:00:00', 1, '11:00:00'), (4, null, null, null)",
    ] {
        service.execute(&token, sql).unwrap();
    }
    (service, token)
}

/// The rows of the result of `sql`, sorted.
fn rows((service, token): &(Service, String), sql: &str) -> Result<Vec<String>, SfError> {
    let result = service.execute(token, sql).map_err(|e| e.error)?;
    let shown = |value: &Value| match value {
        Value::Null => "NULL".into(),
        Value::Text(text) => text.clone(),
        Value::Number { unscaled, scale: 0 } => unscaled.to_string(),
        other => format!("{other:?}"),
    };
    let row = |row: &Vec<Value>| row.iter().map(shown).collect::<Vec<_>>().join("|");
    let mut rows: Vec<_> = result.rows.iter().map(row).collect();
    rows.sort_unstable();
    Ok(rows)
}

fn check(session: &(Service, String), sql: &str, want: &[&str]) {
    assert_eq!(rows(session, sql).unwrap(), want, "{sql}");
}

#[test]
fn columns_have_snowflakes_text() {
    let s = session();
    check(
        &s,
        "select n::varchar, n || '', f::varchar, 'x' || f, m::varchar, f::varchar(20) from t",
        &[
            "2026-01-01 10:00:00.123|2026-01-01 10:00:00.123|0.1|x0.1|10:00:00|0.1",
            "2026-01-01 10:00:00.123|2026-01-01 10:00:00.123|1e+15|x1e+15|10:00:00|1e+15",
            "2026-02-01 00:00:00.000|2026-02-01 00:00:00.000|1|x1|11:00:00|1",
            "NULL|NULL|NULL|NULL|NULL|NULL",
        ],
    );
}

#[test]
fn equal_texts_group_join_and_compare_as_equal() {
    let s = session();
    check(
        &s,
        "select n::varchar, count(*) from t group by n::varchar",
        &[
            "2026-01-01 10:00:00.123|2",
            "2026-02-01 00:00:00.000|1",
            "NULL|1",
        ],
    );
    check(&s, "select count(distinct m::varchar) from t", &["2"]);
    check(
        &s,
        "select a.id, b.id from t a join t b on a.n::varchar = b.n::varchar and a.id < b.id",
        &["1|2"],
    );
    check(
        &s,
        "select id from t a where exists \
         (select 1 from t b where b.n::varchar = a.n::varchar and b.id <> a.id)",
        &["1", "2"],
    );
    for (condition, want) in [
        ("n::varchar = '2026-01-01 10:00:00.123'", &["1", "2"][..]),
        // As a comparison of timestamps it would hold for no row or for others.
        ("n::varchar = '2026-02-01'", &[]),
        ("n::varchar = '2026-02-01 00:00:00.000'", &["3"]),
        ("n::varchar > '2026-01-01 10:00:00.1230'", &["3"]),
        ("n::varchar in ('2026-02-01 00:00:00.000', 'x')", &["3"]),
        ("n::varchar like '2026-02%'", &["3"]),
        ("m::varchar = '10:00:00'", &["1", "2"]),
        ("f::varchar = '1.0'", &[]),
        ("f::varchar = '1'", &["3"]),
        ("f::varchar = '1e+15'", &["2"]),
    ] {
        check(&s, &format!("select id from t where {condition}"), want);
    }
}

#[test]
fn a_filter_on_the_timestamp_still_skips_partitions() {
    let s = session();
    let scanned = |filter: &str| {
        let sql = format!("select id, n::varchar from t where {filter}");
        s.0.execute(&s.1, &sql)
            .unwrap()
            .scan
            .unwrap()
            .partitions_scanned
    };
    assert_eq!(scanned("n >= '2026-02-01'"), 1);
    assert_eq!(scanned("n >= '2026-02-01' and n::varchar like '2026%'"), 1);
    assert_eq!(scanned("n::varchar >= '2026-02-01'"), 2);
}

#[test]
fn a_length_is_the_length_of_the_text() {
    let s = session();
    check(
        &s,
        "select n::varchar(23) from t where id = 3",
        &["2026-02-01 00:00:00.000"],
    );
    let e = rows(&s, "select n::varchar(10) from t where id = 3").unwrap_err();
    assert_eq!((e.code.as_str(), e.sqlstate.as_str()), ("100078", "22000"));
    assert_eq!(
        e.message,
        "String '2026-02-01 00:00:00.000' is too long and would be truncated"
    );
}

#[test]
fn text_columns_store_the_text_and_others_every_digit() {
    let s = session();
    let run = |sql: &str| s.0.execute(&s.1, sql).unwrap();
    let n = "'2026-01-01 10:00:00.123456789'::timestamp_ntz";
    let m = "'10:00:00.123456789'::time";
    run("create table v (a varchar, b varchar, c varchar)");
    run(&format!("insert into v values ({n}, 1e15::float, {m})"));
    run("insert into v select n, f, m from t where id = 2");
    run("insert into v values ('x', 'y', 'z')");
    run("update v set a = 0.1::float, b = '2026-01-01'::timestamp_ntz where c = 'z'");
    check(
        &s,
        "select a, b, c from v",
        &[
            "0.1|2026-01-01 00:00:00.000|z",
            "2026-01-01 10:00:00.123|1e+15|10:00:00",
            "2026-01-01 10:00:00.123|1e+15|10:00:00",
        ],
    );
    run("create table w (n timestamp_ntz, m time, f float, l timestamp_ltz)");
    let third = "0.1::float + 0.2::float";
    run(&format!("insert into w values ({n}, {m}, {third}, {n})"));
    run(&format!(
        "insert into w values ({n}, {m}, 1, {n}), ({n}, {m}, 2, {n})"
    ));
    run(&format!("insert into w select {n}, {m}, 3, {n}"));
    // From a `TIMESTAMP_LTZ`, in a list and in a query.
    let l = format!("{n}::timestamp_ltz");
    run(&format!("insert into w values ({l}, {l}, 4, {l})"));
    run(&format!("insert into w select {l}, {l}, 5, {l}"));
    let full = rows(
        &s,
        &format!("select count(*) from w where n = {n} and m = {m} and l = {n}::timestamp_ltz"),
    );
    assert_eq!(full.unwrap(), ["6"]);
    check(
        &s,
        &format!("select count(*) from w where f = {third}"),
        &["1"],
    );
}

#[test]
fn a_default_has_the_text_too() {
    let s = session();
    let run = |sql: &str| s.0.execute(&s.1, sql).unwrap();
    run("create table v (id int, a varchar default 'x' || 1::float)");
    run("insert into v (id) values (1)");
    check(&s, "select id, a from v", &["1|x1"]);
}

#[test]
fn cells_with_conditionals_store_what_a_query_stores() {
    let s = session();
    let run = |sql: &str| s.0.execute(&s.1, sql).unwrap();
    run("alter session set timezone = 'America/Los_Angeles'");
    run("create table v (how varchar, n timestamp_ntz, m time, a varchar)");
    let ltz = "'2026-07-01 22:00:00.123456'::timestamp_ltz";
    let ntz = "'2026-07-01 10:00:00.123456'::timestamp_ntz";
    let date = "'2020-01-01'::date";
    for (expr, day, time) in [
        (
            format!("nvl({ltz}, {date})"),
            "2026-07-01",
            "22:00:00.123456",
        ),
        (
            format!("coalesce({ltz}, {date})"),
            "2026-07-01",
            "22:00:00.123456",
        ),
        (
            format!("iff(true, {ltz}, {date})"),
            "2026-07-01",
            "22:00:00.123456",
        ),
        (
            format!("greatest({ltz}, {date})"),
            "2026-07-01",
            "22:00:00.123456",
        ),
        (
            format!("nullif({ntz}, '2020-07-01 10:00:00.123456'::timestamp_ltz)"),
            "2026-07-01",
            "10:00:00.123456",
        ),
        (
            format!("coalesce({ntz}, {ltz})"),
            "2026-07-01",
            "10:00:00.123456",
        ),
    ] {
        run("truncate table v");
        // A list can't put a `TIMESTAMP_NTZ` into a `TIME` column.
        let is_ltz = time.starts_with("22");
        let clock = if is_ltz { expr.as_str() } else { "null" };
        run(&format!(
            "insert into v values ('values', {expr}, {clock}, {expr})"
        ));
        run(&format!(
            "insert into v select 'select', {expr}, {expr}, {expr}"
        ));
        let kept = format!(
            "select how from v where n = '{day} {time}'::timestamp_ntz \
             and nvl(m, '{time}'::time) = '{time}'::time"
        );
        assert_eq!(rows(&s, &kept).unwrap(), ["select", "values"], "{expr}");
        check(&s, "select count(distinct a) from v", &["1"]);
    }
}

#[test]
fn a_float_in_a_variant_has_the_same_text() {
    let s = session();
    check(
        &s,
        "select to_variant(f)::varchar, to_variant(f)::varchar(10), to_json(to_variant(f)) \
         from t where f is not null",
        &[
            "0.1|0.1|1.000000000000000e-01",
            "1e+15|1e+15|1.000000000000000e+15",
            "1|1|1.000000000000000e+00",
        ],
    );
}
