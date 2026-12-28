//! Random `UNION [ALL] BY NAME`, up to three levels in each other, against a model of
//! the names, order, types and values of their columns (#1163).
//!
//! The run in CI is small. For a long one:
//!
//! ```sh
//! SNOWMOCK_UNIONS=1500 cargo test -p snowmock-service --test it union_by_name
//! ```

#![allow(clippy::unwrap_used)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

/// The types of the leaves, in the order in which a union settles on one: only the first
/// three meet in a column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Date,
    Ntz,
    Ltz,
    Text,
    Number,
}

/// The columns, with the types that a leaf can have for each.
const COLUMNS: [(&str, &[Kind]); 5] = [
    ("A", &[Kind::Date, Kind::Ntz, Kind::Ltz]),
    ("B", &[Kind::Date, Kind::Ntz]),
    ("C", &[Kind::Date, Kind::Ltz]),
    ("P", &[Kind::Text]),
    ("Y", &[Kind::Number]),
];

/// A value as it is written: that of a timestamp in the session's zone.
type Row = BTreeMap<&'static str, &'static str>;

#[derive(Clone)]
struct Query {
    sql: String,
    columns: Vec<(&'static str, Kind)>,
    /// A column that isn't there is `NULL`.
    rows: Vec<Row>,
    is_union: bool,
}

/// A generator that gives the same numbers in each run.
struct Random(u64);

impl Random {
    fn below(&mut self, end: usize) -> usize {
        // SplitMix64.
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        usize::try_from((z ^ (z >> 31)) % end as u64).unwrap()
    }

    fn one_in(&mut self, of: usize) -> bool {
        self.below(of) == 0
    }

    fn of<T: Copy>(&mut self, values: &[T]) -> T {
        values[self.below(values.len())]
    }
}

fn leaf(random: &mut Random) -> Query {
    let mut left = COLUMNS.to_vec();
    let (mut columns, mut written, mut row) = (Vec::new(), Vec::new(), Row::new());
    for _ in 0..=random.below(4) {
        let (name, kinds) = left.remove(random.below(left.len()));
        let kind = random.of(kinds);
        let (value, ty) = match kind {
            Kind::Date => (random.of(&["2024-01-01", "2024-01-05"]), "date"),
            Kind::Ntz => (
                random.of(&["2024-01-02 05:00:00", "2024-01-05 00:00:00"]),
                "timestamp_ntz",
            ),
            Kind::Ltz => (
                random.of(&["2024-01-03 06:00:00", "2024-01-02 05:00:00"]),
                "timestamp_ltz",
            ),
            Kind::Text => (random.of(&["u", "v"]), "varchar"),
            Kind::Number => (random.of(&["1", "2"]), "int"),
        };
        if random.one_in(10) {
            written.push(format!("null::{ty} {name}"));
        } else {
            written.push(format!("'{value}'::{ty} {name}"));
            row.insert(name, value);
        }
        columns.push((name, kind));
    }
    let mut sql = format!("select {}", written.join(", "));
    if random.one_in(7) {
        sql = format!("select * from ({sql})");
    }
    Query {
        sql,
        columns,
        rows: vec![row],
        is_union: false,
    }
}

fn query(random: &mut Random, levels: usize) -> Query {
    if levels == 0 || random.one_in(3) {
        return leaf(random);
    }
    let all = !random.one_in(3);
    let branches: Vec<_> = (0..2 + random.below(3))
        .map(|_| query(random, levels - 1))
        .collect();
    let mut columns: Vec<(&str, Kind)> = Vec::new();
    for (name, kind) in branches.iter().flat_map(|b| &b.columns) {
        match columns.iter_mut().find(|(known, _)| known == name) {
            Some((_, known)) => *known = (*known).max(*kind),
            None => columns.push((name, *kind)),
        }
    }
    let mut rows: Vec<Row> = branches.iter().flat_map(|b| b.rows.clone()).collect();
    if !all {
        // A `DATE` is midnight of the day in each type.
        let mut seen = BTreeSet::new();
        rows.retain(|row| {
            let midnight = |(name, value): (&&'static str, &&str)| {
                let day = value.strip_suffix(" 00:00:00").unwrap_or(value);
                (*name, day.to_string())
            };
            seen.insert(row.iter().map(midnight).collect::<Vec<_>>())
        });
    }
    let parts: Vec<_> = branches
        .iter()
        .map(|b| {
            if b.is_union {
                format!("({})", b.sql)
            } else {
                b.sql.clone()
            }
        })
        .collect();
    let operator = if all {
        "union all by name"
    } else {
        "union by name"
    };
    Query {
        sql: parts.join(&format!(" {operator} ")),
        columns,
        rows,
        is_union: true,
    }
}

/// What a cell of type `kind` with `value` is as text.
fn text(kind: Kind, value: Option<&&str>) -> String {
    let Some(value) = value else {
        return "NULL".into();
    };
    let time = if value.len() == 10 { " 00:00:00" } else { "" };
    match kind {
        Kind::Ntz => format!("{value}{time}.000"),
        Kind::Ltz => format!("{value}{time}.000 -0800"),
        _ => (*value).to_string(),
    }
}

/// The hour of it.
fn hour(value: Option<&&str>) -> String {
    let hour = |value: &&str| value.get(11..13).map_or(0, |h| h.parse::<u8>().unwrap());
    value.map_or_else(|| "NULL".into(), |value| hour(value).to_string())
}

fn sorted(rows: impl Iterator<Item = Vec<String>>) -> Vec<Vec<String>> {
    let mut rows: Vec<_> = rows.collect();
    rows.sort_unstable();
    rows
}

/// A cell as the leaves write their values, with the time for a timestamp.
fn shown(value: &Value) -> String {
    const HOUR: i128 = 3_600_000_000_000;
    // The values are days of one month.
    let day = |days: i128| format!("2024-01-{:02}", days - 19_722);
    let time = |nanos: i128| {
        let hours = nanos / HOUR;
        assert_eq!(nanos % HOUR, 0, "{nanos}");
        format!("{} {:02}:00:00", day(hours / 24), hours % 24)
    };
    match value {
        Value::Null => "NULL".into(),
        Value::Text(text) => text.clone(),
        Value::Number { unscaled, .. } => unscaled.to_string(),
        Value::Date(days) => day(i128::from(*days)),
        Value::TimestampNtz(nanos) => time(*nanos),
        Value::TimestampLtz(nanos) => time(nanos - 8 * HOUR),
        other => format!("{other:?}"),
    }
}

/// What [`shown`] gives for a cell of type `kind` with `value`.
fn cell(kind: Kind, value: Option<&&str>) -> String {
    let Some(value) = value else {
        return "NULL".into();
    };
    let is_time = [Kind::Ntz, Kind::Ltz].contains(&kind);
    let time = if is_time && value.len() == 10 {
        " 00:00:00"
    } else {
        ""
    };
    format!("{value}{time}")
}

fn cells(rows: &[Vec<Value>]) -> Vec<Vec<String>> {
    sorted(rows.iter().map(|row| row.iter().map(shown).collect()))
}

/// What is wrong with the answers for `query`.
fn check(svc: &Service, token: &str, query: &Query) -> Result<(), String> {
    let run = |sql: &str| {
        let out = svc.execute(token, sql);
        out.map_err(|e| format!("{sql}: {}", e.error))
    };
    let Query { sql, columns, .. } = query;
    let want: Vec<_> = columns.iter().map(|(n, _)| (*n).to_string()).collect();
    let same = |what: String, got: &dyn std::fmt::Debug, want: &dyn std::fmt::Debug| {
        let (got, want) = (format!("{got:?}"), format!("{want:?}"));
        (got == want)
            .then_some(())
            .ok_or(format!("{what}\n  got  {got}\n  want {want}"))
    };
    let row = |row: &Row| columns.iter().map(|(n, k)| cell(*k, row.get(n))).collect();
    let values = sorted(query.rows.iter().map(row));
    for whole in [
        sql.clone(),
        format!("select * from ({sql})"),
        format!("with o as ({sql}) select * from o"),
    ] {
        let out = run(&whole)?;
        let names: Vec<_> = out.columns.iter().map(|c| c.name.clone()).collect();
        same(whole.clone(), &names, &want)?;
        same(whole.clone(), &cells(&out.rows), &values)?;
        for (column, (_, kind)) in out.columns.iter().zip(columns) {
            let ty = match kind {
                Kind::Date => "DATE",
                Kind::Ntz => "TIMESTAMP_NTZ",
                Kind::Ltz => "TIMESTAMP_LTZ",
                Kind::Text => "VARCHAR",
                Kind::Number => "NUMBER",
            };
            let got = column.ty.to_string();
            let got = got.split('(').next().unwrap_or_default();
            same(format!("{whole}: {}", column.name), &got, &ty)?;
        }
    }
    let texts: Vec<_> = want.iter().map(|n| format!("{n}::varchar")).collect();
    let texts = format!("select {} from ({sql})", texts.join(", "));
    let row = |row: &Row| columns.iter().map(|(n, k)| text(*k, row.get(n))).collect();
    same(
        texts.clone(),
        &cells(&run(&texts)?.rows),
        &sorted(query.rows.iter().map(row)),
    )?;
    let times = columns
        .iter()
        .filter(|(_, k)| [Kind::Ntz, Kind::Ltz].contains(k));
    let times: Vec<_> = times.map(|(n, _)| *n).collect();
    if times.is_empty() {
        return Ok(());
    }
    let hours: Vec<_> = times.iter().map(|n| format!("hour({n})")).collect();
    let hours = format!("select {} from ({sql})", hours.join(", "));
    let row = |row: &Row| times.iter().map(|n| hour(row.get(n))).collect();
    same(
        hours.clone(),
        &cells(&run(&hours)?.rows),
        &sorted(query.rows.iter().map(row)),
    )
}

#[test]
fn random_unions_by_name_are_as_the_model_says() {
    let unions = std::env::var("SNOWMOCK_UNIONS").map_or(30, |n| n.parse().unwrap());
    let clock = VirtualClock::starting_at(Timestamp::from_micros(0));
    let svc = Service::new(Arc::new(clock));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let token = svc
        .login(&credentials, &RequestedContext::default())
        .unwrap()
        .session_token;
    svc.execute(&token, "alter session set timezone = 'America/Los_Angeles'")
        .unwrap();
    let mut random = Random(1163);
    let mut wrong = Vec::new();
    let mut checked = 0;
    while checked < unions {
        let query = query(&mut random, 3);
        if query.is_union {
            checked += 1;
            wrong.extend(check(&svc, &token, &query).err());
        }
    }
    // The shortest says most.
    wrong.sort_by_key(String::len);
    let count = wrong.len();
    wrong.truncate(3);
    assert!(
        wrong.is_empty(),
        "{count} of {unions}:\n{}",
        wrong.join("\n")
    );
}
