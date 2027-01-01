//! Snowflake's answers to some 20,000 generated statements, run again here. The
//! files and their form are described in `tests/recorded_bulk/README.md`.
//!
//! `known/<file>.txt` says how many lines of a file snowmock answers differently. Another
//! number is an error, also a smaller one, or the next mistake would hide in it.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

use crate::recorded_calls::type_of;

const SETUP: &str = include_str!("../recorded_bulk/setup.sql");
/// Statements of one file run in so many services at once.
const THREADS: usize = 4;

#[derive(Debug, PartialEq)]
enum Answer {
    /// The values by row, and the type.
    Values(Vec<Option<String>>, String),
    Error(String, String),
    Ok,
}

impl Answer {
    fn recorded(text: &str) -> Self {
        if text == "ok" {
            return Self::Ok;
        }
        if let Some(error) = text.strip_prefix("ERR ") {
            let mut words = error.split(' ');
            let mut word = || words.next().unwrap().to_string();
            return Self::Error(word(), word());
        }
        let (values, ty) = text.rsplit_once("] ").unwrap();
        // The greatest length goes without saying, as in `type_of`.
        let ty = match ty {
            "VARCHAR(134217728)" => "VARCHAR",
            "BINARY(67108864)" => "BINARY",
            ty => ty,
        };
        let values = serde_json::from_str(&format!("{values}]")).unwrap();
        Self::Values(values, ty.into())
    }

    /// `self`, which is Snowflake's, against snowmock's.
    fn kind(&self, got: &Self) -> &'static str {
        match (self, got) {
            (_, Self::Error(code, _)) if code.starts_with("SNOWMOCK") => match self {
                Self::Error(..) => "code",
                _ => "unsupported",
            },
            (Self::Error(..), Self::Error(..)) => "code",
            (Self::Error(..), _) => "answered",
            (_, Self::Error(..)) => "refused",
            (Self::Values(a, t), Self::Values(b, _))
                if a.len() == b.len()
                    && a.iter()
                        .zip(b)
                        .all(|(a, b)| same_value(a.as_ref(), b.as_ref(), t)) =>
            {
                "type"
            }
            (Self::Values(_, t), Self::Values(_, u))
                if t.split('(').next() != u.split('(').next() =>
            {
                "type"
            }
            _ => "value",
        }
    }

    /// For a call whose value is up to chance: the type only.
    fn without_values(self) -> Self {
        match self {
            Self::Values(_, ty) => Self::Values(Vec::new(), ty),
            other => other,
        }
    }

    /// The elements of an array whose order isn't fixed, in order.
    fn sorted(self) -> Self {
        let Self::Values(values, ty) = self else {
            return self;
        };
        let sort = |text: Option<String>| {
            Some(
                match serde_json::from_str::<Vec<serde_json::Value>>(text.as_ref()?) {
                    Ok(mut items) => {
                        items.sort_by_key(ToString::to_string);
                        serde_json::to_string(&items).unwrap()
                    }
                    Err(_) => text?,
                },
            )
        };
        Self::Values(values.into_iter().map(sort).collect(), ty)
    }

    /// `self` is Snowflake's answer.
    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Values(a, t), Self::Values(b, u)) => {
                t == u
                    && a.len() == b.len()
                    && a.iter()
                        .zip(b)
                        .all(|(a, b)| same_value(a.as_ref(), b.as_ref(), t))
            }
            _ => self == other,
        }
    }
}

/// The same text, or for a `FLOAT` the same number as a driver's session writes it.
/// The answers were recorded in a session of the SQL API, which writes 17 digits.
/// snowmock writes the digits of a driver's session (`docs/internals/casts.md`).
fn same_value(recorded: Option<&String>, got: Option<&String>, ty: &str) -> bool {
    if recorded == got {
        return true;
    }
    let (Some(recorded), Some(got)) = (recorded, got) else {
        return false;
    };
    match (ty, recorded.parse::<f64>(), got.parse::<f64>()) {
        ("FLOAT", Ok(recorded), Ok(got)) if recorded.is_finite() && got.is_finite() => {
            // The last digits differ from one mathematics library to another.
            let near = |a: f64, b: f64| (a - b).abs() <= 1e-14 * a.abs().max(b.abs());
            near(recorded, got) || near(as_a_driver(recorded), got)
        }
        _ => false,
    }
}

/// `x` rounded to the digits that a driver's session gets: 10 below 10, one more
/// for each power of ten, and 15 at most.
fn as_a_driver(x: f64) -> f64 {
    let exponent: i32 = format!("{x:e}")
        .rsplit_once('e')
        .unwrap()
        .1
        .parse()
        .unwrap();
    let digits = usize::try_from(10 + exponent.clamp(0, 5)).unwrap();
    format!("{x:.*e}", digits - 1).parse().unwrap()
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
    svc.execute(&token, "create database d").unwrap();
    for sql in SETUP.lines() {
        if let Err(e) = svc.execute(&token, sql.trim_end_matches(';')) {
            panic!("{sql}: {}", e.error);
        }
    }
    (svc, token)
}

fn answer(svc: &Service, token: &str, file: &str, call: &str) -> Answer {
    let run = |sql: &str| {
        svc.execute(token, sql).map_err(|e| {
            let code = e.error.code.trim_start_matches('0').to_string();
            Answer::Error(code, e.error.sqlstate.clone())
        })
    };
    if file == "ddl" {
        return run(call).map_or_else(|e| e, |_| Answer::Ok);
    }
    let values = || {
        let ty = type_of(run(&format!("select {call} r from b"))?.columns[0].ty);
        // The whole value: a cast to text cuts a second's fraction and a VARIANT's type.
        let text = match ty.split('(').next().unwrap() {
            "TIME" => "to_char(r, 'HH24:MI:SS.FF9')",
            "TIMESTAMP_NTZ" => "to_char(r, 'YYYY-MM-DD HH24:MI:SS.FF9')",
            "TIMESTAMP_LTZ" | "TIMESTAMP_TZ" => "to_char(r, 'YYYY-MM-DD HH24:MI:SS.FF9 TZH:TZM')",
            "VARIANT" => "typeof(r) || ' ' || to_json(r)",
            _ => "r::varchar",
        };
        let id = if file == "aggregates" { "1" } else { "id" };
        let sql = format!("select {text} from (select {id} id, {call} r from b) order by id");
        let values = run(&sql)?.rows.into_iter().map(|row| match &row[0] {
            Value::Null => None,
            Value::Text(text) => Some(text.clone()),
            other => Some(format!("{other:?}")),
        });
        Ok(Answer::Values(values.collect(), ty))
    };
    values().unwrap_or_else(|e| e)
}

/// The lines that snowmock answers differently, with its answer and the kind of
/// the difference.
fn differences(file: &str, lines: &[&str]) -> Vec<(&'static str, String)> {
    let (svc, token) = session();
    let mut out = Vec::new();
    for line in lines {
        // `AT (OFFSET => 0)` has the arrow too.
        let at = [" => [", " => ERR ", " => ok"]
            .iter()
            .filter_map(|a| line.find(a))
            .min();
        let (call, recorded) = line.split_at(at.unwrap());
        let recorded = &recorded[" => ".len()..];
        let mut got = answer(&svc, &token, file, call);
        let mut recorded = Answer::recorded(recorded);
        if call.contains("DISTINCT ") || call.starts_with("ARRAY_UNIQUE_AGG") {
            (got, recorded) = (got.sorted(), recorded.sorted());
        }
        // Any row's value is right.
        if ["ANY_VALUE(", "MODE(", "LISTAGG(DISTINCT"]
            .iter()
            .any(|f| call.starts_with(f))
        {
            (got, recorded) = (got.without_values(), recorded.without_values());
        }
        if !recorded.same(&got) {
            let kind = recorded.kind(&got);
            out.push((kind, format!("{kind}: {line}\n  snowmock: {got:?}")));
        }
    }
    out
}

fn replay(file: &str, text: &str, known: &str) {
    let lines: Vec<&str> = text.lines().collect();
    // The statements of `ddl` build on each other.
    let each = if file == "ddl" {
        lines.len()
    } else {
        lines.len().div_ceil(THREADS)
    };
    let wrong: Vec<(&str, String)> = std::thread::scope(|scope| {
        let parts: Vec<_> = lines
            .chunks(each)
            .map(|part| scope.spawn(move || differences(file, part)))
            .collect();
        parts.into_iter().flat_map(|p| p.join().unwrap()).collect()
    });
    if std::env::var("SNOWMOCK_RECORDED").is_ok_and(|v| v == "print") {
        let mut kinds = BTreeMap::new();
        for (kind, line) in &wrong {
            println!("{line}");
            *kinds.entry(kind).or_insert(0) += 1;
        }
        println!("{file} {} {kinds:?}", wrong.len());
        return;
    }
    let known: usize = known.trim().parse().unwrap();
    assert!(
        wrong.len() == known,
        "{file}: {} of {} lines differ, and known/{file}.txt says {known}. Run with SNOWMOCK_RECORDED=print before \
         and after the change to see which. Write the number there when no new one is among them.",
        wrong.len(),
        lines.len()
    );
}

macro_rules! files {
    ($($file:ident)*) => {$(
        #[test]
        fn $file() {
            let text = include_str!(concat!("../recorded_bulk/", stringify!($file), ".txt"));
            // A number for each file, so that two changes of different files don't meet.
            let known = include_str!(concat!("../recorded_bulk/known/", stringify!($file), ".txt"));
            replay(stringify!($file), text, known);
        }
    )*};
}

files! { aggregates binary casts dates ddl formats mixed more operators unary windows }

#[test]
fn floats_are_compared_as_a_driver_writes_them() {
    let same = |recorded: &str, got: &str, ty: &str| {
        same_value(Some(&recorded.into()), Some(&got.into()), ty)
    };
    for (recorded, got) in [
        // The texts of a driver's session in docs/internals/casts.md.
        ("0.33333333333333331", "0.3333333333"),
        ("33.333333333333336", "33.333333333"),
        ("333333.33333333331", "333333.333333333"),
        ("3333333.3333333335", "3333333.33333333"),
        ("0.30000000000000004", "0.3"),
        ("1.2345678901234568e+17", "1.23456789012346e+17"),
        ("-0.049958374957879977", "-0.04995837496"),
        ("1.0000000000000002", "1"),
        ("NaN", "NaN"),
    ] {
        assert!(same(recorded, got, "FLOAT"), "{recorded} {got}");
    }
    for (recorded, got, ty) in [
        // The last digit that is written, and one digit too few.
        ("0.33333333333333331", "0.3333333334", "FLOAT"),
        ("33.333333333333336", "33.33333333", "FLOAT"),
        ("0.33333333333333331", "0.333333333", "FLOAT"),
        ("25", "26", "FLOAT"),
        ("inf", "1", "FLOAT"),
        ("NaN", "1", "FLOAT"),
        ("0", "1e-12", "FLOAT"),
        // Only a FLOAT.
        ("0.33333333333333331", "0.3333333333", "VARCHAR(20)"),
        ("0.33333333333333331", "0.3333333333", "NUMBER(38,20)"),
    ] {
        assert!(!same(recorded, got, ty), "{recorded} {got} {ty}");
    }
}
