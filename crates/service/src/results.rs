//! The statements of a session and their results, for `LAST_QUERY_ID` and
//! `RESULT_SCAN` (`docs/internals/query-results.md`).
//!
//! Snowflake writes every result to its storage and keeps it for 24 hours.
//! Here the service keeps a copy in memory: of results up to
//! [`Limits::one`], and of the last ones that together stay under
//! [`Limits::all`]. A query that reads one gets a held table of it.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use snowmock_core::{SfError, SfResult, Timestamp, Value};
use snowmock_exec::ColumnSpec;
use snowmock_sql::{ObjName, Results, SqlQuery};
use uuid::Uuid;

use crate::catalog_exec::CatalogExec;
use crate::statements::Statements;
use crate::{Column, QueryError, QueryOutcome, QueryStatus, Session, StatementKind};

/// The database and schema of the tables that hold a result, for the query
/// that reads them. No statement can name them: a name has no such characters
/// unless it is quoted, and the id is only known to the session.
const PLACE: [&str; 2] = ["$snowmock", "$results"];

/// How long a result can be read, in microseconds.
const KEPT_FOR: i64 = 24 * 60 * 60 * 1_000_000;

/// How many bytes of results are kept.
#[derive(Debug, Clone, Copy)]
struct Limits {
    /// The most of one result.
    one: usize,
    /// The most of all.
    all: usize,
}

const LIMITS: Limits = Limits {
    one: 64 << 20,
    all: 256 << 20,
};

/// What is known of a statement that ended.
#[derive(Debug)]
struct Entry {
    user: String,
    ended_at: Timestamp,
    size: usize,
    /// `None` for one that failed.
    result: Option<Arc<Stored>>,
}

#[derive(Debug)]
pub(crate) struct Stored {
    pub(crate) kind: StatementKind,
    pub(crate) columns: Vec<Column>,
    pub(crate) rows: Vec<Vec<Value>>,
    /// Those of a request of several statements, which a driver asks for by its id.
    pub(crate) statements: Vec<(String, StatementKind)>,
}

#[derive(Debug, Default)]
struct Entries {
    by_id: HashMap<Uuid, Entry>,
    /// The oldest first.
    order: VecDeque<Uuid>,
    size: usize,
}

/// The results that the service keeps.
#[derive(Debug, Default)]
pub(crate) struct Kept {
    entries: Mutex<Entries>,
    /// What `AT (STATEMENT => …)` can name.
    pub(crate) statements: Statements,
}

/// About how many bytes `rows` take, or `None` for more than `most`.
fn weight(columns: &[Column], rows: &[Vec<Value>], most: usize) -> Option<usize> {
    let row = size_of::<Vec<Value>>() + columns.len() * size_of::<Value>();
    let mut size = size_of::<Entry>() + size_of_val(columns);
    size = size.checked_add(rows.len().checked_mul(row)?)?;
    for value in rows.iter().flatten() {
        if size > most {
            return None;
        }
        size += match value {
            Value::Text(text) => text.len(),
            Value::Binary(bytes) => bytes.len(),
            _ => 0,
        };
    }
    (size <= most).then_some(size)
}

/// Column names as `RESULT_SCAN` has them: a name that an earlier column has
/// gets the first free number (recorded: `A`, `A`, `A`, `A_1` are `A`, `A_1`,
/// `A_2` and `A_1_1`).
fn distinct_names<'a>(names: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut taken: HashSet<String> = HashSet::new();
    // Where to go on counting: many columns can have one name.
    let mut next: HashMap<&str, usize> = HashMap::new();
    names
        .map(|name| {
            let mut free = name.to_string();
            while !taken.insert(free.clone()) {
                let count = next.entry(name).or_insert(0);
                *count += 1;
                free = format!("{name}_{count}");
            }
            free
        })
        .collect()
}

impl Kept {
    fn entries(&self) -> MutexGuard<'_, Entries> {
        // Nothing here can leave the entries half changed.
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Notes a statement of `session` that ran, and keeps its result.
    pub(crate) fn keep(
        &self,
        session: &mut Session,
        done: &Result<QueryOutcome, QueryError>,
        now: Timestamp,
    ) {
        let id = match done {
            Ok(outcome) => Some(outcome.query_id.as_str()),
            Err(error) => error.query_id.as_deref(),
        };
        let Some(id) = id.and_then(|id| Uuid::parse_str(id).ok()) else {
            return;
        };
        session.queries.push(id);
        let failed = done.as_ref().err().map(|failed| failed.error.clone());
        let statuses = session.statuses.lock();
        statuses
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id, failed);
        let (size, result) = match done {
            // The driver makes the result of a PUT or a GET.
            Ok(outcome) if outcome.transfer.is_some() => return,
            Ok(QueryOutcome {
                kind,
                columns,
                rows,
                statements,
                ..
            }) => {
                let Some(size) = weight(columns, rows, LIMITS.one) else {
                    return;
                };
                let (columns, rows) = (columns.clone(), rows.clone());
                let kind = *kind;
                let kept = Stored {
                    kind,
                    columns,
                    rows,
                    statements: statements.clone(),
                };
                (size, Some(Arc::new(kept)))
            }
            Err(_) => (size_of::<Entry>(), None),
        };
        let entry = Entry {
            user: session.user.clone(),
            ended_at: now,
            size,
            result,
        };
        self.entries().add(id, entry, LIMITS.all);
    }
}

impl Kept {
    /// How a statement of `user` in any session ended, while it is kept.
    pub(crate) fn status(&self, id: Uuid, user: &str, now: Timestamp) -> Option<QueryStatus> {
        let entries = self.entries();
        let entry = entries.by_id.get(&id);
        let entry = entry.filter(|e| e.user == user && !is_over(e, now))?;
        Some(match &entry.result {
            Some(_) => QueryStatus::Succeeded,
            None => QueryStatus::Failed(SfError::new(
                "000711",
                "02000",
                format!("Query {id} has no result because it failed"),
            )),
        })
    }
}

impl Entries {
    /// Adds `entry` and drops the oldest ones until all are under `most` bytes.
    fn add(&mut self, id: Uuid, entry: Entry, most: usize) {
        let now = entry.ended_at;
        self.size += entry.size;
        self.by_id.insert(id, entry);
        self.order.push_back(id);
        while let Some(oldest) = self.order.front() {
            let expired = |e: &Entry| is_over(e, now);
            if self.size <= most && !self.by_id.get(oldest).is_some_and(expired) {
                break;
            }
            let dropped = self.by_id.remove(oldest);
            self.size -= dropped.map_or(0, |e| e.size);
            self.order.pop_front();
        }
    }
}

fn is_over(entry: &Entry, now: Timestamp) -> bool {
    now.as_micros().saturating_sub(entry.ended_at.as_micros()) > KEPT_FOR
}

/// What a statement can know of the ones before it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct History<'a> {
    pub results: &'a Kept,
    /// The ids of the session's statements.
    pub queries: &'a [Uuid],
    pub user: &'a str,
}

impl History<'_> {
    /// # Errors
    /// `000709` for an unknown query and another user's, `000711` for one that
    /// failed; `SNOWMOCK-0001` for a result that isn't kept.
    pub(crate) fn rows(&self, id: Option<&str>, now: Timestamp) -> SfResult<Arc<Stored>> {
        let unknown = || {
            let id = id.unwrap_or("NULL");
            SfError::new("000709", "02000", format!("Statement {id} not found"))
        };
        // Only as the service writes it (recorded).
        let parsed = id.and_then(|id| Uuid::parse_str(id).ok().filter(|u| u.to_string() == id));
        let Some(uuid) = parsed else {
            return Err(unknown());
        };
        let entries = self.results.entries();
        match entries.by_id.get(&uuid).filter(|e| !is_over(e, now)) {
            Some(entry) if entry.user != self.user => Err(unknown()),
            Some(entry) => entry.result.clone().ok_or_else(|| {
                SfError::new(
                    "000711",
                    "02000",
                    format!("Query {uuid} has no result because it failed"),
                )
            }),
            None if self.queries.contains(&uuid) => Err(SfError::not_supported(format!(
                "RESULT_SCAN of query {uuid}, whose result was too large or too old to keep, or a file transfer's,"
            ))),
            None => Err(unknown()),
        }
    }
}

/// The results that a query reads, found while it is worked through.
#[derive(Debug)]
pub(crate) struct Reader<'a> {
    history: History<'a>,
    now: Timestamp,
    /// By the name of the table that is to hold each.
    found: Mutex<Vec<([String; 3], Arc<Stored>)>>,
}

impl Results for Reader<'_> {
    fn query_id(&self, index: i128) -> Option<String> {
        let queries = self.history.queries;
        let at = match index {
            1.. => usize::try_from(index - 1).ok()?,
            0 => return None,
            _ => queries
                .len()
                .checked_sub(usize::try_from(index.unsigned_abs()).ok()?)?,
        };
        queries.get(at).map(ToString::to_string)
    }

    fn result(&self, id: Option<&str>) -> SfResult<ObjName> {
        let rows = self.history.rows(id, self.now)?;
        let [database, schema] = PLACE.map(str::to_string);
        let name = [database, schema, id.unwrap_or_default().to_string()];
        let mut found = self.found.lock().unwrap_or_else(PoisonError::into_inner);
        if found.iter().all(|(known, _)| *known != name) {
            found.push((name.clone(), rows));
        }
        Ok(ObjName(name.to_vec()))
    }
}

impl CatalogExec<'_> {
    /// `query` with the results that it reads, which this statement then holds.
    ///
    /// # Errors
    /// Those of [`SqlQuery::with_results`].
    pub(crate) fn with_results(&self, query: SqlQuery) -> SfResult<SqlQuery> {
        let reader = self.results_reader();
        let query = query.with_results(&reader)?;
        self.hold_results(reader)?;
        Ok(query)
    }

    pub(crate) fn results_reader(&self) -> Reader<'_> {
        Reader {
            history: self.history,
            now: self.now,
            found: Mutex::default(),
        }
    }

    /// Makes the tables whose names `reader` gave out.
    pub(crate) fn hold_results(&self, reader: Reader<'_>) -> SfResult<()> {
        let found = reader.found.into_inner();
        for (name, result) in found.unwrap_or_else(PoisonError::into_inner) {
            let mut held = self.held.borrow_mut();
            if held.iter().any(|table| table.input.name == name) {
                continue;
            }
            let names = distinct_names(result.columns.iter().map(|c| c.name.as_str()));
            let columns = names.into_iter().zip(&result.columns);
            let columns = columns
                .map(|(name, column)| ColumnSpec {
                    id: 0,
                    name,
                    ty: column.ty,
                    nullable: true,
                    fill: None,
                })
                .collect();
            held.push(self.engine.hold(name, columns, &result.rows, self.now)?);
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn repeated_names_get_the_first_free_number() {
        let names = |names: &[&str]| distinct_names(names.iter().copied()).join(" ");
        assert_eq!(names(&["A", "A", "A", "A_1", "a"]), "A A_1 A_2 A_1_1 a");
        assert_eq!(names(&["A_1", "A", "A"]), "A_1 A A_2");
    }

    #[test]
    fn the_oldest_results_go_first() {
        let mut entries = Entries::default();
        let entry = |size, at| Entry {
            user: "U".to_string(),
            ended_at: Timestamp::from_micros(at),
            size,
            result: None,
        };
        let id = Uuid::from_u128;
        entries.add(id(1), entry(40, 0), 100);
        entries.add(id(2), entry(40, 1), 100);
        entries.add(id(3), entry(40, 2), 100);
        assert_eq!(entries.order, [id(2), id(3)]);
        assert_eq!(entries.size, 80);
        entries.add(id(4), entry(10, KEPT_FOR + 2), 100);
        assert_eq!(entries.order, [id(3), id(4)]);
        assert_eq!((entries.size, entries.by_id.len()), (50, 2));
    }

    #[test]
    fn a_large_result_is_not_kept() {
        let text = vec![vec![Value::text("x".repeat(1000))]];
        assert_eq!(weight(&[], &text, 1000), None);
        assert!(weight(&[], &text, 2000).unwrap() > 1000);
    }
}
