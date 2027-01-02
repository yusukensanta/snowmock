//! Function calls as Snowflake answered them: every call of
//! `tests/recorded_calls/*.txt` runs again here, and its value, type or error has
//! to be the recorded one.
//!
//! A line is `<call> => <answer>`: the call's value as text for each row of the
//! table that [`TABLE`] makes, `-` for NULL, and what `SYSTEM$TYPEOF` says of its
//! type; or `ERR <code> <SQLSTATE> <message>`, with `\n` for a line feed
//! and `\r` for a carriage return. The
//! place of an error is not compared, and nor are the arguments in the brackets
//! of a message about their number. Where snowmock answers something else,
//! `snowmock: ` and its answer are on the next line: these are the known
//! differences.
//!
//! Recorded on 2026-12-26 against Snowflake, in a block that ran
//! `SELECT <call> r` over the table for each.
//! `SNOWMOCK_RECORDED=print` prints every difference instead of failing.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;

use snowmock_core::{SfType, Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

const TABLE: [&str; 3] = [
    "create database d",
    "create table k (id int, u varchar(5), b binary(8), n int, f float, d date, t timestamp_ntz, \
     o boolean, v variant, m varchar)",
    "insert into k select column1, column2, column3, column4, column5, column6, column7, column8, \
     parse_json(column9), null from values \
     (1, 'ab', x'0102FF', 256, 1.5, '2024-05-17'::date, '2024-05-17 10:11:12'::timestamp_ntz, true, \
     '{\"a\":1}'), (2, null, null, null, null, null, null, null, null), \
     (3, '', x'', 224, 0, '1970-01-01'::date, '1970-01-01'::timestamp_ntz, false, '\"ab\"')",
];

fn json_text(text: &str) -> String {
    let mut out = String::from('"');
    for c in text.chars() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            '\n' => out.push_str("\\n"),
            c if u32::from(c) < 32 => write!(out, "\\u{:04x}", u32::from(c)).unwrap(),
            c => out.push(c),
        }
    }
    out + "\""
}

/// `ty` as `SYSTEM$TYPEOF` writes it, without how the values are stored.
pub(crate) fn type_of(ty: SfType) -> String {
    match ty {
        SfType::Varchar {
            length: 134_217_728,
        } => "VARCHAR".into(),
        SfType::Binary { length: 67_108_864 } => "BINARY".into(),
        ty => ty.to_string(),
    }
}

/// The part of a recorded type that [`type_of`] gives.
fn recorded_type(answer: &str) -> String {
    let answer = answer
        .replace("VARCHAR(134217728)[", "VARCHAR[")
        .replace("BINARY(67108864)[", "BINARY[");
    match (answer.starts_with('['), answer.rfind('[')) {
        (true, Some(at)) if at > 0 => answer[..at].to_string(),
        _ => answer,
    }
}

/// An error's text without the parts that aren't compared.
fn compared(answer: &str) -> String {
    let mut text = answer.to_string();
    if text.starts_with("ERR SNOWMOCK-") {
        // The engine's own words, which an update of it can change.
        let end = text.find(' ').map_or(0, |at| at + 1);
        text.truncate(text[end..].find(' ').map_or(text.len(), |at| end + at));
    }
    if let Some(at) = text.find("error line ") {
        let rest = &text[at..];
        let end = rest.find("\\n").unwrap_or(rest.len());
        text.replace_range(at..at + end, "error line");
    }
    if let Some(start) = text.find("arguments for function [") {
        let name = start + "arguments for function [".len();
        if let (Some(open), Some(close)) = (text[name..].find('('), text.rfind(']'))
            && name + open < close
        {
            text.replace_range(name + open..close, "");
        }
    }
    text
}

fn answer(svc: &Service, token: &str, call: &str) -> String {
    let error = |e: snowmock_core::SfError| {
        let code = e.code.trim_start_matches('0');
        format!("ERR {code} {} {}", e.sqlstate, e.message)
            .replace('\n', "\\n")
            .replace('\r', "\\r")
    };
    let ty = match svc.execute(token, &format!("select {call} r from d.public.k")) {
        Ok(out) => out.columns[0].ty,
        Err(e) => return error(e.error),
    };
    let texts = format!("select ({call})::varchar r from d.public.k order by id");
    let rows = match svc.execute(token, &texts) {
        Ok(out) => out.rows,
        Err(e) => return error(e.error),
    };
    let values: Vec<_> = rows
        .iter()
        .map(|row| match &row[0] {
            Value::Null => json_text("-"),
            Value::Text(text) => json_text(text),
            other => panic!("{call}: {other:?}"),
        })
        .collect();
    format!("[{}] {}", values.join(","), type_of(ty))
}

fn session() -> (Service, String) {
    let clock = Arc::new(VirtualClock::starting_at(Timestamp::from_micros(0)));
    let svc = Service::new(clock);
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    (svc, token)
}

fn replay(name: &str, script: &str) {
    let (svc, token) = session();
    for sql in TABLE {
        if let Err(e) = svc.execute(&token, sql) {
            panic!("{sql}: {}", e.error);
        }
    }
    let mut wrong = String::new();
    let mut lines = script.lines().peekable();
    while let Some(line) = lines.next() {
        let (call, recorded) = line.split_once(" => ").unwrap();
        let recorded = compared(&recorded_type(recorded));
        let differs = lines.next_if(|l| l.starts_with("snowmock: "));
        let expected = differs.map_or(recorded.clone(), |l| {
            compared(&recorded_type(&l["snowmock: ".len()..]))
        });
        let got = compared(&answer(&svc, &token, call));
        if got != expected || (differs.is_some() && got == recorded) {
            writeln!(wrong, "{line}\nsnowmock: {got}").unwrap();
        }
    }
    if std::env::var("SNOWMOCK_RECORDED").is_ok_and(|v| v == "print") {
        println!("{wrong}");
        return;
    }
    assert!(wrong.is_empty(), "{name}:\n{wrong}");
}

/// `REPLACE` without a replacement, `INITCAP`, `SPLIT_PART`'s part 0 and
/// `FACTORIAL` (#384).
#[test]
fn strings() {
    replay("strings", include_str!("../recorded_calls/strings.txt"));
}

#[test]
fn encodings() {
    replay("encodings", include_str!("../recorded_calls/encodings.txt"));
}

/// Lengths below zero in a column, and `LENGTH(NULL)` where a number is expected
/// (recorded 2026-12-29).
#[test]
fn lengths() {
    replay("lengths", include_str!("../recorded_calls/lengths.txt"));
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let sql = "select count(*)::varchar from table(generator(rowcount => length(null)))";
    let out = svc.execute(&token, sql).unwrap();
    assert_eq!(out.rows, [[Value::Text("0".into())]]);
}

/// `TO_NUMBER`, `TO_DOUBLE`, their `TRY_` forms and the casts of texts.
#[test]
fn conversions() {
    replay(
        "conversions",
        include_str!("../recorded_calls/conversions.txt"),
    );
}

/// `EQUAL_NULL`, `BOOLAND`, `BOOLOR`, `BOOLXOR` and `BOOLNOT`.
#[test]
fn booleans() {
    replay("booleans", include_str!("../recorded_calls/booleans.txt"));
}

/// `EQUAL_NULL` compares a `TIMESTAMP_TZ` by its instant, as `=` does.
#[test]
fn equal_null_of_a_timestamp_with_a_zone() {
    let (svc, token) = session();
    let zoned = "to_timestamp_tz('2024-01-01 00:00 +00:00')";
    for other in [
        "'2024-01-01 00:00 +00:00'",
        "to_timestamp_tz('2024-01-01 01:00 +01:00')",
        "'2024-01-01'::timestamp_ntz",
    ] {
        let sql =
            format!("select equal_null({zoned}, {other})::varchar, ({zoned} = {other})::varchar");
        let out = svc.execute(&token, &sql).map_err(|e| e.error).unwrap();
        assert_eq!(out.rows[0][0], out.rows[0][1], "{other}");
    }
}

/// `UNICODE`, `RTRIMMED_LENGTH`, `JAROWINKLER_SIMILARITY` and `HAVERSINE`.
#[test]
fn measures() {
    replay("measures", include_str!("../recorded_calls/measures.txt"));
}

/// `PARSE_URL`.
#[test]
fn urls() {
    replay("urls", include_str!("../recorded_calls/urls.txt"));
}

/// `GREATEST_IGNORE_NULLS` and `LEAST_IGNORE_NULLS`.
#[test]
fn ignoring_nulls() {
    replay(
        "ignore_nulls",
        include_str!("../recorded_calls/ignore_nulls.txt"),
    );
}

/// `DIV0`, `DIV0NULL`, `ZEROIFNULL`, `NULLIFZERO`, `SQUARE` and `MOD`.
#[test]
fn zero() {
    replay("zero", include_str!("../recorded_calls/zero.txt"));
}

/// Of aggregates, recorded over the same table.
#[test]
fn zero_functions_of_aggregates() {
    let (svc, token) = session();
    for sql in TABLE {
        svc.execute(&token, sql).unwrap();
    }
    for (call, value) in [
        ("div0(sum(n), sum(id - 2))", "0.000000"),
        ("zeroifnull(sum(n))", "480"),
        ("zeroifnull(count(n))", "2"),
    ] {
        let sql = format!("select ({call})::varchar from d.public.k");
        let out = svc.execute(&token, &sql).unwrap();
        assert_eq!(out.rows, [[Value::Text(value.into())]], "{call}");
    }
}

/// A bind has no value while a statement is described.
#[test]
fn a_size_from_a_bind_is_described() {
    let (svc, token) = session();
    let described = svc
        .describe(&token, "select sha2('a', ?)", &BTreeMap::new())
        .unwrap();
    assert_eq!(described.columns[0].ty, SfType::Varchar { length: 128 });
}

/// Recorded: `SHA2` looks at its size for each row.
#[test]
fn a_bad_size_is_no_error_without_a_row() {
    let (svc, token) = session();
    for size in ["null", "100"] {
        let from = "from (select 'a' c where 1 = 0)";
        let out = svc.execute(&token, &format!("select sha2(c, {size}) {from}"));
        assert!(out.is_ok_and(|out| out.rows.is_empty()), "{size}");
        let error = svc.execute(&token, &format!("select sha2('a', {size})"));
        assert_eq!(error.err().unwrap().error.code, "100050", "{size}");
    }
}

/// Recorded: line feeds count for the longest string, and `INSERT` of BINARY
/// has the longest binary value as its limit.
#[test]
fn results_that_are_too_long() {
    let (svc, token) = session();
    let long = "to_binary(space(40000000), 'utf-8')";
    for (sql, code, end) in [
        (
            "select length(base64_encode(space(50331649), 1))".to_owned(),
            "100078",
            "    ...' is too long and would be truncated in 'BASE64_ENCODE'",
        ),
        (
            format!("select length(insert({long}, 1, 0, {long}))"),
            "100145",
            "2020...' is too long and would be truncated in 'CONCAT'",
        ),
    ] {
        let error = svc.execute(&token, &sql).err().unwrap().error;
        assert_eq!(error.code, code, "{sql}");
        assert!(error.message.ends_with(end), "{sql}: {}", error.message);
    }
}

/// `STARTSWITH`, `ENDSWITH`, `CONTAINS`, `EDITDISTANCE`, `REGEXP_SUBSTR`,
/// `REGEXP_SUBSTR_ALL` and `REGEXP_INSTR` with a group (#569).
#[test]
fn text_matching() {
    replay(
        "text_matching",
        include_str!("../recorded_calls/text_matching.txt"),
    );
}

/// `TO_BOOLEAN`, `TRY_TO_BOOLEAN` and `UUID_STRING` (#569).
#[test]
fn booleans_and_uuids() {
    replay(
        "booleans_and_uuids",
        include_str!("../recorded_calls/booleans_and_uuids.txt"),
    );
}

/// Recorded: each row and each call has its own random UUID.
#[test]
fn a_random_uuid_is_new_each_time() {
    let (svc, token) = session();
    for sql in [
        "create database d",
        "create table d.public.u (i int, a varchar(36) default uuid_string(), b varchar(36) default uuid_string())",
        "insert into d.public.u (i) values (1), (2), (3)",
    ] {
        assert!(svc.execute(&token, sql).is_ok(), "{sql}");
    }
    for sql in [
        "select count(distinct x) from (select a x from d.public.u union all select b from d.public.u)",
        "select count(distinct x) from (select uuid_string() x from d.public.u union all select uuid_string() from d.public.u)",
    ] {
        let out = svc.execute(&token, sql).unwrap();
        assert!(
            matches!(&out.rows[0][0], Value::Number { unscaled: 6, .. }),
            "{sql}: {:?}",
            out.rows
        );
    }
}

/// The `BIT…` functions and `WIDTH_BUCKET` (#569).
#[test]
fn bits() {
    replay("bits", include_str!("../recorded_calls/bits.txt"));
}

/// `WIDTH_BUCKET` and the `BIT…` functions fail where they can't answer.
#[test]
fn bit_and_bucket_arguments_are_read_exactly() {
    let (svc, token) = session();
    let run = |sql: &str| svc.execute(&token, sql);
    for call in [
        "width_bucket('abc', 0, 10, 5)",
        "width_bucket(5, 'abc', 10, 5)",
        "width_bucket('', 0, 10, 5)",
        "width_bucket('abc', 0::float, 10, 5)",
    ] {
        let error = run(&format!("select {call}")).err().unwrap().error;
        assert_eq!(error.code, "100038", "{call}");
    }
    for call in [
        "width_bucket(50000000000000000000000000000000000000, \
         0.0000000000000000000000000000000000001, 90000000000000000000000000000000000000, 1000)",
        "width_bucket(0, -1e308::float, 1e308::float, 4)",
        "width_bucket(5, 'nan'::float, 10, 5)",
    ] {
        assert!(run(&format!("select {call}")).is_err(), "{call}");
    }
    let sql = "select bitor(parse_json('9007199254740993'), 0), \
               width_bucket(parse_json('9007199254740993'), 9007199254740992, 9007199254740994, 2)";
    let row = &run(sql).unwrap().rows[0];
    // As a FLOAT, which a VARIANT is for WIDTH_BUCKET, the number is the one before
    // (recorded 2027-01-01, #1716).
    let numbers = [9_007_199_254_740_993_i128, 1];
    for (value, expected) in row.iter().zip(numbers) {
        assert!(
            matches!(value, Value::Number { unscaled, .. } if *unscaled == expected),
            "{row:?}"
        );
    }
}

/// `HAVERSINE` reads a number in a `VARIANT`, as other functions of numbers do.
#[test]
fn a_distance_of_variants() {
    let (svc, token) = session();
    let sql = "select round(haversine(parse_json('0'), parse_json('0'), 0, 1), 3)::varchar";
    let out = svc.execute(&token, sql).map_err(|e| e.error).unwrap();
    assert_eq!(out.rows, [[Value::Text("111.195".into())]]);
}

/// What can't be written out with each argument several times is refused.
#[test]
fn ignoring_nulls_of_what_cannot_be_repeated() {
    let (svc, token) = session();
    let nested = (0..6).fold("1".to_string(), |inner, _| {
        format!("greatest_ignore_nulls({inner}, 2)")
    });
    let out = svc.execute(&token, &format!("select {nested}"));
    assert_eq!(out.err().unwrap().error.code, "002139");
    // A `?` takes its number from its place, so it isn't copied.
    let out = svc.execute(&token, "select greatest_ignore_nulls(?, 1)");
    assert!(out.is_err());
}
