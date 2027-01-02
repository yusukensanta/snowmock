//! `AT` and `BEFORE` behind the tables that a statement reads (recorded
//! 2027-01-01, `docs/internals/time-travel.md`): what the value of a clause is,
//! and which version it asks for. Only the one of now can be read so far.

use snowmock_core::stack::on_stack;
use snowmock_core::{SfError, SfResult, SfType, Value};
use snowmock_exec::{TableInput, stack_for};
use snowmock_sql::stage::object_name;
use snowmock_sql::{SqlQuery, VersionClause, VersionKey};

use crate::catalog_exec::CatalogExec;
use crate::streams;
use crate::views::{Expanded, Full};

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

/// `000707`: before the table was made, or outside the retention period.
fn not_available(table: &Full) -> SfError {
    SfError::new(
        "000707",
        "02000",
        format!(
            "Time travel data is not available for table {}. The requested time is either beyond \
             the allowed time travel period or before the object creation time.",
            table[2]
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
    /// `query` with its clauses taken into `clauses`, `None` if it has none.
    pub(super) fn without_versions(
        query: &SqlQuery,
        depth: usize,
        clauses: &mut Vec<VersionClause>,
    ) -> SfResult<Option<Expanded>> {
        let Some((query, found)) = on_stack(depth, || query.without_versions())?? else {
            return Ok(None);
        };
        clauses.extend(found);
        Ok(Some(Expanded::new(query, depth)))
    }

    /// Checks the clauses of a statement whose query, which reads the tables as
    /// they are now, is `query`: that one compiles first, then come the values
    /// in their order (recorded 2027-01-01).
    ///
    /// # Errors
    /// Those of the query and of the values, and `SNOWMOCK-0001` for a version
    /// that isn't the one of now.
    #[inline(never)]
    pub(super) fn check_versions(
        &self,
        clauses: &[VersionClause],
        versions: Versions,
        action: &str,
        (sql, tables): (&str, &[TableInput]),
    ) -> SfResult<()> {
        self.planned(sql, tables.to_vec())?;
        for clause in clauses {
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
            let (sql, tables) = self.prepare(&clause.value, "SELECT", None)?;
            let Some(table) = &clause.table else {
                self.planned(&sql, tables)?;
                continue;
            };
            // A description without its binds has no values either.
            if versions == Versions::Now || self.streams.lacks_bind.get() {
                self.planned(&sql, tables)?;
                continue;
            }
            let (d, s, t) = self.resolve_table(table, action)?;
            let full = [d, s, t];
            if self.store.table(&full[0], &full[1], &full[2])?.is_none()
                && streams::find(self.store, &full)?.is_some()
            {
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
            self.check_version(clause, &full, (&sql, tables))?;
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

    fn check_version(
        &self,
        clause: &VersionClause,
        table: &Full,
        (sql, tables): (&str, Vec<TableInput>),
    ) -> SfResult<()> {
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
                self.check_time(at, table)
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
                self.check_time(at, table)
            }
            VersionKey::Statement => match value {
                Value::Text(id) if is_query_id(&id) => Err(Self::past()),
                Value::Text(id) => Err(no_statement(&id)),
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
                self.check_stream(name)
            }
        }
    }

    fn past() -> SfError {
        SfError::not_supported("Time Travel (AT and BEFORE) to an old version of a table")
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

    /// Whether `table` can be read as it was at a time, in nanoseconds since 1970.
    fn check_time(&self, at: Option<i128>, table: &Full) -> SfResult<()> {
        // Snowflake counts in 64 bits (recorded 2027-01-01).
        let Some(at) = at.filter(|at| i64::try_from(*at).is_ok()) else {
            return Err(not_available(table));
        };
        let now = i128::from(self.now.as_micros()) * 1000;
        if at > now {
            return Err(SfError::new(
                "000708",
                "02000",
                format!("Future data is not yet available for table {}.", table[2]),
            ));
        }
        if at == now {
            return Ok(());
        }
        let [d, s, t] = table;
        match self.store.table(d, s, t)? {
            Some(table_now) if at < i128::from(table_now.created_on.as_micros()) * 1000 => {
                Err(not_available(table))
            }
            _ => Err(Self::past()),
        }
    }

    /// Whether there is a stream of this name, as the session finds one.
    fn check_stream(&self, name: &str) -> SfResult<()> {
        let unknown = || SfError::new("091111", "02000", format!("Stream '{name}' not found."));
        if !streams::is_plain_name(name) {
            return Err(unknown());
        }
        let parts = object_name(name).map_err(|_| unknown())?;
        let (d, s, t) = self
            .resolve_table(&parts, "SELECT")
            .map_err(|_| unknown())?;
        if streams::find(self.store, &[d, s, t])?.is_none() {
            return Err(unknown());
        }
        Err(Self::past())
    }
}
