//! `TO_CHAR`, `TO_DATE`, `TO_TIME` and `TO_TIMESTAMP` in statements (#355). What
//! Snowflake gives was recorded on 2026-12-25 on release 10.44. The format
//! strings themselves are tested in `snowmock-exec` (`formats.rs`).

use std::sync::Arc;

use snowmock_core::{SfError, Timestamp, Value, VirtualClock};

use crate::{Credentials, RequestedContext, Service};

pub(crate) fn session() -> (Service, String) {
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
        "alter session set timezone = 'America/Los_Angeles'",
        "create table t (id int, d date, n timestamp_ntz, l timestamp_ltz, m time, x varchar, f varchar)",
        "insert into t values \
         (1, '2024-01-02', '2024-01-02 03:04:05.678', '2024-01-02 03:04:05', '16:07:08', '02/01/2024', 'DD/MM/YYYY'), \
         (2, '2024-12-31', '2024-12-31 23:59:59', '2024-07-01 12:00:00', '00:00:00', '2024-12-31', 'YYYY-MM-DD'), \
         (3, null, null, null, null, null, 'YYYY'), (4, '2024-01-01', null, null, null, 'x', null)",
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

/// Calls and the text of their results.
const VALUES: &[(&str, &str)] = &[
    // The issue's table.
    ("to_char('2024-01-02'::date,'YYYY')", "2024"),
    ("to_char('2024-01-02'::date,'YYYY-MM-DD')", "2024-01-02"),
    (
        "to_char('2024-01-02 03:04:05'::timestamp,'YYYY/MM/DD HH24:MI:SS')",
        "2024/01/02 03:04:05",
    ),
    ("to_char('2024-01-02'::date,'MON DD')", "Jan 02"),
    ("to_date('02/01/2024','DD/MM/YYYY')::varchar", "2024-01-02"),
    (
        "to_timestamp('2024-01-02','YYYY-MM-DD')::varchar",
        "2024-01-02 00:00:00.000",
    ),
    // Without a format they are casts.
    ("to_char(1.50::number(10,2))", "1.50"),
    ("to_varchar(10::number(10,2))", "10.00"),
    ("to_char(true)", "true"),
    ("to_char('abc')", "abc"),
    ("to_char('41'::binary)", "41"),
    ("to_char(1e15::float)", "1e+15"),
    (
        "to_char('2024-01-02 03:04:05'::timestamp)",
        "2024-01-02 03:04:05.000",
    ),
    (
        "to_timestamp('2024-01-02')::varchar",
        "2024-01-02 00:00:00.000",
    ),
    (
        "to_timestamp_ltz('2024-01-02')::varchar",
        "2024-01-02 00:00:00.000 -0800",
    ),
    (
        "to_timestamp_ntz('2024-01-02 10:00:00'::timestamp_ltz)::varchar",
        "2024-01-02 10:00:00.000",
    ),
    (
        "to_timestamp_ntz('2024-01-02'::date)::varchar",
        "2024-01-02 00:00:00.000",
    ),
    (
        "to_date('2024-01-02 10:00:00'::timestamp_ntz)::varchar",
        "2024-01-02",
    ),
    (
        "to_time('2024-01-02 10:00:00.5'::timestamp_ntz)::varchar",
        "10:00:00",
    ),
    ("date('2024-01-02')::varchar", "2024-01-02"),
    ("time('10:00')::varchar", "10:00:00"),
    ("try_to_date('x')::varchar", "NULL"),
    ("try_to_timestamp('x')::varchar", "NULL"),
    ("try_to_time('x')::varchar", "NULL"),
    ("try_to_timestamp_ltz('x')::varchar", "NULL"),
    ("try_to_date('12/25/2026')::varchar", "2026-12-25"),
    ("try_to_date('2024-01-02'::date)::varchar", "2024-01-02"),
    // Numbers.
    (
        "to_timestamp(1798178400)::varchar",
        "2026-12-25 06:00:00.000",
    ),
    (
        "to_timestamp(1798178400123, 3)::varchar",
        "2026-12-25 06:00:00.123",
    ),
    (
        "to_timestamp(1798178400123456, 6)::varchar",
        "2026-12-25 06:00:00.123",
    ),
    (
        "to_timestamp_ntz(1798178400.5)::varchar",
        "2026-12-25 06:00:00.500",
    ),
    (
        "to_char(to_timestamp(1.123456789987::number(20,12)), 'FF9')",
        "123456789",
    ),
    (
        "to_char(to_timestamp(-1.0000000005::number(20,12)), 'SS.FF9')",
        "59.000000000",
    ),
    ("to_timestamp_ntz(-1.5)::varchar", "1969-12-31 23:59:58.500"),
    (
        "to_timestamp_ltz(1798178400)::varchar",
        "2026-12-24 22:00:00.000 -0800",
    ),
    // With a format.
    ("date('02/01/2024','DD/MM/YYYY')::varchar", "2024-01-02"),
    ("try_to_date('x', 'YYYY')::varchar", "NULL"),
    ("try_to_time('10','HH24')::varchar", "10:00:00"),
    ("to_date('12/25/2026', 'auto')::varchar", "2026-12-25"),
    (
        "to_timestamp('2024-01-02 03','YYYY-MM-DD HH24')::varchar",
        "2024-01-02 03:00:00.000",
    ),
    (
        "to_timestamp_ntz('2024-01-02 03 +09','YYYY-MM-DD HH24 TZH')::varchar",
        "2024-01-02 03:00:00.000",
    ),
    (
        "to_timestamp_ltz('2024-01-02 03 +09','YYYY-MM-DD HH24 TZH')::varchar",
        "2024-01-01 10:00:00.000 -0800",
    ),
    (
        "to_timestamp_ltz('2024-03-10 02:30','YYYY-MM-DD HH24:MI')::varchar",
        "2024-03-10 01:30:00.000 -0800",
    ),
    ("to_varchar('10:00'::time,'HH12 AM')", "10 AM"),
    ("to_char('2024-01-02'::date, 'AUTO')", "AUTO"),
    (
        "to_varchar('2024-03-10 09:59:59.5 Z'::timestamp_ltz, 'YYYY-MM-DD HH24:MI:SS.FF TZHTZM')",
        "2024-03-10 01:59:59.500000000 -0800",
    ),
    (
        "to_char('2026-03-05 16:07:08.12 +0900'::timestamp_tz, 'YYYY-MM-DD HH24 TZH TZHTZM TZH:TZM')",
        "2026-03-05 16 +09 +0900 +09:00",
    ),
    (
        "to_char('2026-03-05 16:07:08.120'::timestamp_ntz(3), 'FF')",
        "120",
    ),
    (
        "to_char('2026-03-05 16:07:08.120'::timestamp_ntz(0), 'SS.FF')",
        "08.",
    ),
    ("to_char('16:07:08.120'::time(2), 'FF')", "12"),
    ("to_char(null)", "NULL"),
    ("to_date(null)::varchar", "NULL"),
    ("to_date(null::varchar, 'YYYY')::varchar", "NULL"),
];

#[test]
fn calls_give_snowflakes_values() {
    let s = session();
    let mut wrong = Vec::new();
    for (expr, want) in VALUES {
        let got = rows(&s, &format!("select {expr}"));
        if got.as_deref() != Ok(&[want.to_string()]) {
            wrong.push(format!("{expr}: {got:?}, not {want}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn columns_work_like_constants() {
    let s = session();
    for (sql, want) in [
        (
            "select id, to_char(d, 'DY DD MON'), to_char(n, 'HH12:MI AM'), \
             to_char(l, 'HH24 TZH:TZM'), to_char(m, 'HH24MISS') from t",
            &[
                "1|Tue 02 Jan|03:04 AM|03 -08:00|160708",
                "2|Tue 31 Dec|11:59 PM|12 -07:00|000000",
                "3|NULL|NULL|NULL|NULL",
                "4|Mon 01 Jan|NULL|NULL|NULL",
            ][..],
        ),
        // The format from a column.
        (
            "select id, to_date(x, f)::varchar, to_char(d, f) from t",
            &[
                "1|2024-01-02|02/01/2024",
                "2|2024-12-31|2024-12-31",
                "3|NULL|NULL",
                "4|NULL|NULL",
            ],
        ),
        (
            "select to_char(d, 'YYYY-MM') p, count(*) from t group by p",
            &["2024-01|2", "2024-12|1", "NULL|1"],
        ),
        (
            "select id from t where to_char(d, 'YYYYMMDD') = '20240102'",
            &["1"],
        ),
        (
            "select id from t where to_date(x, 'DD/MM/YYYY') = d and id = 1",
            &["1"],
        ),
        // The row that fails is excluded before.
        (
            "select id from t where id < 3 and to_date(x, f) > '2024-06-01'",
            &["2"],
        ),
        (
            "select a.id, b.id from t a join t b on to_date(a.x, a.f) = b.d and a.id < 3",
            &["1|1", "2|2"],
        ),
    ] {
        assert_eq!(rows(&s, sql).unwrap(), want, "{sql}");
    }
}

#[test]
fn results_have_snowflakes_types() {
    let s = session();
    for (expr, ty, nullable) in [
        ("to_timestamp('2024-01-02')", "TIMESTAMP_NTZ(9)", false),
        ("to_timestamp_ltz('2024-01-02')", "TIMESTAMP_LTZ(9)", false),
        ("to_timestamp_tz('2024-01-02')", "TIMESTAMP_TZ(9)", false),
        ("to_timestamp(1798178400)", "TIMESTAMP_NTZ(0)", false),
        ("to_timestamp(1798178400123, 3)", "TIMESTAMP_NTZ(3)", false),
        ("to_timestamp_ntz(1798178400.5)", "TIMESTAMP_NTZ(1)", false),
        (
            "to_timestamp_ltz(1798178400123, 3)",
            "TIMESTAMP_LTZ(3)",
            false,
        ),
        ("to_time('10:00')", "TIME(9)", false),
        ("to_time('10:00'::time(3))", "TIME(9)", false),
        (
            "to_timestamp('2024-01-02'::timestamp_ntz(3))",
            "TIMESTAMP_NTZ(9)",
            false,
        ),
        (
            "to_timestamp_ltz('2024-01-02'::timestamp_ltz(3))",
            "TIMESTAMP_LTZ(9)",
            false,
        ),
        (
            "to_timestamp(1.5::number(20,12))",
            "TIMESTAMP_NTZ(9)",
            false,
        ),
        // The largest scale of a conditional's branches.
        (
            "coalesce(to_timestamp(null::number), '2024-01-01 00:00:00.123'::timestamp_ntz)",
            "TIMESTAMP_NTZ(9)",
            false,
        ),
        (
            "coalesce('2024-01-01'::timestamp_ntz(0), '2024-01-01'::timestamp_ntz(3))",
            "TIMESTAMP_NTZ(3)",
            false,
        ),
        (
            "iff(true, '2024-01-01'::timestamp_ntz(0), '2024-01-01'::timestamp_ntz(6))",
            "TIMESTAMP_NTZ(6)",
            false,
        ),
        (
            "nvl('2024-01-01'::timestamp_ntz(3), '2024-01-01'::date)",
            "TIMESTAMP_NTZ(3)",
            false,
        ),
        (
            "coalesce('2024-01-01'::timestamp_ntz(3), to_timestamp(5))",
            "TIMESTAMP_NTZ(3)",
            false,
        ),
        (
            "iff(true, to_timestamp(4), to_timestamp(5))",
            "TIMESTAMP_NTZ(0)",
            false,
        ),
        ("to_date('2024-01-02')", "DATE", false),
        ("to_date('2024-01-02','YYYY-MM-DD')", "DATE", false),
        ("to_time('10','HH24')", "TIME(9)", false),
        ("to_timestamp('2024','YYYY')", "TIMESTAMP_NTZ(9)", false),
        ("to_timestamp_ltz('2024','YYYY')", "TIMESTAMP_LTZ(9)", false),
        ("to_timestamp_tz('2024','YYYY')", "TIMESTAMP_TZ(9)", false),
        ("try_to_date('2024-01-02')", "DATE", true),
        ("try_to_time('10','HH24')", "TIME(9)", true),
        ("try_to_timestamp('2024','YYYY')", "TIMESTAMP_NTZ(9)", true),
        (
            "to_char('2024-01-02'::date,'YYYY')",
            "VARCHAR(134217728)",
            false,
        ),
        ("to_char(1.5)", "VARCHAR(134217728)", false),
    ] {
        let result = s.0.execute(&s.1, &format!("select {expr}")).unwrap();
        let column = &result.columns[0];
        assert_eq!(
            (column.ty.to_string().as_str(), column.nullable),
            (ty, nullable),
            "{expr}"
        );
    }
}

/// Calls, and the code, the state and a part of the message of their errors.
const ERRORS: &[(&str, &str, &str, &str)] = &[
    (
        "to_date('x','YYYY')",
        "100097",
        "22007",
        "Can't parse 'x' as date with format 'YYYY'",
    ),
    (
        "to_timestamp('x','YYYY')",
        "100096",
        "22007",
        "Can't parse 'x' as timestamp with format 'YYYY'",
    ),
    (
        "to_time('x','HH24')",
        "100136",
        "22007",
        "Can't parse 'x' as time with format 'HH24'",
    ),
    (
        "to_date('nope','AUTO')",
        "100097",
        "22007",
        "Can't parse 'nope' as date with format 'AUTO'",
    ),
    (
        "to_date('nope','')",
        "100097",
        "22007",
        "Can't parse 'nope' as date with format ''",
    ),
    (
        "to_date('2024', 5)",
        "001026",
        "42601",
        "Format argument for function 'TO_DATE' needs to be a string",
    ),
    (
        "to_date('2024', null)",
        "001026",
        "42601",
        "Format argument for function 'TO_DATE' needs to be a string",
    ),
    (
        "to_char('2024-01-02'::date, 5)",
        "001026",
        "42601",
        "Format argument for function 'TO_CHAR' needs to be a string",
    ),
    ("to_date(5)", "001007", "22023", "for parameter 'TO_DATE'"),
    (
        "to_time('2024-01-02'::date)",
        "001007",
        "22023",
        "for parameter 'TO_TIME'",
    ),
    (
        "to_date('10:00'::time)",
        "001007",
        "22023",
        "for parameter 'TO_DATE'",
    ),
    (
        "to_timestamp(true)",
        "001007",
        "22023",
        "for parameter 'TO_TIMESTAMP_NTZ'",
    ),
    (
        "to_timestamp(1::float)",
        "001007",
        "22023",
        "for parameter 'TO_TIMESTAMP_NTZ'",
    ),
    (
        "to_timestamp(5, 12)",
        "001040",
        "22023",
        "Invalid value [12] for function 'TO_TIMESTAMP_NTZ' at position 2",
    ),
    ("to_timestamp(5, 'a')", "001016", "22023", "found: 'a'"),
    ("to_date()", "000938", "22023", "expected 1, got 0"),
    ("to_char()", "000938", "22023", "expected 1, got 0"),
    (
        "to_date('a','b','c')",
        "000939",
        "22023",
        "expected 2, got 3",
    ),
    (
        "to_date('2024-01-02'::date,'YYYY')",
        "000939",
        "22023",
        "expected 1, got 2",
    ),
    (
        "to_char('2024','YYYY')",
        "000939",
        "22023",
        "expected 1, got 2",
    ),
    (
        "to_char(true,'YYYY')",
        "000939",
        "22023",
        "expected 1, got 2",
    ),
    (
        "to_char('2024-01-02'::date,'YYYY',1)",
        "000939",
        "22023",
        "expected 2, got 3",
    ),
    // What snowmock doesn't do, it refuses.
    (
        "to_char('2024-01-02'::date,'%Y')",
        "SNOWMOCK-0001",
        "0A000",
        "",
    ),
    (
        "to_char(12.5::float,'999.99')",
        "SNOWMOCK-0001",
        "0A000",
        "",
    ),
    ("to_timestamp(1.5, 3)", "SNOWMOCK-0001", "0A000", ""),
    (
        "try_to_timestamp('2024-01-01'::date)",
        "001065",
        "22023",
        "arguments of types DATE and TIMESTAMP_NTZ(9)",
    ),
    (
        "try_to_timestamp_tz('2024-01-01'::date)",
        "001065",
        "22023",
        "arguments of types DATE and TIMESTAMP_TZ(9)",
    ),
    (
        "try_to_time('10:00'::time)",
        "001065",
        "22023",
        "arguments of types TIME(9) and TIME(9)",
    ),
    (
        "try_to_timestamp(5, 3)",
        "001065",
        "22023",
        "arguments of types NUMBER(1,0) and TIMESTAMP_NTZ(3)",
    ),
    (
        "try_to_date(parse_json('\"x\"'))",
        "001065",
        "22023",
        "arguments of types VARIANT and DATE",
    ),
    (
        "try_to_date(5)",
        "001007",
        "22023",
        "for parameter 'TO_DATE'",
    ),
];

#[test]
fn calls_fail_as_on_snowflake() {
    let s = session();
    let mut wrong = Vec::new();
    for (expr, code, state, message) in ERRORS {
        let got = rows(&s, &format!("select {expr}"));
        let same = got.as_ref().is_err_and(|e| {
            e.code == *code && e.sqlstate == *state && e.message.contains(*message)
        });
        if !same {
            wrong.push(format!("{expr}: {got:?}, not {code} {message}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn a_union_has_the_largest_scale() {
    let s = session();
    let sql = "select '2024-01-01 00:00:00.123'::timestamp_ntz(3) x union all \
         select to_timestamp(5) union all select '2024-01-01'::date";
    let result = s.0.execute(&s.1, sql).unwrap();
    assert_eq!(result.columns[0].ty.to_string(), "TIMESTAMP_NTZ(3)");
    let sql = "select n from t where id = 1 union all select to_timestamp(5)";
    let result = s.0.execute(&s.1, sql).unwrap();
    assert_eq!(result.columns[0].ty.to_string(), "TIMESTAMP_NTZ(9)");
}

#[test]
fn values_lists_mix_calls_with_other_values() {
    let s = session();
    let run = |sql: &str| s.0.execute(&s.1, sql).unwrap();
    run("create table v (id int, n timestamp_ntz, l timestamp_ltz, m time, d date)");
    run(
        "insert into v (id, n) values (1, to_timestamp('2024-01-01')), (2, null), \
         (3, to_timestamp(1700000000)), (4, to_timestamp(1700000000.5)), \
         (5, to_timestamp('01/02/2024', 'DD/MM/YYYY')), (6, to_timestamp('2024-02-01'::date))",
    );
    run(
        "insert into v (id, l) values (7, to_timestamp_ltz('2024-01-01')), (8, null), \
         (9, to_timestamp_ltz(1700000000)), (10, try_to_timestamp_ltz('x'))",
    );
    run(
        "insert into v (id, m, d) values (11, to_time('10:00'), to_date('2024', 'YYYY')), \
         (12, null, null), (13, to_time('11', 'HH24'), '2024-01-02')",
    );
    check_rows(
        &s,
        "select id, n::varchar, l::varchar, m::varchar, d::varchar from v",
        &[
            "10|NULL|NULL|NULL|NULL",
            "11|NULL|NULL|10:00:00|2024-01-01",
            "12|NULL|NULL|NULL|NULL",
            "13|NULL|NULL|11:00:00|2024-01-02",
            "1|2024-01-01 00:00:00.000|NULL|NULL|NULL",
            "2|NULL|NULL|NULL|NULL",
            "3|2023-11-14 22:13:20.000|NULL|NULL|NULL",
            "4|2023-11-14 22:13:20.500|NULL|NULL|NULL",
            "5|2024-02-01 00:00:00.000|NULL|NULL|NULL",
            "6|2024-02-01 00:00:00.000|NULL|NULL|NULL",
            "7|NULL|2024-01-01 00:00:00.000 -0800|NULL|NULL",
            "8|NULL|NULL|NULL|NULL",
            "9|NULL|2023-11-14 14:13:20.000 -0800|NULL|NULL",
        ],
    );
}

pub(crate) fn check_rows(session: &(Service, String), sql: &str, want: &[&str]) {
    assert_eq!(rows(session, sql).unwrap(), want, "{sql}");
}

#[test]
fn a_fraction_has_the_digits_of_the_values_scale() {
    let s = session();
    let run = |sql: &str| s.0.execute(&s.1, sql).unwrap();
    run(
        "create table c (id int, n0 timestamp_ntz(0), n3 timestamp_ntz(3), n9 timestamp_ntz, \
         l0 timestamp_ltz(0), l3 timestamp_ltz(3), d date)",
    );
    run(
        "insert into c values (1, '2024-01-01', '2024-01-01 00:00:00.123', '2024-01-01 00:00:00.5', \
         '2024-01-01', '2024-01-01 00:00:00.123', '2024-01-01')",
    );
    check_rows(
        &s,
        "select to_char(n0,'SS.FF'), to_char(n3,'SS.FF'), to_char(n9,'SS.FF') from c",
        &["00.|00.123|00.500000000"],
    );
    for (from, want) in [
        (
            "n3 x from c union all select to_timestamp(5)",
            &["00.123", "05.000"][..],
        ),
        (
            "to_timestamp(5) x union all select n3 from c",
            &["00.123", "05.000"],
        ),
        ("n3 x from c union select n0 from c", &["00.000", "00.123"]),
        (
            "max(n3) x from c union all select n0 from c",
            &["00.000", "00.123"],
        ),
        ("coalesce(n0, n3) x from c", &["00.000"]),
        ("n3 x from c except select n9 from c", &["00.123000000"]),
        (
            "n3 x from c intersect select '2024-01-01 00:00:00.123'::timestamp_ntz(9)",
            &["00.123000000"],
        ),
        (
            "'10:00:00.123'::time(3) x union all select '11:00'::time(0)",
            &["00.000", "00.123"],
        ),
        // A union with a TIMESTAMP_LTZ is one too, with the largest scale.
        (
            "l3 x from c union all select d from c",
            &["00.000", "00.123"],
        ),
        ("d x from c union select l3 from c", &["00.000", "00.123"]),
        (
            "n3 x from c union all select l3 from c",
            &["00.123", "00.123"],
        ),
        ("l0 x from c union all select n0 from c", &["00.", "00."]),
    ] {
        let sql = format!("select to_char(x,'SS.FF') from (select {from})");
        check_rows(&s, &sql, want);
    }
    // Scales of columns and casts together, without a function of this module.
    for sql in [
        "select coalesce(n3, '2024-01-01'::timestamp_ntz(3)) from c",
        "select n3 x from c union all select '2024-01-01'::timestamp_ntz(3)",
        "select n3 as n9 from c",
    ] {
        let result = s.0.execute(&s.1, sql).unwrap();
        assert_eq!(
            result.columns[0].ty.to_string(),
            "TIMESTAMP_NTZ(3)",
            "{sql}"
        );
    }
    // Beside a TIMESTAMP_LTZ.
    for sql in [
        "select n3 x from c intersect select l3 from c",
        "select l3 x from c except select n0 from c",
        "select n0 x from c except select l3 from c",
        "select n0 x from c union all select l3 from c",
        "select coalesce(n3, l3) from c",
        "select iff(true, l0, n3) from c",
        "select case when true then n0 else l3 end from c",
    ] {
        let ty = s.0.execute(&s.1, sql).unwrap().columns[0].ty.to_string();
        assert!(ty.ends_with("(3)"), "{sql}: {ty}");
    }
}

/// The rows of a list must have equal metadata while the engine plans it.
#[test]
fn conditionals_stand_beside_other_values_in_a_list() {
    let s = session();
    let run = |sql: &str| s.0.execute(&s.1, sql).unwrap();
    run("create table w (a timestamp_ntz(3))");
    let rows = [
        "(iff(true, '2024-01-01'::timestamp_ntz, null)), (null)",
        "(iff(true, to_timestamp(5), null)), (null)",
        "(coalesce(to_timestamp(5), null)), (null)",
        "(case when true then to_timestamp('2024-01-01') end), ('2024-01-01')",
        "(nvl(to_timestamp(5), to_timestamp('2024-01-01'))), ('2024-01-01')",
        "(decode(1, 1, to_timestamp(5))), (null)",
        "(iff(true, to_timestamp(5), null)), (to_timestamp(5))",
        "(iff(true, '2024-01-01'::timestamp_ntz(3), '2024-01-01'::timestamp_ltz(3))), (null)",
        "(coalesce(to_timestamp(5), '2024-01-01'::timestamp_ltz(3))), (null)",
    ];
    for row in rows {
        run(&format!("insert into w values {row}"));
    }
    check_rows(&s, "select count(*), count(a) from w", &["18|12"]);
    for sql in [
        "select iff(true, a, null) from w",
        "select iff(true, coalesce(a, null), null) from w",
        "select nvl(case when true then a end, a) from w",
    ] {
        assert_eq!(
            run(sql).columns[0].ty.to_string(),
            "TIMESTAMP_NTZ(3)",
            "{sql}"
        );
    }
}

#[test]
fn grouping_finds_calls_among_the_keys() {
    let s = session();
    for key in [
        "to_timestamp(id)",
        "to_timestamp(l)",
        "to_time(n)",
        "to_date(to_timestamp(id))",
        "to_char(d, 'YYYY')",
        "to_char(n, 'FF')",
    ] {
        for keys in [format!("rollup({key})"), format!("cube({key})")] {
            let sql =
                format!("select count(*), grouping({key}) from t where id = 1 group by {keys}");
            check_rows(&s, &sql, &["1|0", "1|1"]);
        }
        // A key that is text with a length isn't found, whatever the function.
        if key.starts_with("to_char") {
            continue;
        }
        let sql = format!("select count(*), grouping({key}) from t where id = 1 group by {key}");
        check_rows(&s, &sql, &["1|0"]);
    }
}

/// Recorded on Snowflake 10.44 on 2026-12-25 (#301).
#[test]
fn a_number_cast_to_a_timestamp_counts_seconds() {
    let s = session();
    s.0.execute(&s.1, "alter session set timezone = 'UTC'")
        .unwrap();
    for (expr, want, scale) in [
        ("5::timestamp_ntz", "1970-01-01 00:00:05.000", "NTZ(0)"),
        ("5::timestamp_ltz", "1970-01-01 00:00:05.000 Z", "LTZ(0)"),
        (
            "5::number(12,2)::timestamp_ntz",
            "1970-01-01 00:00:05.000",
            "NTZ(2)",
        ),
        ("5.5::timestamp_ntz", "1970-01-01 00:00:05.500", "NTZ(1)"),
        ("5.5::timestamp_ltz", "1970-01-01 00:00:05.500 Z", "LTZ(1)"),
        (
            "5.123456789::timestamp_ntz",
            "1970-01-01 00:00:05.123",
            "NTZ(9)",
        ),
        ("(-5.5)::timestamp_ntz", "1969-12-31 23:59:54.500", "NTZ(1)"),
        ("(-0.5)::timestamp_ntz", "1969-12-31 23:59:59.500", "NTZ(1)"),
        (
            "1798178400.5::timestamp_ltz",
            "2026-12-25 06:00:00.500 Z",
            "LTZ(1)",
        ),
        ("null::int::timestamp_ntz", "NULL", "NTZ(0)"),
        (
            "5.55::timestamp_ntz(1)",
            "1970-01-01 00:00:05.550",
            "NTZ(2)",
        ),
        ("5::timestamp_ltz(6)", "1970-01-01 00:00:05.000 Z", "LTZ(0)"),
        (
            "iff(true, 5.5::timestamp_ntz(3), null)",
            "1970-01-01 00:00:05.500",
            "NTZ(1)",
        ),
        (
            "try_cast('5' as timestamp_ntz)",
            "1970-01-01 00:00:05.000",
            "NTZ(9)",
        ),
    ] {
        check_rows(&s, &format!("select ({expr})::varchar"), &[want]);
        let ty = s.0.execute(&s.1, &format!("select {expr}")).unwrap();
        assert_eq!(
            ty.columns[0].ty.to_string(),
            format!("TIMESTAMP_{scale}"),
            "{expr}"
        );
    }
    for (expr, code) in [
        ("5.5::float::timestamp_ntz", "001007"),
        ("5::float::timestamp_ltz", "001007"),
        ("null::float::timestamp_ntz", "001007"),
        ("try_cast(5 as timestamp_ntz)", "001065"),
        ("try_cast(5.5 as timestamp_ntz)", "001065"),
        ("try_cast(5 as timestamp_ltz)", "001065"),
    ] {
        let e = rows(&s, &format!("select {expr}")).unwrap_err();
        assert_eq!(e.code, code, "{expr}: {}", e.message);
    }
    // Columns, conditions, groups and cells.
    for sql in [
        "create table num (a number(12,0), b number(12,2), n timestamp_ntz)",
        "insert into num (a, b) values (5, 5.5)",
        "update num set n = b::timestamp_ntz",
        "insert into num (n) values (5.5::timestamp_ntz)",
        "insert into num (n) select 5.5::timestamp_ntz",
    ] {
        s.0.execute(&s.1, sql).unwrap();
    }
    check_rows(
        &s,
        "select n::varchar, count(*) from num where n = 5.5::timestamp_ntz group by 1",
        &["1970-01-01 00:00:05.500|3"],
    );
    check_rows(
        &s,
        "select a::timestamp_ntz::varchar, b::timestamp_ltz::varchar from num where a is not null",
        &["1970-01-01 00:00:05.000|1970-01-01 00:00:05.500 Z"],
    );
    check_rows(
        &s,
        "select grouping(b::timestamp_ntz), count(*) from num where a = 5 group by rollup(b::timestamp_ntz)",
        &["0|1", "1|1"],
    );
}

/// Recorded on Snowflake 10.44 on 2026-12-25.
#[test]
fn a_column_cuts_a_value_to_its_scale() {
    let s = session();
    let run = |sql: &str| s.0.execute(&s.1, sql).unwrap();
    run(
        "create table p (i int, n timestamp_ntz(3), l timestamp_ltz(3), m time(3), z timestamp_ntz(0))",
    );
    let (day, time) = ("2024-01-01 00:00:00", "10:00:00.123956");
    let typed = format!(
        "'{day}.123956'::timestamp_ntz, '{day}.123956'::timestamp_ltz, '{time}'::time, \
         '{day}.9'::timestamp_ntz"
    );
    run(&format!(
        "insert into p values (1, '{day}.123956', '{day}.123956', '{time}', '{day}.9')"
    ));
    run(&format!("insert into p values (2, {typed})"));
    run(&format!("insert into p select 3, {typed}"));
    run("insert into p (i) values (5)");
    run(&format!(
        "update p set n = '{day}.123956', l = '{day}.123956'::timestamp_ntz, \
         m = '{time}'::time, z = '{day}.9' where i = 5"
    ));
    run(&format!(
        "merge into p using (select 6 i, '{day}.123956'::timestamp_ntz n) s on p.i = s.i \
         when not matched then insert (i, n, l, m, z) values (s.i, s.n, s.n, '{time}', s.n)"
    ));
    let formats =
        "to_char(n, 'SS.FF9'), to_char(l, 'SS.FF9'), to_char(m, 'SS.FF9'), to_char(z, 'SS.FF9')";
    check_rows(
        &s,
        &format!("select {formats}, count(*) from p group by all"),
        &["00.123000000|00.123000000|00.123000000|00.000000000|5"],
    );
    check_rows(
        &s,
        &format!("select count(*) from p where n = '{day}.123'::timestamp_ntz"),
        &["5"],
    );
    run(
        "insert into p select 4, '1969-12-31 23:59:59.9996'::timestamp_ntz, null, \
         '23:59:59.9999'::time, '1969-12-31 23:59:59.5'::timestamp_ntz",
    );
    check_rows(
        &s,
        &format!("select {formats} from p where i = 4"),
        &["59.999000000|NULL|59.999000000|59.000000000"],
    );
}

/// Recorded on Snowflake 10.44 on 2026-12-25 (#300).
#[test]
fn a_column_of_a_values_list_is_as_wide_as_its_widest_cell() {
    let s = session();
    let run = |sql: &str| s.0.execute(&s.1, sql).unwrap();
    for (cells, ty, texts) in [
        (
            "('2024-05-18 08:00:00'::timestamp_ntz(3)), (null)",
            "TIMESTAMP_NTZ(3)",
            ["2024-05-18 08:00:00.000", "NULL"],
        ),
        (
            "(null), ('2024-05-18 08:00:00'::timestamp_ntz(3))",
            "TIMESTAMP_NTZ(3)",
            ["2024-05-18 08:00:00.000", "NULL"],
        ),
        (
            "('2024-05-18 08:00:00'::timestamp_ntz(3)), ('2024-05-18 08:00:00'::timestamp_ntz(6))",
            "TIMESTAMP_NTZ(6)",
            ["2024-05-18 08:00:00.000", "2024-05-18 08:00:00.000"],
        ),
        (
            "('2024-05-18 08:00:00'::timestamp_ntz(3)), ('2024-05-19'::date)",
            "TIMESTAMP_NTZ(3)",
            ["2024-05-18 08:00:00.000", "2024-05-19 00:00:00.000"],
        ),
        (
            "('10:00'::time(3)), (null)",
            "TIME(3)",
            ["10:00:00", "NULL"],
        ),
        (
            "('10:00'::time(3)), ('10:00'::time(5))",
            "TIME(5)",
            ["10:00:00", "10:00:00"],
        ),
        ("('ab'::varchar(5)), (null)", "VARCHAR(5)", ["NULL", "ab"]),
        (
            "('ab'::varchar(5)), ('abcdefg')",
            "VARCHAR(7)",
            ["ab", "abcdefg"],
        ),
        (
            "('ab'::varchar(5)), ('abcdefg'::varchar(9))",
            "VARCHAR(9)",
            ["ab", "abcdefg"],
        ),
        ("(to_char(5)), ('x')", "VARCHAR(134217728)", ["5", "x"]),
        (
            "(to_timestamp(5)), (null)",
            "TIMESTAMP_NTZ(0)",
            ["1970-01-01 00:00:05.000", "NULL"],
        ),
    ] {
        let sql = format!("select x from (values {cells}) v(x)");
        assert_eq!(run(&sql).columns[0].ty.to_string(), ty, "{sql}");
        check_rows(
            &s,
            &format!("select x::varchar from (values {cells}) v(x)"),
            &texts,
        );
    }

    run("create table v (n timestamp_ntz, l timestamp_ltz, s varchar)");
    for insert in [
        "(n) values ('2024-05-18 08:00:00.123456'::timestamp_ntz), (null)",
        "(n) values ('2024-05-18 08:00:00.123456'::timestamp_ntz), ('2024-05-19')",
        "(n) values (current_timestamp), (null)",
        "(n) values (current_date), ('12/25/2026')",
        "(s) values (current_date), ('12/25/2026')",
        "(s) values (to_char(5)), ('x')",
        "(s) values (5::varchar(3)), ('x')",
        "(l) values (iff(true, '2026-07-01 22:00:00.123456'::timestamp_ltz, null)), (null)",
        "(l, n) values ('2026-07-01'::timestamp_ltz(3), null), (null, '2026-07-01'::timestamp_ltz(3))",
    ] {
        run(&format!("insert into v {insert}"));
    }
    check_rows(
        &s,
        "select to_char(l, 'YYYY-MM-DD HH24:MI:SS.FF9 TZHTZM') from v where l is not null",
        &[
            "2026-07-01 00:00:00.000000000 -0700",
            "2026-07-01 22:00:00.123456000 -0700",
        ],
    );
}

/// Recorded on Snowflake 10.44 on 2026-12-25 for a list with a `TIMESTAMP_LTZ`
/// beside a `DATE`, and for `COALESCE` (#300).
#[test]
fn what_reads_a_column_of_a_values_list_has_its_type() {
    let s = session();
    let run = |sql: &str| s.0.execute(&s.1, sql).unwrap();
    let ntz = "('2024-05-18 08:00'::timestamp_ntz(3), '2024-05-18 08:00'::timestamp_ntz(3)), (null, null)";
    let varchar = "('ab'::varchar(5), 1), ('cd'::varchar(5), 2)";
    let ltz = "('2024-05-18 08:00'::timestamp_ltz(6), 1), ('2024-05-18'::date, 2)";
    for (expr, cells, ty) in [
        ("x", "(current_timestamp, 1), (null, 2)", "TIMESTAMP_LTZ(9)"),
        (
            "x",
            "(current_timestamp, 1), (current_date, 2)",
            "TIMESTAMP_LTZ(9)",
        ),
        ("coalesce(x, y)", ntz, "TIMESTAMP_NTZ(3)"),
        ("iff(true, x, y)", ntz, "TIMESTAMP_NTZ(3)"),
        ("max(case when true then x end)", ntz, "TIMESTAMP_NTZ(3)"),
        ("coalesce(x, 'abcdefghij')", varchar, "VARCHAR(10)"),
        ("coalesce(x, x)", varchar, "VARCHAR(5)"),
        ("x", ltz, "TIMESTAMP_LTZ(6)"),
        ("coalesce(x, x)", ltz, "TIMESTAMP_LTZ(6)"),
    ] {
        let sql = format!("select {expr} from (values {cells}) v(x, y)");
        assert_eq!(run(&sql).columns[0].ty.to_string(), ty, "{sql}");
    }
    for rows in [
        "('2024-05-18 08:00'::timestamp_ltz(6)), ('2024-05-18'::date)",
        "('2024-05-18'::date), ('2024-05-18 08:00'::timestamp_ltz(6))",
    ] {
        check_rows(
            &s,
            &format!("select x::varchar from (values {rows}) v(x)"),
            &[
                "2024-05-18 00:00:00.000 -0700",
                "2024-05-18 08:00:00.000 -0700",
            ],
        );
    }
}

#[test]
fn each_values_list_has_its_own_types() {
    let s = session();
    let run = |sql: &str| s.0.execute(&s.1, sql).unwrap();
    // The lists differ in the middle alone.
    for (one, other, types) in [
        (
            "abs(1)",
            "to_timestamp_ltz(5)",
            ["NUMBER(2,0)", "TIMESTAMP_LTZ(0)"],
        ),
        (
            "'2024-05-18 08:00'::timestamp_ntz(3)",
            "'2024-05-18 08:00'::timestamp_ltz(6)",
            ["TIMESTAMP_NTZ(3)", "TIMESTAMP_LTZ(6)"],
        ),
        (
            "'ab'::varchar(5)",
            "'abcdefgh'::varchar(9)",
            ["VARCHAR(5)", "VARCHAR(9)"],
        ),
        (
            "'10:00'::time(3)",
            "'2024-05-18'::timestamp_ltz(6)",
            ["TIME(3)", "TIMESTAMP_LTZ(6)"],
        ),
    ] {
        let sql = format!(
            "select a.x, b.y from (values (null), ({one}), (null)) a(x), \
             (values (null), ({other}), (null)) b(y) where a.x is not null and b.y is not null"
        );
        let result = run(&sql);
        let got: Vec<_> = result.columns.iter().map(|c| c.ty.to_string()).collect();
        assert_eq!(got, types, "{sql}");
        assert_eq!(result.rows.len(), 1);
    }
    // An INSERT that reads a list through a SELECT.
    let list = "(values ('2024-05-18 08:00'::timestamp_ltz(6)), ('2024-05-18'::date)) v(x)";
    run("create table w (v varchar)");
    run(&format!("insert into w select x::varchar from {list}"));
    run(&format!(
        "insert overwrite into w select x::varchar from {list}"
    ));
    check_rows(
        &s,
        "select v from w",
        &[
            "2024-05-18 00:00:00.000 -0700",
            "2024-05-18 08:00:00.000 -0700",
        ],
    );
    // An error names the cells' own scale.
    run("create table i (n int)");
    let ntz = "('2024-05-18'::timestamp_ntz(3))";
    for insert in [
        format!("insert into i values {ntz}, {ntz}"),
        format!("insert into i select x from (values {ntz}, {ntz}) v(x)"),
    ] {
        let e = rows(&s, &insert).unwrap_err();
        assert_eq!(e.code, "002023");
        assert!(
            e.message.contains("but got TIMESTAMP_NTZ(3) for"),
            "{}",
            e.message
        );
    }
}

/// Recorded on Snowflake 10.44 on 2026-12-25 (#443), but for the first cell,
/// which Snowflake refuses (`002014`).
#[test]
fn a_cell_with_a_timestamp_ltz_beside_null_keeps_its_clock_and_digits() {
    let s = session();
    let run = |sql: &str| s.0.execute(&s.1, sql).unwrap();
    run("create table v (n timestamp_ntz, l timestamp_ltz)");
    let ltz = "'2026-07-01 22:00:00.123456'::timestamp_ltz";
    for cell in [
        format!("coalesce({ltz}, null)"),
        format!("nvl(null, {ltz})"),
        format!("iff(true, {ltz}, null)"),
        format!("coalesce({ltz}, '2026-07-01'::timestamp_ltz)"),
        format!("nullif({ltz}, current_timestamp)"),
        format!("nvl(nullif('2026-07-01 22:00:00.123456'::timestamp_ntz, {ltz}), {ltz})"),
    ] {
        run(&format!("insert into v values ({cell}, {cell})"));
        check_rows(
            &s,
            "select to_char(n, 'YYYY-MM-DD HH24:MI:SS.FF9'), to_char(l, 'YYYY-MM-DD HH24:MI:SS.FF9 TZHTZM') from v",
            &["2026-07-01 22:00:00.123456000|2026-07-01 22:00:00.123456000 -0700"],
        );
        run("delete from v");
    }
}

#[test]
fn numbers_and_times_of_a_variant_follow_the_same_rules() {
    let s = session();
    let run = |sql: &str| s.0.execute(&s.1, sql).unwrap();
    run("alter session set timezone = 'UTC'");
    for (json, want) in [
        ("5", "1970-01-01 00:00:05.000"),
        ("5.5", "1970-01-01 00:00:05.500"),
    ] {
        for expr in [
            format!("parse_json('{json}')::timestamp_ntz"),
            format!("parse_json('{json}')::number(5,1)::timestamp_ntz"),
        ] {
            check_rows(&s, &format!("select ({expr})::varchar"), &[want]);
        }
    }
    run("create table p (n timestamp_ntz(3), l timestamp_ltz(3), m time(3))");
    let json = r#"parse_json('{"t":"2024-01-01 00:00:00.123956","m":"10:00:00.123956"}')"#;
    run(&format!(
        "insert into p select v:t::timestamp_ntz, v:t::timestamp_ltz, v:m::time from (select {json} v)"
    ));
    run(&format!(
        "insert into p select v:t, v:t, v:m from (select {json} v)"
    ));
    check_rows(
        &s,
        "select to_char(n, 'SS.FF9'), to_char(l, 'SS.FF9'), to_char(m, 'SS.FF9'), count(*) \
         from p group by 1, 2, 3",
        &["00.123000000|00.123000000|00.123000000|2"],
    );
}
