//! `MERGE`, `UPDATE` and `DELETE`: the engine reads the table's current
//! version through the statement's source query and writes the next one, which
//! replaces it in the catalog.

use std::borrow::Cow;

use snowmock_catalog::{Added, History, Table};
use snowmock_core::{SfError, SfResult, Value};
use snowmock_exec::{MergeAction, TableInput, stack_for};
use snowmock_sql::{Merge, MergeClause, MergeStatement};

use super::{CHANGE_ATTEMPTS, COUNT, column_positions, partition_paths, written_table};
use crate::Column;
use crate::catalog_exec::{CatalogExec, Output};

/// The engine's actions for a statement's clauses over `target`, and the
/// columns of `target` whose DEFAULT or next identity value the source has to compute as well: an
/// `INSERT` gives it to the columns it leaves out. The value columns follow
/// the table's columns and three more, in the order of the clauses; those of
/// the defaults follow them.
///
/// # Errors
/// `000904` for a column the table does not have, `002025` for one named
/// twice, `002020` for an `INSERT` with another number of values than columns.
pub(crate) fn actions(
    target: &Table,
    clauses: &[MergeClause],
) -> SfResult<(Vec<MergeAction>, Vec<usize>)> {
    let first = first_value(target);
    let values: usize = clauses
        .iter()
        .map(|clause| match clause {
            MergeClause::Delete => 0,
            MergeClause::Update { given, .. } | MergeClause::Insert { given, .. } => {
                given.iter().filter(|g| **g).count()
            }
        })
        .sum();
    let mut next = first..;
    let mut defaults: Vec<usize> = Vec::new();
    let mut actions = Vec::with_capacity(clauses.len());
    for clause in clauses {
        // The value column of a DEFAULT: the source gets one for each such column.
        let mut default_of = |position: usize| {
            let place = defaults
                .iter()
                .position(|d| *d == position)
                .unwrap_or_else(|| {
                    defaults.push(position);
                    defaults.len() - 1
                });
            first + values + place
        };
        actions.push(match clause {
            MergeClause::Delete => MergeAction::Delete,
            MergeClause::Update { columns, given } => MergeAction::Update(
                column_positions(target, columns)?
                    .into_iter()
                    .zip(given)
                    .map(|(position, given)| {
                        let value = if *given { next.next() } else { None };
                        (position, value.unwrap_or_else(|| default_of(position)))
                    })
                    .collect(),
            ),
            MergeClause::Insert { columns, given } => {
                let positions = column_positions(target, columns)?;
                if positions.len() != given.len() {
                    return Err(SfError::new(
                        "002020",
                        "21S01",
                        format!(
                            "SQL compilation error:\nInsert value list does not match column list expecting {} but got {}",
                            positions.len(),
                            given.len()
                        ),
                    ));
                }
                let mut pairs: Vec<(usize, usize)> = positions
                    .iter()
                    .zip(given)
                    .filter(|(_, given)| **given)
                    .map(|(position, _)| *position)
                    .zip(&mut next)
                    .collect();
                // Every other column gets its DEFAULT or, as an AUTOINCREMENT / IDENTITY
                // column, its next value.
                for (position, column) in target.columns.iter().enumerate() {
                    let filled = column.default.is_some() || column.identity.is_some();
                    if filled && !pairs.iter().any(|(p, _)| *p == position) {
                        pairs.push((position, default_of(position)));
                    }
                }
                MergeAction::Insert(pairs)
            }
        });
    }
    Ok((actions, defaults))
}

/// The place of the first value column in a source: after the target's
/// columns and the three that say what a row is.
fn first_value(target: &Table) -> usize {
    target.columns.len() + 3
}

/// The counts a `MERGE` returns: one for each kind of action its clauses name.
fn kinds(clauses: &[MergeClause]) -> [bool; 3] {
    [
        clauses
            .iter()
            .any(|c| matches!(c, MergeClause::Insert { .. })),
        clauses
            .iter()
            .any(|c| matches!(c, MergeClause::Update { .. })),
        clauses.iter().any(|c| matches!(c, MergeClause::Delete)),
    ]
}

/// The columns a statement returns: a `MERGE`'s counts, or those of an
/// `UPDATE` or a `DELETE`.
fn result_columns(merge: &Merge) -> Vec<Column> {
    match merge.statement {
        MergeStatement::Update => return change_columns(true),
        MergeStatement::Delete => return change_columns(false),
        MergeStatement::Merge => {}
    }
    ["inserted", "updated", "deleted"]
        .into_iter()
        .zip(kinds(&merge.clauses))
        .filter(|(_, named)| *named)
        .map(|(what, _)| Column {
            name: format!("number of rows {what}"),
            ty: COUNT,
            nullable: false,
        })
        .collect()
}

/// The row a statement returns.
fn result_row(merge: &Merge, merged: &snowmock_exec::Merged) -> Vec<Value> {
    let count = |n: u64| Value::Number {
        unscaled: i128::from(n),
        scale: 0,
    };
    match merge.statement {
        MergeStatement::Update => vec![count(merged.updated), count(merged.multi_joined)],
        MergeStatement::Delete => vec![count(merged.deleted)],
        MergeStatement::Merge => [merged.inserted, merged.updated, merged.deleted]
            .into_iter()
            .zip(kinds(&merge.clauses))
            .filter(|(_, named)| *named)
            .map(|(n, _)| count(n))
            .collect(),
    }
}

/// The session parameter that makes a target row that several source rows
/// change an error, and its default.
fn nondeterministic_parameter(statement: MergeStatement) -> Option<(&'static str, bool)> {
    match statement {
        MergeStatement::Merge => Some(("ERROR_ON_NONDETERMINISTIC_MERGE", true)),
        MergeStatement::Update => Some(("ERROR_ON_NONDETERMINISTIC_UPDATE", false)),
        // A row is deleted once, however many source rows it joins.
        MergeStatement::Delete => None,
    }
}

/// The columns a DELETE (one) or an UPDATE (two) returns.
fn change_columns(update: bool) -> Vec<Column> {
    let count = |name: &str| Column {
        name: name.to_string(),
        ty: COUNT,
        nullable: false,
    };
    if update {
        vec![
            count("number of rows updated"),
            count("number of multi-joined rows updated"),
        ]
    } else {
        vec![count("number of rows deleted")]
    }
}

impl CatalogExec<'_> {
    /// Refuses a sequence in the condition of a `WHEN` clause: the query has
    /// each condition more than once, and each copy would take values of its
    /// own. A name that is no sequence is a table with a column `NEXTVAL`.
    fn check_conditions(&self, merge: &Merge) -> SfResult<()> {
        let mut names = merge.condition_sequences.iter();
        if names.any(|name| self.sequence(name, None).is_some()) {
            return Err(SfError::not_supported(
                "a sequence in the condition of a WHEN clause of a MERGE",
            ));
        }
        Ok(())
    }

    /// The statement with the columns of `ALL BY NAME` written out, if it has
    /// that: they are those of `target` and of the source.
    pub(crate) fn named<'m>(
        &self,
        merge: &'m Merge,
        (target, input): &(Table, TableInput),
    ) -> SfResult<Cow<'m, Merge>> {
        let Some(by_name) = &merge.by_name else {
            return Ok(Cow::Borrowed(merge));
        };
        let source = self.describe_with(&merge.source, Some(input))?;
        let source: Vec<String> = source.columns.into_iter().map(|c| c.name).collect();
        let target: Vec<String> = target.columns.iter().map(|c| c.name.clone()).collect();
        by_name.with_columns(&target, &source).map(Cow::Owned)
    }

    /// The table a statement changes.
    fn changed_table(&self, merge: &Merge) -> SfResult<(Table, TableInput)> {
        self.check_conditions(merge)?;
        self.check_is_table(&merge.table, merge.statement.name())?;
        self.table_input(&merge.table, merge.statement.name())
    }

    /// The result shape of a `MERGE`, an `UPDATE` or a `DELETE`, after the
    /// checks compiling it does (the table and the named columns exist).
    /// Nothing is written.
    pub(crate) fn describe_merge(&self, merge: &Merge) -> SfResult<Output> {
        let found = self.changed_table(merge)?;
        actions(&found.0, &self.named(merge, &found)?.clauses)?;
        Ok(Output {
            columns: result_columns(merge),
            rows: Vec::new(),
            scan: None,
        })
    }

    /// The source's SQL with one more column for each of `defaults`, columns
    /// of `target` that have a DEFAULT or number their rows. Every joined row
    /// of the source takes a value of a sequence, also one that is not
    /// inserted, as on Snowflake; a row of the target alone takes none.
    pub(crate) fn with_left_out(
        &self,
        sql: String,
        target: &Table,
        defaults: &[usize],
    ) -> SfResult<String> {
        if defaults.is_empty() {
            return Ok(sql);
        }
        let extra = defaults
            .iter()
            .enumerate()
            .map(|(n, &position)| {
                let column = &target.columns[position];
                let value = self.value_without_one(target, column)?;
                Ok(format!(
                    "CASE WHEN \"__SNOWMOCK_SOURCE\" THEN {value} END AS \"__DEFAULT_{n}\""
                ))
            })
            .collect::<SfResult<Vec<_>>>()?;
        Ok(format!(
            "SELECT *, {} FROM ({sql}) AS \"__SOURCE\"",
            extra.join(", ")
        ))
    }

    /// `MERGE`, `UPDATE` and `DELETE`. A statement that changes no row leaves
    /// the version as it is.
    pub(crate) fn run_merge(&self, merge: &Merge) -> SfResult<Output> {
        let action = merge.statement.name();
        let error_on_nondeterministic =
            nondeterministic_parameter(merge.statement).is_some_and(|(name, default)| {
                snowmock_catalog::parameters::effective(self.session_parameters, name)
                    .map_or(default, |v| v.eq_ignore_ascii_case("true"))
            });
        // Another statement can change the table while this one computes its
        // next version from the one it read. Then this one starts again.
        let found = self.changed_table(merge)?;
        let again = |name: &_| self.table_input(name, action);
        let (mut found, _held) = self.hold_table(found, again)?;
        for attempt in 1..=CHANGE_ATTEMPTS {
            let (target, input) = &found;
            let merge = self.named(merge, &found)?;
            let first = first_value(target);
            let (actions, defaults) = actions(target, &merge.clauses)?;
            let bound = self.bound(&merge.source)?;
            let (sql, tables) = self.prepare(&bound, action, Some(input))?;
            let sql = self.with_left_out(sql, target, &defaults)?;
            // The version that the engine reads is the one that must still be
            // current when the next one replaces it.
            let read = partition_paths(input);
            let planning = self.planning(stack_for(&sql, &tables));
            let merged = self.engine.merge_as(
                written_table(input),
                snowmock_exec::Merge {
                    actions,
                    constants: merge.constants.iter().map(|c| first + c).collect(),
                    error_on_nondeterministic,
                },
                &sql,
                tables,
                self.statement_time(),
                planning,
            )?;
            let parts = self.catalog_partitions(merged.partitions.clone());
            let added = Added::all(&parts[parts.len() - merged.of_new_rows..]);
            let replaced = self.write_consuming(target, |name| {
                let last = attempt == CHANGE_ATTEMPTS;
                let replaced = merged.changed() == 0 || {
                    let history = History::Add(Vec::new());
                    self.replace_read(name, Some(&read), (parts, added), last, history)?
                };
                if replaced {
                    self.store.touch_table(name, self.now)?;
                }
                Ok(replaced)
            })?;
            let done = Output {
                columns: result_columns(&merge),
                rows: vec![result_row(&merge, &merged)],
                scan: Some(merged.scan),
            };
            if replaced {
                return Ok(done);
            }
            let now =
                self.read_again(target, &input.name, |name| self.table_input(name, action))?;
            let Some(now) = now else {
                // As when it is found to be gone at once.
                self.consuming(&[], false, || Ok(true))?;
                return Ok(done);
            };
            found = now;
        }
        Err(SfError::internal(format!(
            "{action}: table '{}' kept changing while the statement ran",
            merge.table
        )))
    }
}
