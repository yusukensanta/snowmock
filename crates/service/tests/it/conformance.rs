//! The conformance cases of `clients/conformance/cases/`: each runs in a fresh
//! service, and its answers are compared with the ones Snowflake gave.
//!
//! ADR 0021 has the form of the files and says what "pass" means.
//! `clients/conformance/failing.txt` lists the cases that fail. A case that
//! fails without standing there is an error here, and so is one that stands
//! there and passes.
//!
//! `SNOWMOCK_CONFORMANCE=print` prints what differs in every failing case and
//! doesn't fail.

#![allow(clippy::unwrap_used)]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use snowmock_core::{SfType, Timestamp, Value, VirtualClock, civil};
use snowmock_service::{Credentials, QueryOutcome, RequestedContext, Service};

/// Where the cases are and the list of those that fail.
fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../clients/conformance")
}

/// A file of cases.
#[derive(Debug)]
struct Script {
    /// When the answers were given.
    at: Timestamp,
    database: String,
    schema: String,
    cases: Vec<Case>,
}

#[derive(Debug)]
struct Case {
    id: String,
    steps: Vec<Step>,
}

/// A statement of a case.
#[derive(Debug, Default, PartialEq)]
struct Step {
    sql: String,
    /// `None` for a statement of the setup.
    expected: Option<Answer>,
    session: String,
    unordered: bool,
    /// The names of the columns whose values aren't compared.
    any: Vec<String>,
}

#[derive(Debug, PartialEq)]
enum Answer {
    Rows {
        columns: Vec<Column>,
        rows: Vec<Vec<Option<String>>>,
    },
    Error {
        code: String,
        sqlstate: String,
        message: String,
    },
}

#[derive(Debug, PartialEq)]
struct Column {
    name: String,
    ty: String,
    nullable: bool,
}

/// `2027-01-01T18:00:00Z`.
fn parse_time(text: &str) -> Option<Timestamp> {
    let (date, time) = text.strip_suffix('Z')?.split_once('T')?;
    let numbers = |text: &str, by: char| -> Option<[i64; 3]> {
        let parts: Option<Vec<i64>> = text.split(by).map(|n| n.parse().ok()).collect();
        parts?.try_into().ok()
    };
    let [year, month, day] = numbers(date, '-')?;
    let [hour, minute, second] = numbers(time, ':')?;
    let days = (0..200_000).find(|d| civil::civil_from_days(*d) == (year, month, day))?;
    let seconds = ((days * 24 + hour) * 60 + minute) * 60 + second;
    Some(Timestamp::from_micros(seconds * 1_000_000))
}

fn strings(json: &str) -> Result<Vec<Option<String>>, String> {
    let value: serde_json::Value = serde_json::from_str(json).map_err(|e| e.to_string())?;
    let cells = value.as_array().ok_or("no array")?;
    cells
        .iter()
        .map(|cell| match cell {
            serde_json::Value::Null => Ok(None),
            serde_json::Value::String(text) => Ok(Some(text.clone())),
            other => Err(format!("{other} is neither a string nor null")),
        })
        .collect()
}

fn columns(json: &str) -> Result<Vec<Column>, String> {
    let value: Vec<(String, String, bool)> = serde_json::from_str::<serde_json::Value>(json)
        .ok()
        .and_then(|v| {
            v.as_array()?
                .iter()
                .map(|c| match c.as_array()?.as_slice() {
                    [name, ty, nullable] => Some((
                        name.as_str()?.to_owned(),
                        ty.as_str()?.to_owned(),
                        nullable.as_bool()?,
                    )),
                    _ => None,
                })
                .collect()
        })
        .ok_or("columns are [[name, type, nullable], ...]")?;
    Ok(value
        .into_iter()
        .map(|(name, ty, nullable)| Column { name, ty, nullable })
        .collect())
}

/// Takes a marker of the statement that follows, each at most once.
fn read_marker(next: &mut Step, word: &str, rest: &str) -> Result<(), String> {
    match word {
        "@unordered" if rest.is_empty() && !next.unordered => next.unordered = true,
        "@session" if !rest.is_empty() && next.session.is_empty() => {
            rest.clone_into(&mut next.session);
        }
        "@any" if next.any.is_empty() => {
            let names: Option<Vec<String>> = strings(rest)?.into_iter().collect();
            next.any = names.filter(|n| !n.is_empty()).ok_or("no names")?;
        }
        _ => return Err("a marker without sense".into()),
    }
    Ok(())
}

/// Takes one more line of an answer: `columns`, `row` or `error`.
fn read_answer(answer: &mut Answer, word: &str, rest: &str) -> Result<(), String> {
    match (word, &mut *answer) {
        ("row", Answer::Rows { columns, rows }) if !columns.is_empty() => {
            let row = strings(rest)?;
            if row.len() != columns.len() {
                return Err("not one value for each column".into());
            }
            rows.push(row);
        }
        ("columns", Answer::Rows { columns: c, .. }) if c.is_empty() => *c = columns(rest)?,
        ("error", Answer::Rows { columns, .. }) if columns.is_empty() => {
            let parts: Option<Vec<String>> = strings(rest)?.into_iter().collect();
            let Some(Ok([code, sqlstate, message])) = parts.map(<[String; 3]>::try_from) else {
                return Err("an error is [code, SQLSTATE, message]".into());
            };
            *answer = Answer::Error {
                code,
                sqlstate,
                message,
            };
        }
        _ => return Err("an answer out of place".into()),
    }
    Ok(())
}

/// Whether every statement to compare has its answer.
fn complete(cases: &[Case]) -> Result<(), String> {
    for case in cases {
        for step in &case.steps {
            let names: Vec<&String> = match &step.expected {
                Some(Answer::Rows { columns, .. }) => columns.iter().map(|c| &c.name).collect(),
                _ => Vec::new(),
            };
            if let Some(name) = step.any.iter().find(|n| !names.contains(n)) {
                return Err(format!("{}: @any names no column {name}", case.id));
            }
            if matches!(&step.expected, Some(Answer::Rows { columns, .. }) if columns.is_empty()) {
                return Err(format!("{}: no answer to {}", case.id, step.sql));
            }
        }
        if case.steps.iter().all(|s| s.expected.is_none()) {
            return Err(format!("{}: nothing to compare", case.id));
        }
    }
    Ok(())
}

/// Reads a file whose cases start with `<area>.`.
fn parse(area: &str, text: &str) -> Result<Script, String> {
    let mut header = None;
    let mut cases: Vec<Case> = Vec::new();
    let mut next = Step::default();
    let (mut in_sql, mut empty, mut commented) = (false, false, false);
    for (number, line) in text.lines().enumerate() {
        let fail = |what: &str| format!("{area}, line {}: {what}: {line}", number + 1);
        // A statement goes on only directly under its first line.
        let goes_on = std::mem::take(&mut in_sql);
        if line.is_empty() {
            empty = true;
            continue;
        }
        let after_empty = std::mem::replace(&mut empty, false);
        if line == "#" || line.starts_with("# ") {
            // Inside a case it could hide a line of an answer.
            if !cases.is_empty() && !after_empty && !commented {
                return Err(fail("a comment inside a case"));
            }
            commented = true;
            continue;
        }
        if std::mem::replace(&mut commented, false) && !cases.is_empty() && !line.starts_with("== ")
        {
            return Err(fail("a comment inside a case, before"));
        }
        if let Some(more) = line.strip_prefix("  ") {
            let step = cases.last_mut().and_then(|c| c.steps.last_mut());
            let step = step
                .filter(|_| goes_on)
                .ok_or_else(|| fail("no statement"))?;
            step.sql.push('\n');
            step.sql.push_str(more);
            in_sql = true;
            continue;
        }
        let (word, rest) = line.split_once(' ').unwrap_or((line, ""));
        // A marker belongs to the statement that follows it, and to no other one.
        if next != Step::default()
            && !matches!(word, "@unordered" | "@session" | "@any" | "+" | ">")
        {
            return Err(fail("a marker before no statement"));
        }
        if word == "@recorded" {
            let parts: Vec<&str> = rest.split(' ').collect();
            let [time, _version, schema] = parts[..] else {
                return Err(fail("a header is <time> <version> <database>.<schema>"));
            };
            let at = parse_time(time).ok_or_else(|| fail("no time"))?;
            let (database, schema) = schema.split_once('.').ok_or_else(|| fail("no schema"))?;
            if header.is_some() || !cases.is_empty() {
                return Err(fail("one header, before the first case"));
            }
            header = Some((at, database.to_owned(), schema.to_owned()));
            continue;
        }
        if word == "==" {
            if !rest.strip_prefix(area).is_some_and(|r| r.starts_with('.')) {
                return Err(fail("the id doesn't start with the file's name"));
            }
            cases.push(Case {
                id: rest.to_owned(),
                steps: Vec::new(),
            });
            continue;
        }
        let case = cases.last_mut().ok_or_else(|| fail("no case yet"))?;
        match word {
            "@unordered" | "@session" | "@any" => {
                read_marker(&mut next, word, rest).map_err(|e| fail(&e))?;
            }
            "+" | ">" => {
                let mut step = std::mem::take(&mut next);
                rest.clone_into(&mut step.sql);
                if word == ">" {
                    // Replaced by the answer that has to follow.
                    step.expected = Some(Answer::Rows {
                        columns: Vec::new(),
                        rows: Vec::new(),
                    });
                }
                case.steps.push(step);
                in_sql = true;
            }
            "columns" | "row" | "error" => {
                let expected = case.steps.last_mut().and_then(|s| s.expected.as_mut());
                let expected = expected.ok_or_else(|| fail("an answer to no statement"))?;
                read_answer(expected, word, rest).map_err(|e| fail(&e))?;
            }
            _ => return Err(fail("unknown line")),
        }
    }
    if next != Step::default() {
        return Err(format!("{area}: a marker before no statement at the end"));
    }
    complete(&cases)?;
    let (at, database, schema) = header.ok_or_else(|| format!("{area}: no @recorded line"))?;
    Ok(Script {
        at,
        database,
        schema,
        cases,
    })
}

/// JSON without the white space between its parts.
fn compact(json: &str) -> String {
    let mut out = String::new();
    let (mut in_string, mut escaped) = (false, false);
    for c in json.chars() {
        if in_string {
            in_string = escaped || c != '"';
            escaped = !escaped && c == '\\';
        } else if c.is_whitespace() {
            continue;
        } else {
            in_string = c == '"';
        }
        out.push(c);
    }
    out
}

/// A value as the recorder writes it (the table in ADR 0021).
fn text(value: &Value, ty: &SfType, utc_offset: impl Fn(i128) -> i16) -> Option<String> {
    let zoned = |nanos: i128, minutes: i16| {
        let wall = nanos + i128::from(minutes) * 60_000_000_000;
        let (sign, m) = (if minutes < 0 { '-' } else { '+' }, minutes.unsigned_abs());
        let offset = match m {
            0 => "Z".to_owned(),
            _ => format!("{sign}{:02}{:02}", m / 60, m % 60),
        };
        format!("{} {offset}", civil::timestamp_text(wall))
    };
    Some(match value {
        Value::Null => return None,
        Value::Boolean(b) => b.to_string(),
        Value::Number { unscaled, scale } => {
            let scale = usize::from(*scale);
            let digits = format!("{:0>1$}", unscaled.unsigned_abs(), scale + 1);
            let (whole, fraction) = digits.split_at(digits.len() - scale);
            let sign = if *unscaled < 0 { "-" } else { "" };
            let point = if scale == 0 { "" } else { "." };
            format!("{sign}{whole}{point}{fraction}")
        }
        Value::Float(f) => f.to_string(),
        Value::Text(text) => match ty {
            SfType::Variant | SfType::Object | SfType::Array => compact(text),
            _ => text.clone(),
        },
        Value::Date(days) => civil::date_text(*days),
        Value::Time(nanos) => civil::time_text(*nanos),
        Value::TimestampNtz(nanos) => civil::timestamp_text(*nanos),
        Value::TimestampLtz(nanos) => zoned(*nanos, utc_offset(*nanos)),
        Value::TimestampTz {
            nanos,
            offset_minutes,
        } => zoned(*nanos, *offset_minutes),
        Value::Binary(bytes) => civil::hex_text(bytes),
    })
}

/// Whether two floats differ by at most 1e-14 of the larger one.
fn same_float(a: &str, b: &str) -> bool {
    let (Ok(a), Ok(b)) = (a.parse::<f64>(), b.parse::<f64>()) else {
        return false;
    };
    (a.is_nan() && b.is_nan())
        || a.total_cmp(&b).is_eq()
        || (a.is_finite() && b.is_finite() && (a - b).abs() <= 1e-14 * a.abs().max(b.abs()))
}

/// How one value compares; `ty` is the recorded type of its column.
fn same_value(got: Option<&String>, expected: Option<&String>, ty: &str) -> bool {
    match (got, expected) {
        (Some(got), Some(expected)) if ty == "FLOAT" => same_float(got, expected),
        _ => got == expected,
    }
}

/// What a statement answered, in the words of a case file.
fn show(answer: &Answer) -> String {
    match answer {
        Answer::Rows { columns, rows } => {
            let columns: Vec<String> = columns
                .iter()
                .map(|c| format!("{} {}", c.name, c.ty))
                .collect();
            format!("{} {}", columns.join(", "), serde_json::json!(rows))
        }
        Answer::Error {
            code,
            sqlstate,
            message,
        } => format!("error {code} {sqlstate} {message}"),
    }
}

/// Whether the answer is the recorded one. Nullability isn't part of it.
fn same(got: &Answer, step: &Step) -> bool {
    match (got, step.expected.as_ref()) {
        (
            Answer::Error { code, sqlstate, .. },
            Some(Answer::Error {
                code: c,
                sqlstate: s,
                ..
            }),
        ) => code == c && sqlstate == s,
        (
            Answer::Rows { columns, rows },
            Some(Answer::Rows {
                columns: c,
                rows: r,
            }),
        ) => {
            let same_row = |got: &Vec<Option<String>>, expected: &Vec<Option<String>>| {
                got.len() == expected.len()
                    && c.iter()
                        .zip(got.iter().zip(expected))
                        .all(|(c, (got, expected))| {
                            step.any.contains(&c.name)
                                || same_value(got.as_ref(), expected.as_ref(), &c.ty)
                        })
            };
            let same_columns = columns.len() == c.len()
                && columns
                    .iter()
                    .zip(c)
                    .all(|(a, b)| a.name == b.name && a.ty == b.ty);
            if !same_columns || rows.len() != r.len() {
                return false;
            }
            if !step.unordered {
                return rows.iter().zip(r).all(|(a, b)| same_row(a, b));
            }
            let mut left: Vec<_> = r.iter().collect();
            rows.iter().all(|row| {
                let at = left.iter().position(|e| same_row(row, e));
                at.map(|at| left.swap_remove(at)).is_some()
            })
        }
        _ => false,
    }
}

/// What came out of a case.
#[derive(Default)]
struct Run {
    /// What differs; the case passes when this is empty.
    wrong: String,
    /// Columns that can be NULL here and not on Snowflake, or the other way.
    nullable: usize,
}

fn login(svc: &Service) -> String {
    let credentials = Credentials {
        account: None,
        user: Some("conformance".into()),
    };
    svc.login(&credentials, &RequestedContext::default())
        .unwrap()
        .session_token
}

fn run(script: &Script, case: &Case) -> Run {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(script.at)));
    let prefix = format!("{}.{}.", script.database, script.schema);
    // Not a session of the case: creating a database or a schema makes it the current one.
    let setup = login(&svc);
    for sql in [
        format!("create database {}", script.database),
        format!("create schema {}.{}", script.database, script.schema),
    ] {
        svc.execute(&setup, &sql).unwrap();
    }
    // An offset that no session parameter needs to be read for.
    let offset = |out: &QueryOutcome, nanos: i128| -> i16 {
        if out.time_zone == "UTC" {
            return 0;
        }
        let sql = format!(
            "select date_part(tzh, t) * 60 + date_part(tzm, t) from (select convert_timezone('{}', \
             to_timestamp_tz({} || ' +0000')) t)",
            out.time_zone,
            format_args!("'{}'", civil::timestamp_text(nanos)),
        );
        match svc.execute(&setup, &sql).unwrap().rows[0][0] {
            Value::Number { unscaled, .. } => i16::try_from(unscaled).unwrap(),
            _ => panic!("no offset"),
        }
    };
    let mut sessions: BTreeMap<&str, String> = BTreeMap::new();
    let mut result = Run::default();
    for step in &case.steps {
        let token = sessions.entry(&step.session).or_insert_with(|| {
            let token = login(&svc);
            svc.execute(&token, "alter session set timezone = 'UTC'")
                .unwrap();
            token
        });
        let got = match svc.execute(token, &step.sql.replace('~', &prefix)) {
            Ok(out) => Answer::Rows {
                columns: out
                    .columns
                    .iter()
                    .map(|c| Column {
                        name: c.name.replace(&prefix, "~"),
                        ty: c.ty.to_string(),
                        nullable: c.nullable,
                    })
                    .collect(),
                rows: out
                    .rows
                    .iter()
                    .map(|row| {
                        let cells = row.iter().zip(&out.columns);
                        cells
                            .map(|(v, c)| {
                                text(v, &c.ty, |nanos| offset(&out, nanos))
                                    .map(|t| t.replace(&prefix, "~"))
                            })
                            .collect()
                    })
                    .collect(),
            },
            Err(e) => Answer::Error {
                code: match e.error.code.trim_start_matches('0') {
                    "" => "0".into(),
                    code => code.into(),
                },
                sqlstate: e.error.sqlstate,
                message: e.error.message.replace(&prefix, "~"),
            },
        };
        let Some(expected) = &step.expected else {
            if let Answer::Error { .. } = got {
                writeln!(result.wrong, "setup: {}\n  {}", step.sql, show(&got)).unwrap();
                return result;
            }
            continue;
        };
        if !same(&got, step) {
            writeln!(
                result.wrong,
                "> {}\n  Snowflake: {}\n  snowmock:  {}",
                step.sql,
                show(expected),
                show(&got)
            )
            .unwrap();
        } else if let (Answer::Rows { columns: a, .. }, Answer::Rows { columns: b, .. }) =
            (&got, expected)
        {
            let differ = a.iter().zip(b).filter(|(a, b)| a.nullable != b.nullable);
            result.nullable += differ.count();
        }
    }
    result
}

/// The ids in `failing.txt`.
fn failing(text: &str) -> BTreeSet<&str> {
    text.lines()
        .filter(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with("== "))
        .collect()
}

#[test]
fn cases_answer_as_snowflake_does_or_are_listed() {
    let list = std::fs::read_to_string(root().join("failing.txt")).unwrap();
    let list = failing(&list);
    let print = std::env::var("SNOWMOCK_CONFORMANCE").is_ok_and(|v| v == "print");
    let (mut problems, mut seen) = (String::new(), BTreeSet::new());
    let mut files = Vec::new();
    for suite in std::fs::read_dir(root().join("cases")).unwrap() {
        for file in std::fs::read_dir(suite.unwrap().path()).unwrap() {
            files.push(file.unwrap().path());
        }
    }
    files.sort();
    assert!(!files.is_empty(), "no cases");
    for path in files {
        let area = path.file_stem().unwrap().to_str().unwrap().to_owned();
        let suite = path.parent().unwrap().file_name().unwrap().display();
        let script = parse(&area, &std::fs::read_to_string(&path).unwrap()).unwrap();
        let (mut passed, mut nullable) = (0, 0);
        for case in &script.cases {
            if !seen.insert(case.id.clone()) {
                writeln!(problems, "{}: two cases have this id", case.id).unwrap();
            }
            let Ok(result) = std::panic::catch_unwind(|| run(&script, case)) else {
                // Listed or not: a crash isn't a known difference.
                writeln!(problems, "{} panics", case.id).unwrap();
                continue;
            };
            nullable += result.nullable;
            let fails = !result.wrong.is_empty();
            passed += usize::from(!fails);
            if fails && print {
                println!("== {}\n{}", case.id, result.wrong);
            }
            match (fails, list.contains(case.id.as_str())) {
                (true, false) => {
                    writeln!(problems, "{} fails:\n{}", case.id, result.wrong).unwrap();
                }
                (false, true) => writeln!(
                    problems,
                    "{} passes now: take it out of failing.txt",
                    case.id
                )
                .unwrap(),
                _ => {}
            }
        }
        println!(
            "{suite}/{area}: {passed} of {} cases pass, {nullable} columns differ in nullability",
            script.cases.len()
        );
    }
    for id in list {
        if !seen.contains(id) {
            writeln!(problems, "{id}: in failing.txt, and there is no such case").unwrap();
        }
    }
    assert!(print || problems.is_empty(), "{problems}");
}

#[cfg(test)]
mod form {
    use super::*;

    const HEADER: &str = "@recorded 2027-01-01T18:00:00Z 10.44.109 D.S\n";

    fn first(text: &str) -> Step {
        let mut script = parse("a", &format!("{HEADER}{text}")).unwrap();
        script.cases.remove(0).steps.pop().unwrap()
    }

    #[test]
    fn a_file_is_read() {
        let step = first(
            "# about\n\n== a.b\n+ SET x = 1\n@unordered\n@session two\n@any [\"c d\"]\n> SELECT 1\n    + 2\n  \n  x\ncolumns [[\"c d\",\"NUMBER(2,0)\",false]]\nrow [\"3\"]\nrow [null]\n",
        );
        assert_eq!(step.sql, "SELECT 1\n  + 2\n\nx");
        assert_eq!((step.session.as_str(), step.unordered), ("two", true));
        assert_eq!(step.any, ["c d"]);
        let Some(Answer::Rows { columns, rows }) = step.expected else {
            panic!("no rows")
        };
        assert_eq!((columns[0].ty.as_str(), rows.len()), ("NUMBER(2,0)", 2));
        let two = "== a.b\n> SELECT 1\nerror [\"1\",\"2\",\"3\"]\n\n# about the next\n# one\n\n== a.c\n> SELECT 1\nerror [\"1\",\"2\",\"3\"]\n";
        let script = parse("a", &format!("{HEADER}{two}")).unwrap();
        assert_eq!(script.cases.len(), 2);
        assert_eq!(script.at, Timestamp::from_micros(1_798_826_400_000_000));
    }

    #[test]
    fn what_has_no_meaning_is_refused() {
        for (text, why) in [
            ("== b.c\n> SELECT 1\n", "start with the file's name"),
            ("== a.b\n> SELECT 1\n", "no answer"),
            ("== a.b\n+ SELECT 1\n", "nothing to compare"),
            (
                "== a.b\n+ SELECT 1\nrow [\"1\"]\n",
                "an answer to no statement",
            ),
            ("== a.b\n> SELECT 1\nrow [\"1\"]\n", "out of place"),
            ("== a.b\n> SELECT 1\n\n  + 2\n", "no statement"),
            ("== a.b\n> SELECT 1\nwhat\n", "unknown line"),
            (
                "== a.b\n@unordered\n\n== a.c\n> SELECT 1\n",
                "before no statement",
            ),
            (
                "== a.b\n> SELECT 1\n@any [\"A\"]\ncolumns []\n",
                "before no statement",
            ),
            ("== a.b\n@unordered x\n> SELECT 1\n", "without sense"),
            ("== a.b\n@session\n> SELECT 1\n", "without sense"),
            ("== a.b\n@any [null]\n> SELECT 1\n", "no names"),
            ("== a.b\n> SELECT 1\n# row [\"1\"]\n", "a comment inside"),
            (
                "== a.b\n+ SELECT 1\n\n> SELECT 1\ncolumns [[\"A\",\"DATE\",true]]\n# row [\"1\"]\n",
                "a comment inside",
            ),
            (
                "== a.b\n> SELECT 1\ncolumns [[\"A\",\"DATE\",true]]\n\n# row [\"1\"]\n\n> SELECT 2\n",
                "a comment inside",
            ),
            (
                "== a.b\n@session x\n@session y\n> SELECT 1\n",
                "without sense",
            ),
            (
                "== a.b\n@any [\"B\"]\n> SELECT 1\ncolumns [[\"A\",\"DATE\",true]]\n",
                "no column B",
            ),
            (
                "== a.b\n> SELECT 1\ncolumns [[\"A\",\"DATE\",true]]\n@unordered\n",
                "at the end",
            ),
            (
                "== a.b\n> SELECT 1\ncolumns [[\"A\",\"DATE\",true]]\nrow []\n",
                "one value for each",
            ),
        ] {
            let error = parse("a", &format!("{HEADER}{text}")).unwrap_err();
            assert!(error.contains(why), "{text}: {error}");
        }
        assert!(parse("a", "").unwrap_err().contains("@recorded"));
    }

    fn rows(ty: &str, rows: &[&str]) -> Answer {
        Answer::Rows {
            columns: vec![Column {
                name: "A".into(),
                ty: ty.into(),
                nullable: true,
            }],
            rows: rows.iter().map(|r| vec![Some((*r).to_owned())]).collect(),
        }
    }

    #[test]
    fn an_answer_is_compared_by_type_value_and_order() {
        let mut step = Step {
            expected: Some(rows("NUMBER(3,2)", &["1.50", "2.00"])),
            ..Step::default()
        };
        assert!(same(&rows("NUMBER(3,2)", &["1.50", "2.00"]), &step));
        assert!(!same(&rows("NUMBER(3,2)", &["1.5", "2.00"]), &step));
        assert!(!same(&rows("NUMBER(4,2)", &["1.50", "2.00"]), &step));
        assert!(!same(&rows("NUMBER(3,2)", &["1.50"]), &step));
        assert!(!same(&rows("NUMBER(3,2)", &["2.00", "1.50"]), &step));
        step.unordered = true;
        assert!(same(&rows("NUMBER(3,2)", &["2.00", "1.50"]), &step));
        assert!(!same(&rows("NUMBER(3,2)", &["2.00", "2.00"]), &step));
        step.any = vec!["A".into()];
        assert!(same(&rows("NUMBER(3,2)", &["7.00", "7.00"]), &step));
    }

    #[test]
    fn an_error_is_compared_by_code_and_sqlstate() {
        let error = |code: &str, sqlstate: &str, message: &str| Answer::Error {
            code: code.into(),
            sqlstate: sqlstate.into(),
            message: message.into(),
        };
        let step = Step {
            expected: Some(error("904", "42000", "x")),
            ..Step::default()
        };
        assert!(same(&error("904", "42000", "y"), &step));
        assert!(!same(&error("904", "42601", "x"), &step));
        assert!(!same(&rows("DATE", &[]), &step));
    }

    #[test]
    fn values_are_written_as_the_recorder_does() {
        let shown = |v: Value, ty: SfType| text(&v, &ty, |_| -480).unwrap();
        let number = |unscaled, scale| Value::Number { unscaled, scale };
        let any = || SfType::Boolean;
        assert_eq!(shown(number(-5, 2), any()), "-0.05");
        assert_eq!(shown(number(150, 2), any()), "1.50");
        assert_eq!(shown(number(0, 0), any()), "0");
        assert_eq!(
            shown(Value::TimestampLtz(0), any()),
            "1969-12-31 16:00:00.000000000 -0800"
        );
        let tz = |offset_minutes| Value::TimestampTz {
            nanos: 0,
            offset_minutes,
        };
        assert_eq!(shown(tz(0), any()), "1970-01-01 00:00:00.000000000 Z");
        assert_eq!(shown(tz(330), any()), "1970-01-01 05:30:00.000000000 +0530");
        let json = Value::Text("{\n  \"a b\": [1, \"\\\" x\"]\n}".into());
        assert_eq!(
            shown(json.clone(), SfType::Variant),
            "{\"a b\":[1,\"\\\" x\"]}"
        );
        assert_ne!(
            shown(json, SfType::Varchar { length: 9 }),
            "{\"a b\":[1,\"\\\" x\"]}"
        );
        assert!(same_float("0.30000000000000004", "0.3") && same_float("NaN", "NaN"));
        assert!(same_float("inf", "inf") && !same_float("inf", "-inf"));
        assert!(!same_float("1.0000001", "1"));
    }
}
