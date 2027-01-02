//! `AT` and `BEFORE` behind the tables that a statement reads (recorded
//! 2027-01-01, `docs/internals/time-travel.md`): what the value of a clause is,
//! which version it asks for, and the partitions of that one, which the log of the
//! table's changes gives (ADR 0022).

use snowmock_catalog::{
    ColumnDef, Definition, PartitionMeta, Schema, SchemaPast, Table, TableChange, TableEvent,
    TableHistory, TableKind, TablePast, retention,
};
use snowmock_core::stack::on_stack;
use snowmock_core::{SfError, SfResult, SfType, Timestamp, Value};
use snowmock_exec::{TableInput, stack_for};
use snowmock_sql::stage::object_name;
use snowmock_sql::{ObjName, SqlQuery, VersionClause, VersionKey, version_table};

use crate::catalog_exec::CatalogExec;
use crate::info_schema::missing;
use crate::statements::Naming;
use crate::streams;
use crate::views::{Expanded, Full};

const DAY: i128 = 86_400_000_000_000;

/// An old version of a table that a statement reads.
#[derive(Debug)]
pub(crate) struct OldVersion {
    /// It under the name that it has in the query.
    pub(crate) input: TableInput,
    /// The table's own name.
    full: Full,
}

/// A table of a schema in an older version.
pub(crate) struct OfThen {
    /// It, under the name that it had.
    pub(crate) table: Table,
    pub(crate) parts: Vec<PartitionMeta>,
    /// The name that it has now, or had when it was dropped.
    pub(crate) now: Full,
    /// Whether it is there now.
    pub(crate) is_live: bool,
}

/// What has come of the clauses of a query.
pub(super) struct Asked {
    versions: Versions,
    /// The first error of a value or a version.
    pub(super) failed: Option<SfError>,
}

impl Asked {
    pub(super) fn new(versions: Versions) -> Self {
        Self {
            versions,
            failed: None,
        }
    }
}

/// Which changes a version has.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Cut {
    /// Those that are committed, and the session's own.
    Now,
    /// Those up to a time in nanoseconds since 1970, or `before` it, the session's own
    /// among them.
    Time { at: i128, before: bool },
    /// Those up to the time when a statement of another session ran.
    Ran(Timestamp),
    /// Those up to a version, which a statement that ran `at` a time stands for.
    Version { last: u64, at: Timestamp },
}

impl Cut {
    fn has(self, change: &TableChange, own: Option<u32>) -> bool {
        let is_own = own.is_some() && change.transaction == own;
        let in_time = |time: Timestamp, at: i128, before: bool| {
            let time = nanos_of(time);
            time < at || (time == at && !before)
        };
        match (self, change.committed) {
            (Self::Now, Some(_)) => true,
            (Self::Now, None) => is_own,
            (Self::Time { at, before }, Some(moment)) => in_time(moment.time, at, before),
            (Self::Time { at, before }, None) => is_own && in_time(change.made_on, at, before),
            (Self::Ran(at), Some(moment)) => moment.time <= at,
            (Self::Version { last, .. }, Some(moment)) => moment.version <= last,
            (Self::Ran(_) | Self::Version { .. }, None) => false,
        }
    }
}

impl Cut {
    /// Its time, in nanoseconds since 1970.
    fn at(self, now: Timestamp) -> i128 {
        match self {
            Self::Now => nanos_of(now),
            Self::Time { at, .. } => at,
            Self::Ran(at) | Self::Version { at, .. } => nanos_of(at),
        }
    }

    /// Whether what was made and dropped then was there, for what has no log. The time of
    /// a statement counts, and not that of its commit: the DDL that commits a transaction
    /// has begun before that.
    pub(crate) fn had(
        self,
        now: Timestamp,
        made: Timestamp,
        dropped_on: Option<Timestamp>,
    ) -> bool {
        let (at, before) = (
            self.at(now),
            matches!(self, Self::Time { before: true, .. }),
        );
        let by_then = |time: Timestamp| {
            let time = nanos_of(time);
            time < at || (time == at && !before)
        };
        by_then(made) && !dropped_on.is_some_and(by_then)
    }

    /// Whether `history` reaches back that far.
    fn is_in(self, history: &TableHistory) -> bool {
        match self {
            Self::Now => true,
            Self::Time { at, before } => {
                let since = nanos_of(history.since.time);
                since < at || (since == at && !before)
            }
            Self::Ran(at) => at >= history.since.time,
            Self::Version { last, .. } => last >= history.since.version,
        }
    }
}

fn nanos_of(time: Timestamp) -> i128 {
    i128::from(time.as_micros()) * 1000
}

/// The partitions of `past` with the changes that `cut` has, for a read with `columns`.
///
/// # Errors
/// `SNOWMOCK-0001` for a version that the log can't give, and for one with a row
/// that has no value for a column of today, and `000707` for one with rows
/// that have a column of today by the id of another one.
fn partitions(
    past: TablePast,
    columns: &[ColumnDef],
    cut: Cut,
    own: Option<u32>,
) -> SfResult<Vec<PartitionMeta>> {
    let TablePast {
        table,
        partitions,
        history,
    } = past;
    let Some(history) = history else {
        return Ok(partitions);
    };
    let stays = |change: &TableChange| cut.has(change, own);
    let undone = || history.changes.iter().filter(|change| !stays(change));
    if undone().next().is_none() {
        return Ok(partitions);
    }
    let Some(partitions) = history.undone(partitions, &stays) else {
        return Err(unreadable(
            &table,
            "another session has changed rows of an open transaction since",
        ));
    };
    let before = || undone().filter_map(|change| change.before.as_ref());
    // Their columns are found by name, and it can have been another one's.
    let old = |part: &PartitionMeta| part.columns.iter().any(|stats| stats.id == 0);
    if before().next().is_some() && partitions.iter().any(old) {
        return Err(unreadable(
            &table,
            "its columns have changed since, and it has partitions without column ids",
        ));
    }
    // The rows are older than the column and have its id: another column had it. No
    // version gives an id again, but one of 2027-01-02 that was never released did.
    let given_again = |column: &ColumnDef| {
        let has = |part: &PartitionMeta| part.columns.iter().any(|stats| stats.id == column.id);
        let was_there = |was: &Definition| was.columns.iter().any(|was| was.id == column.id);
        !before().all(was_there) && partitions.iter().any(has)
    };
    if table.columns.iter().any(given_again) {
        let Table {
            database,
            schema,
            name,
            ..
        } = table;
        return Err(not_available(Of::Table(&[database, schema, name])));
    }
    for column in columns {
        let was = || {
            let all = before().flat_map(|definition| &definition.columns);
            all.filter(|was| was.id == column.id)
        };
        // What it had is on Snowflake in the rows from before it.
        let other_default = was().any(|was| was.default != column.default);
        // Nothing says that the older values fit.
        if was().any(|was| is_narrower(column.ty, was.ty)) {
            return Err(unreadable(&table, "the type of a column is narrower now"));
        }
        for part in partitions.iter().filter(|part| part.row_count > 0) {
            let bad = match part.columns.iter().find(|stats| is_of(stats, column)) {
                Some(found) => !column.nullable && found.null_count > 0,
                None => other_default || has_no_value(column),
            };
            if bad {
                return Err(unreadable(
                    &table,
                    "it has rows without a value for a column that needs one now",
                ));
            }
        }
    }
    Ok(partitions)
}

fn is_of(stats: &snowmock_catalog::ColumnStats, column: &ColumnDef) -> bool {
    stats.id == column.id || (stats.id == 0 && stats.name == column.name)
}

/// Whether a row from before `column` has no value for it that is known. Of an identity
/// column it is `NULL` (recorded 2027-01-02).
fn has_no_value(column: &ColumnDef) -> bool {
    let of_sequence = |default: &str| snowmock_catalog::sequence::default_sequence(default);
    let default = column.default.as_deref();
    default.is_some_and(|default| of_sequence(default).is_some())
        || (default.is_none() && !column.nullable)
}

fn is_narrower(now: SfType, was: SfType) -> bool {
    match (now, was) {
        (SfType::Number { precision, .. }, SfType::Number { precision: old, .. }) => {
            precision < old
        }
        (SfType::Varchar { length }, SfType::Varchar { length: old })
        | (SfType::Binary { length }, SfType::Binary { length: old }) => length < old,
        _ => false,
    }
}

/// Makes `table` what it was in the version `cut`, and gives the partitions of that. It has
/// the columns, their names and the keys of then, and what the columns are beside that is as
/// now, for those that are still there (recorded 2027-01-01).
fn then(
    table: &mut Table,
    past: TablePast,
    cut: Cut,
    own: Option<u32>,
) -> SfResult<Vec<PartitionMeta>> {
    let stays = |change: &TableChange| cut.has(change, own);
    let history = past.history.as_ref();
    if let Some(was) = history.and_then(|history| history.definition(&stays)) {
        // Of a column that is gone, what it was last counts (recorded 2027-01-02).
        let later = history
            .iter()
            .flat_map(|history| history.changes.iter().rev());
        let later = later.filter(|change| !stays(change));
        let later: Vec<&ColumnDef> = later
            .filter_map(|change| change.before.as_ref())
            .flat_map(|was| &was.columns)
            .collect();
        let as_then = |then: &ColumnDef| {
            let now = past.table.columns.iter().chain(later.iter().copied());
            let now = now.into_iter().find(|now| now.id == then.id);
            ColumnDef {
                name: then.name.clone(),
                // What its table's keys say.
                primary_key: then.primary_key,
                unique: then.unique,
                ..now.unwrap_or(then).clone()
            }
        };
        table.columns = was.columns.iter().map(as_then).collect();
        table.constraints.clone_from(&was.constraints);
    }
    partitions(past, &table.columns, cut, own)
}

/// Whether the change of the statement `id`, which ran `at` a time, can have been taken
/// out of this log, while the one of another table is still there: nothing says then
/// which version it was.
fn is_gone(history: &TableHistory, id: &str, at: Timestamp) -> bool {
    let is_it = |change: &TableChange| change.statement.as_deref() == Some(id);
    at < history.since.time && !history.changes.iter().any(is_it)
}

fn unreadable(table: &Table, why: &str) -> SfError {
    SfError::not_supported(format!(
        "Time Travel to this version of table {}: {why}",
        table.name
    ))
}

/// What a statement does with the versions that its query asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Versions {
    /// It reads them, so the values of the clauses are checked.
    Read,
    /// It needs the columns alone, which are those of now in every version. A
    /// view can be made with a value that fails when the view is read.
    Now,
}

/// A value of a clause with its type.
type Found = (Value, SfType);

fn compilation(code: &str, sqlstate: &str, message: &str) -> SfError {
    SfError::new(code, sqlstate, format!("SQL compilation error:\n{message}"))
}

/// What a version is of.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Of<'a> {
    Table(&'a Full),
    Schema(&'a str),
}

impl std::fmt::Display for Of<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Table([.., name]) => write!(f, "table {name}"),
            Self::Schema(name) => write!(f, "schema {name}"),
        }
    }
}

/// `000707`: before it was made, or outside the retention period.
fn not_available(of: Of<'_>) -> SfError {
    SfError::new(
        "000707",
        "02000",
        format!(
            "Time travel data is not available for {of}. The requested time is either beyond \
             the allowed time travel period or before the object creation time."
        ),
    )
}

fn no_statement(id: &str) -> SfError {
    SfError::new("000709", "02000", format!("Statement {id} not found"))
}

fn not_constant(clause: &VersionClause, found: &str) -> SfError {
    let argument = match clause.key {
        VersionKey::Statement => "JOBID",
        key => key.word(),
    };
    compilation(
        "001015",
        "22023",
        &format!(
            "argument {argument} to function {} needs to be constant, found '{found}'",
            clause.word()
        ),
    )
}

/// A value as Snowflake writes a constant in an error.
fn constant(value: &Value, written: &str) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Number { .. } => number(value),
        Value::Float(f) if f.is_finite() && f.fract() == 0.0 && f.abs() < 1e15 => {
            format!("{f:.1}")
        }
        Value::Float(f) => f.to_string(),
        Value::Boolean(b) => b.to_string().to_uppercase(),
        Value::Text(text) => format!("'{}'", text.replace('\'', "''")),
        Value::Binary(bytes) => format!("X'{}'", snowmock_core::civil::hex_text(bytes)),
        _ => written.to_string(),
    }
}

/// A `NUMBER` without the zeros at its end.
fn number(value: &Value) -> String {
    let Value::Number { unscaled, scale } = *value else {
        return String::new();
    };
    let (mut unscaled, mut scale) = (unscaled, usize::from(scale));
    while scale > 0 && unscaled % 10 == 0 {
        (unscaled, scale) = (unscaled / 10, scale - 1);
    }
    let sign = if unscaled < 0 { "-" } else { "" };
    let digits = format!("{:0>width$}", unscaled.unsigned_abs(), width = scale + 1);
    let (whole, fraction) = digits.split_at(digits.len() - scale);
    let point = if scale == 0 { "" } else { "." };
    format!("{sign}{whole}{point}{fraction}")
}

/// Whether `id` has the form of a query id, in which one is written.
fn is_query_id(id: &str) -> bool {
    id.len() == 36
        && id.char_indices().all(|(at, c)| match at {
            8 | 13 | 18 | 23 => c == '-',
            _ => matches!(c, '0'..='9' | 'a'..='f'),
        })
}

/// The whole seconds of an `OFFSET`; `None` for what can't be one: another type,
/// a fraction, and what lies in the future.
fn seconds((value, ty): &Found) -> Option<i128> {
    let Value::Number { unscaled, scale } = value else {
        return None;
    };
    if !matches!(ty, SfType::Number { .. }) {
        return None;
    }
    let one = 10_i128.checked_pow(u32::from(*scale))?;
    (*unscaled <= 0 && unscaled % one == 0).then(|| unscaled / one)
}

/// The nanoseconds since 1970 of a time. One without a zone is in UTC.
fn nanos(value: &Value) -> Option<i128> {
    match value {
        Value::TimestampLtz(nanos)
        | Value::TimestampNtz(nanos)
        | Value::TimestampTz { nanos, .. } => Some(*nanos),
        Value::Date(days) => Some(i128::from(*days) * 86_400_000_000_000),
        _ => None,
    }
}

impl CatalogExec<'_> {
    /// `query` with the old versions that its clauses ask for in the place of their
    /// tables, `None` if it has none. What is wrong with one is for later
    /// ([`Asked::failed`]): such a query is only planned.
    #[inline(never)]
    pub(super) fn with_versions(
        &self,
        query: &SqlQuery,
        depth: usize,
        action: &str,
        asked: &mut Asked,
    ) -> SfResult<Option<Expanded>> {
        let clauses = on_stack(depth, || query.version_clauses())??;
        if clauses.is_empty() {
            return Ok(None);
        }
        let mut tables = Vec::with_capacity(clauses.len());
        for clause in &clauses {
            let table = match self.old_version(clause, asked.versions, action) {
                Ok(table) => table,
                Err(error) => {
                    asked.failed.get_or_insert(error);
                    None
                }
            };
            tables.push(table);
        }
        // Before the other thread, which can't reach the session.
        let names: Vec<_> = Self::catalog_tables(query)
            .filter_map(|name| {
                let (d, s, t) = self.resolve_table(&name, action).ok()?;
                Some((name, [d, s, t]))
            })
            .collect();
        let full = |name: &ObjName| {
            // That of a table that was put in just now.
            if let [d, s, t] = name.0.as_slice() {
                return Some([d, s, t].map(Clone::clone));
            }
            let found = names.iter().find(|(written, _)| written == name);
            found.map(|(_, full)| full.clone())
        };
        let query = on_stack(depth, || query.with_version_tables(&tables, &full))?;
        Ok(Some(Expanded::new(query, depth)))
    }

    /// The table that stands for the version that `clause` asks for, with the full name
    /// of its own. `None` where the query reads that one: it is there once, or only its
    /// columns count, or there is none, which the query then fails on.
    fn old_version(
        &self,
        clause: &VersionClause,
        versions: Versions,
        action: &str,
    ) -> SfResult<Option<(Full, Full)>> {
        Self::check_no_aggregate(clause)?;
        let (sql, tables) = self.prepare(&clause.value, "SELECT", None)?;
        let Some(table) = &clause.table else {
            self.planned(&sql, tables)?;
            return Ok(None);
        };
        // A description without its binds has no values either.
        if versions == Versions::Now || self.streams.lacks_bind.get() {
            self.planned(&sql, tables)?;
            return Ok(None);
        }
        let (d, s, t) = self.resolve_table(table, action)?;
        let full = [d, s, t];
        let Some(past) = self.store.past((&full[0], &full[1], &full[2]))? else {
            if streams::find(self.store, &full)?.is_some() {
                return Err(SfError::new(
                    "001857",
                    "01000",
                    format!(
                        "SQL compilation error: Cannot select from stream {}: Selecting from \
                         streams with time travel is not supported",
                        full[2]
                    ),
                ));
            }
            return match self.cut(clause, Of::Table(&full), (&sql, tables))? {
                Cut::Now => Ok(None),
                _ => Err(SfError::not_supported(format!(
                    "Time Travel (AT and BEFORE) of {}",
                    full.join(".")
                ))),
            };
        };
        let cut = self.cut(clause, Of::Table(&full), (&sql, tables))?;
        self.check_period(&past, cut, &full)?;
        let table = past.table.clone();
        let own = self.store.open_transaction()?;
        let partitions = partitions(past, &table.columns, cut, own)?;
        let mut versions = self.versions.borrow_mut();
        let name = version_table(&full, versions.len());
        versions.push(OldVersion {
            input: TableInput {
                name: name.clone(),
                columns: super::spec(&table),
                partitions,
            },
            full: full.clone(),
        });
        Ok(Some((name, full)))
    }

    /// The clause behind the source of a `CLONE`, which `query` reads. `None` when there is
    /// no value for a bind of a statement that is only looked at.
    fn clause_of(&self, query: &SqlQuery, check_only: bool) -> SfResult<Option<VersionClause>> {
        let bound = match self.bound(query) {
            Err(error) if check_only && error.code == "002049" => return Ok(None),
            bound => bound?,
        };
        let clause = bound.version_clauses()?.pop();
        let clause = clause.ok_or_else(|| SfError::internal("a CLONE without its clause"))?;
        Self::check_no_aggregate(&clause)?;
        Ok(Some(clause))
    }

    /// The version that a `CLONE` of a table asks for.
    pub(crate) fn version_to_clone(
        &self,
        query: &SqlQuery,
        check_only: bool,
    ) -> SfResult<Option<Cut>> {
        let Some(clause) = &self.clause_of(query, check_only)? else {
            return Ok(None);
        };
        let Some(table) = &clause.table else {
            return Ok(None);
        };
        let (d, s, t) = self.resolve_table(table, "CREATE TABLE")?;
        if self.store.table(&d, &s, &t)?.is_none() {
            // The statement finds that itself, unless one comes meanwhile.
            return Err(missing(table));
        }
        let (sql, tables) = self.prepare(&clause.value, "SELECT", None)?;
        self.cut(clause, Of::Table(&[d, s, t]), (&sql, tables))
            .map(Some)
    }

    /// The version that a `CLONE` of the schema `name` asks for.
    pub(crate) fn schema_version(&self, query: &SqlQuery, name: &str) -> SfResult<Option<Cut>> {
        let Some(clause) = &self.clause_of(query, false)? else {
            return Ok(None);
        };
        let (sql, tables) = self.prepare(&clause.value, "SELECT", None)?;
        self.cut(clause, Of::Schema(name), (&sql, tables)).map(Some)
    }

    /// Makes `table` what a clone of its version `cut` is, and gives the partitions of
    /// that.
    pub(crate) fn as_of(&self, table: &mut Table, cut: Cut) -> SfResult<Vec<PartitionMeta>> {
        let full = [&table.database, &table.schema, &table.name].map(Clone::clone);
        let past = self.store.past((&full[0], &full[1], &full[2]))?;
        let past = past.ok_or_else(|| SfError::internal("a table that is gone"))?;
        self.check_period(&past, cut, &full)?;
        then(table, past, cut, self.store.open_transaction()?)
    }

    /// The permanent tables that `schema` had in the version `cut`, each under the name that
    /// it had, with the one that it has now (recorded 2027-01-01). `ignore` leaves those
    /// out whose retention period doesn't reach back that far.
    pub(crate) fn tables_of_then(
        &self,
        schema: &Schema,
        cut: Cut,
        ignore: bool,
    ) -> SfResult<Vec<OfThen>> {
        let at = cut.at(self.now);
        let days = retention::of_schema(self.store.database(&schema.database)?.as_ref(), schema);
        let is_now = matches!(cut, Cut::Now);
        let too_old = at < nanos_of(self.now) - i128::from(days) * DAY;
        if !is_now && (too_old || at < nanos_of(schema.created_on)) {
            return Err(not_available(Of::Schema(&schema.name)));
        }
        let mut found: Vec<OfThen> = Vec::new();
        for SchemaPast { past, dropped_on } in
            self.store.schema_pasts(&schema.database, &schema.name)?
        {
            let gone = |on: Timestamp| nanos_of(on) <= at;
            let history = past.history.as_ref();
            let stays = |change: &TableChange| cut.has(change, None);
            let undone = || {
                let changes = history.iter().flat_map(|history| &history.changes);
                changes.filter(|change| !stays(change))
            };
            let was = undone().find_map(|change| change.before.as_ref());
            let now = [&past.table.database, &past.table.schema, &past.table.name];
            let name = was.map_or(now, |was| was.name.each_ref());
            let known = history.is_some_and(|history| cut.is_in(history));
            // The first thing that happened to it afterwards says what it was. What is not
            // in the log was made later, had gone before, or is refused below.
            let there = if known {
                match undone().find_map(|change| change.event) {
                    Some(TableEvent::Dropped) => true,
                    Some(TableEvent::Restored) => false,
                    None => dropped_on.is_none(),
                }
            } else {
                let made = nanos_of(past.table.created_on);
                (is_now || made < at) && !dropped_on.is_some_and(gone)
            };
            let here = name[0] == &schema.database && name[1] == &schema.name;
            // An old release kept temporary tables here.
            if !here || !there || past.table.kind == TableKind::Temporary {
                continue;
            }
            let now = now.map(Clone::clone);
            let [_, _, then_name] = name.map(Clone::clone);
            let of_then = [&schema.database, &schema.name, &then_name].map(Clone::clone);
            if let Err(error) = self.check_period(&past, cut, &of_then) {
                if ignore {
                    continue;
                }
                return Err(error);
            }
            let mut table = past.table.clone();
            let parts = then(&mut table, past, cut, None)?;
            table.check_types()?;
            [table.database, table.schema, table.name] = of_then;
            found.push(OfThen {
                table,
                parts,
                now,
                is_live: dropped_on.is_none(),
            });
        }
        found.sort_by(|a, b| a.table.name.cmp(&b.table.name));
        let same = |pair: &[OfThen]| pair[0].table.name == pair[1].table.name;
        if found.windows(2).any(same) {
            return Err(SfError::internal("two tables of one name in a version"));
        }
        Ok(found)
    }

    /// Fails for a version from before what is known of the table, or from before the
    /// days that it is retained for.
    fn check_period(&self, past: &TablePast, cut: Cut, full: &Full) -> SfResult<()> {
        if matches!(cut, Cut::Now) {
            return Ok(());
        }
        let at = cut.at(self.now);
        let days = i128::from(retention::of_table(self.store, &past.table)?);
        let history = past.history.as_ref();
        let known = history.is_some_and(|history| cut.is_in(history));
        let kept = days > 0 && at >= nanos_of(self.now) - days * DAY;
        // A history begins when the table is made, or later.
        if !kept || !known {
            return Err(not_available(Of::Table(full)));
        }
        Ok(())
    }

    /// `input` under its table's own name, if it stands for an old version.
    pub(super) fn by_its_name(&self, mut input: TableInput) -> TableInput {
        let versions = self.versions.borrow();
        if let Some(old) = versions.iter().find(|old| old.input.name == input.name) {
            input.name.clone_from(&old.full);
        }
        input
    }

    fn check_no_aggregate(clause: &VersionClause) -> SfResult<()> {
        if clause.aggregate {
            return Err(compilation(
                "002083",
                "42601",
                &format!(
                    "Invalid aggregate function in ON clause [{}]",
                    clause.written
                ),
            ));
        }
        Ok(())
    }

    /// The value of a clause, which `sql` gives.
    fn version_value(
        &self,
        clause: &VersionClause,
        (sql, tables): (&str, Vec<TableInput>),
        found: &str,
    ) -> SfResult<Found> {
        self.planned(sql, tables.clone())?;
        if clause.volatile {
            return Err(not_constant(clause, found));
        }
        // Snowflake takes one that it knows without reading the table, as a `MAX`.
        if !tables.is_empty() {
            return Err(SfError::not_supported(format!(
                "a value of {} that reads a table",
                clause.word()
            )));
        }
        let planning = self.planning(stack_for(sql, &tables));
        let result = self
            .engine
            .query_as(sql, tables, self.statement_time(), planning)
            // A cancelled statement says so, whatever it was at.
            .map_err(|_| {
                let cancelled = snowmock_core::cancel::current().check().err();
                cancelled.unwrap_or_else(|| not_constant(clause, found))
            })?;
        let ty = result.columns.first().map(|column| column.ty);
        let mut rows = result.rows.into_iter();
        let value = match (rows.next(), rows.next()) {
            (Some(row), None) => row.into_iter().next(),
            _ => None,
        };
        let (Some(value), Some(ty)) = (value, ty) else {
            return Err(not_constant(clause, found));
        };
        Ok((value, ty))
    }

    /// Which version of a table or a schema a clause asks for, whose value `sql` gives.
    fn cut(
        &self,
        clause: &VersionClause,
        of: Of<'_>,
        (sql, tables): (&str, Vec<TableInput>),
    ) -> SfResult<Cut> {
        let written = clause.written.as_str();
        let found = if clause.key == VersionKey::Timestamp {
            format!("CAST({written} AS TIMESTAMP_NTZ(9))")
        } else {
            written.to_string()
        };
        let (value, ty) = self.version_value(clause, (sql, tables), &found)?;
        let semi = matches!(ty, SfType::Variant | SfType::Object | SfType::Array);
        let is_null = matches!(value, Value::Null);
        if clause.key != VersionKey::Timestamp && semi && !is_null {
            return Err(not_constant(clause, &found));
        }
        match clause.key {
            VersionKey::Offset => {
                let value = (value, ty);
                let Some(seconds) = seconds(&value) else {
                    return Err(Self::invalid_value(clause, &value.0));
                };
                let now = i128::from(self.now.as_micros()) * 1000;
                let at = seconds
                    .checked_mul(1_000_000_000)
                    .and_then(|nanos| now.checked_add(nanos));
                self.time(at, clause.before, of)
            }
            VersionKey::Version => Err(Self::invalid_value(clause, &value)),
            VersionKey::Timestamp => {
                let no_time = matches!(
                    ty,
                    SfType::Boolean
                        | SfType::Time { .. }
                        | SfType::Float
                        | SfType::Binary { .. }
                        | SfType::Object
                        | SfType::Array
                );
                // `NULL` alone has a type that no value of it shows.
                if no_time && written != "NULL" {
                    return Err(compilation(
                        "001007",
                        "22023",
                        &format!(
                            "invalid type [TO_TIMESTAMP({written})] for parameter \
                             'TO_TIMESTAMP_NTZ'"
                        ),
                    ));
                }
                if ty == SfType::Variant && !is_null {
                    return Err(not_constant(clause, &found));
                }
                let at = match nanos(&value) {
                    None if !is_null => {
                        let (sql, tables) = self.prepare(&clause.time, "SELECT", None)?;
                        nanos(&self.version_value(clause, (&sql, tables), &found)?.0)
                    }
                    at => at,
                };
                self.time(at, clause.before, of)
            }
            VersionKey::Statement => match value {
                Value::Text(id) => self.statement_named(&id, clause.before, of),
                _ => Err(no_statement("null")),
            },
            VersionKey::Stream => {
                let Value::Text(name) = &value else {
                    // Also behind a `BEFORE` (recorded 2027-01-01).
                    let got = constant(&value, written);
                    let got = if is_null { "NULL" } else { &got };
                    return Err(SfError::new(
                        "000716",
                        "42804",
                        format!("Time travel AT(STREAM => _) expected a stream name, got {got}."),
                    ));
                };
                Err(self.stream_named(name))
            }
        }
    }

    fn invalid_value(clause: &VersionClause, value: &Value) -> SfError {
        let (word, key) = (clause.word(), clause.key.word());
        let value = constant(value, &clause.written);
        compilation(
            "002038",
            "22000",
            &format!("Invalid data type [{value}] in {word}({key} => {value})"),
        )
    }

    /// The version of a time, in nanoseconds since 1970.
    fn time(&self, at: Option<i128>, before: bool, of: Of<'_>) -> SfResult<Cut> {
        // Snowflake counts in 64 bits (recorded 2027-01-01).
        let Some(at) = at.filter(|at| i64::try_from(*at).is_ok()) else {
            return Err(not_available(of));
        };
        let now = nanos_of(self.now);
        if at > now {
            return Err(SfError::new(
                "000708",
                "02000",
                format!("Future data is not yet available for {of}."),
            ));
        }
        // Whatever the clock did since.
        Ok(if at == now {
            Cut::Now
        } else {
            Cut::Time { at, before }
        })
    }

    /// The version that the statement `id` stands for. One that has changed a table, in
    /// its transaction or alone, is that change. Any other gives what was there when it
    /// ran, also behind a `BEFORE` (recorded 2027-01-01).
    fn statement_named(&self, id: &str, before: bool, of: Of<'_>) -> SfResult<Cut> {
        let uuid = uuid::Uuid::parse_str(id).ok().filter(|_| is_query_id(id));
        let Some(uuid) = uuid else {
            return Err(no_statement(id));
        };
        // Their versions count apart. A schema is cloned without them.
        let is_temporary = match of {
            Of::Table([d, s, t]) => self.temporary.session((d, s, t))?.is_some(),
            Of::Schema(_) => false,
        };
        let logged = if is_temporary {
            self.temporary.named_change(id)?
        } else {
            self.store.named_change(id)?
        };
        let ran = self.history.results.statements.find(uuid);
        let refuses = match (&logged, &ran) {
            (_, Some((ran, _))) => ran.naming == Naming::Refuses,
            (Some(logged), None) => !logged.nameable,
            (None, None) => return Err(no_statement(id)),
        };
        if refuses {
            return Err(SfError::new(
                "000713",
                "22023",
                format!("Statement {id} cannot be used to specify time for time travel query."),
            ));
        }
        let store = usize::from(is_temporary);
        let committed = logged.and_then(|logged| logged.committed);
        // The versions of another session's temporary tables say nothing of these.
        if let (None, true, Some((ran, _))) = (committed, is_temporary, &ran)
            && ran.session != self.temporary.id()
        {
            return Ok(Cut::Ran(ran.at));
        }
        let made = committed.or_else(|| {
            let (ran, ended) = ran?;
            // For the statement that commits a transaction on its way, as a `CREATE`, its
            // `BEGIN` still is what was there before (recorded 2027-01-02).
            if ran.naming == Naming::Begin && ran.transaction == self.streams.transaction.get() {
                return None;
            }
            ended[store].map(|moment| (moment.version, moment))
        });
        if before
            && let Some((_, moment)) = made
            && let Of::Table([d, s, t]) = of
        {
            let past = self.store.past((d, s, t))?;
            let history = past.and_then(|past| past.history);
            let at = ran.map_or(moment.time, |(ran, _)| ran.at);
            if history.is_some_and(|history| is_gone(&history, id, at)) {
                return Err(not_available(of));
            }
        }
        Ok(match (made, ran) {
            (Some((first, moment)), ran) => Cut::Version {
                last: if before { first - 1 } else { moment.version },
                at: ran.map_or(moment.time, |(ran, _)| ran.at),
            },
            (None, Some((ran, _))) => Cut::Version {
                last: ran.versions[store].version,
                at: ran.at,
            },
            // Its transaction is open, so this server has forgotten it meanwhile.
            (None, None) => Cut::Version {
                last: u64::MAX,
                at: self.now,
            },
        })
    }

    /// The error of a clause that names a stream: whether there is one of this name, as
    /// the session finds one.
    fn stream_named(&self, name: &str) -> SfError {
        let known = || -> SfResult<bool> {
            if !streams::is_plain_name(name) {
                return Ok(false);
            }
            let parts = object_name(name)?;
            let (d, s, t) = self.resolve_table(&parts, "SELECT")?;
            Ok(streams::find(self.store, &[d, s, t])?.is_some())
        };
        if known().unwrap_or(false) {
            SfError::not_supported("AT and BEFORE with a stream")
        } else {
            SfError::new("091111", "02000", format!("Stream '{name}' not found."))
        }
    }
}
