//! Snowflake's answers to some 20,000 generated statements, run again here. The
//! files and their form are described in `tests/recorded_bulk/README.md`.
//!
//! `known.txt` says how many lines of a file snowmock answers differently. More
//! than that is an error.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

use crate::recorded_calls::type_of;

const SETUP: &str = include_str!("../recorded_bulk/setup.sql");
const KNOWN: &str = include_str!("../recorded_bulk/known.txt");
/// Statements of one file run in so many services at once.
const THREADS: usize = 4;

#[derive(Debug, PartialEq)]
enum Answer {
    /// The values by row, and the type.
    Values(Vec<String>, String),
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
                if a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same_value(a, b, t)) =>
            {
                "type"
            }
            _ => "value",
        }
    }

    /// The elements of an array whose order isn't fixed, in order.
    fn sorted(self) -> Self {
        let Self::Values(values, ty) = self else {
            return self;
        };
        let sort = |text: String| match serde_json::from_str::<Vec<serde_json::Value>>(&text) {
            Ok(mut items) => {
                items.sort_by_key(ToString::to_string);
                serde_json::to_string(&items).unwrap()
            }
            Err(_) => text,
        };
        Self::Values(values.into_iter().map(sort).collect(), ty)
    }

    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Values(a, t), Self::Values(b, u)) => {
                t == u && a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same_value(a, b, t))
            }
            _ => self == other,
        }
    }
}

/// Two floats are the same when they differ in the last digits only.
fn same_value(a: &str, b: &str, ty: &str) -> bool {
    if a == b {
        return true;
    }
    match (ty, a.parse::<f64>(), b.parse::<f64>()) {
        ("FLOAT", Ok(a), Ok(b)) => (a - b).abs() <= 1e-14 * a.abs().max(b.abs()),
        _ => false,
    }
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
            Answer::Error(code, e.error.sqlstate.to_string())
        })
    };
    if file == "ddl" {
        return run(call).map_or_else(|e| e, |_| Answer::Ok);
    }
    let order = if file == "aggregates" {
        ""
    } else {
        " order by id"
    };
    let values = || {
        let ty = type_of(
            run(&format!("select {call} r from b"))?.columns[0]
                .ty
                .clone(),
        );
        let out = run(&format!("select ({call})::varchar r from b{order}"))?;
        let text = |row: &Vec<Value>| match &row[0] {
            Value::Null => "-".into(),
            Value::Text(text) => text.to_string(),
            other => format!("{other:?}"),
        };
        Ok(Answer::Values(out.rows.iter().map(text).collect(), ty))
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
        if !got.same(&recorded) {
            let kind = recorded.kind(&got);
            out.push((kind, format!("{kind}: {line}\n  snowmock: {got:?}")));
        }
    }
    out
}

fn replay(file: &str, text: &str) {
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
    let known = KNOWN
        .lines()
        .find_map(|l| l.strip_prefix(file)?.trim().parse::<usize>().ok())
        .unwrap();
    let mut message = String::new();
    if wrong.len() != known {
        write!(
            message,
            "{file}: {} of {} lines differ, and known.txt says {known}. Run with SNOWMOCK_RECORDED=print \
             on both versions to see which; write the number there if it fell.",
            wrong.len(),
            lines.len()
        )
        .unwrap();
    }
    assert!(wrong.len() <= known, "{message}");
    if !message.is_empty() {
        eprintln!("{message}");
    }
}

macro_rules! files {
    ($($file:ident)*) => {$(
        #[test]
        fn $file() {
            let text = include_str!(concat!("../recorded_bulk/", stringify!($file), ".txt"));
            replay(stringify!($file), text);
        }
    )*};
}

files! { aggregates binary casts dates ddl formats mixed more operators unary windows }
