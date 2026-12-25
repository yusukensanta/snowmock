//! `MERGE`, `UPDATE … FROM` and `DELETE … USING`: like `DELETE` and `UPDATE`
//! over one table, the engine reads the table's current version through the
//! statement's source query, here a join with the statement's source, and
//! writes the next one, which replaces it in the catalog.

use snowmock_catalog::{Table, model::does_not_exist};
use snowmock_core::{SfError, SfResult, SfType, Value};
use snowmock_exec::{MergeAction, stack_for};
use snowmock_sql::{Merge, MergeClause, MergeStatement, is_large};

use super::{CHANGE_ATTEMPTS, assigned_positions, change_columns, insert_positions, version_read};
use crate::Column;
use crate::catalog_exec::{CatalogExec, Output};

/// The engine's actions for a statement's clauses over `target`, and the
/// columns of `target` whose DEFAULT or next identity value the source has to compute as well: an
/// `INSERT` gives it to the columns it leaves out. The value columns follow
/// the table's columns and three more, in the order of the clauses; those of
/// the defaults follow them.
///
/// # Errors
/// `000904` for a column the table does not have, `002020` for an `INSERT`
/// with another number of values than columns, `SNOWMOCK-0001` for a column
/// named twice.
fn actions(target: &Table, clauses: &[MergeClause]) -> SfResult<(Vec<MergeAction>, Vec<usize>)> {
    let first = target.columns.len() + 3;
    let values: usize = clauses
        .iter()
        .map(|clause| match clause {
            MergeClause::Update(columns) => columns.len(),
            MergeClause::Delete => 0,
            MergeClause::Insert { given, .. } => given.iter().filter(|g| **g).count(),
        })
        .sum();
    let mut next = first..;
    let mut defaults: Vec<usize> = Vec::new();
    let mut actions = Vec::with_capacity(clauses.len());
    for clause in clauses {
        actions.push(match clause {
            MergeClause::Delete => MergeAction::Delete,
            MergeClause::Update(columns) => MergeAction::Update(
                assigned_positions(target, columns)?
                    .into_iter()
                    .zip(&mut next)
                    .collect(),
            ),
            MergeClause::Insert { columns, given } => {
                let positions = insert_positions(target, columns)?;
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
                if let Some(n) = (0..positions.len()).find(|&n| positions[..n].contains(&positions[n])) {
                    return Err(SfError::not_supported(format!(
                        "MERGE ... INSERT that names column '{}' twice",
                        target.columns[positions[n]].name
                    )));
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
                    if !filled || pairs.iter().any(|(p, _)| *p == position) {
                        continue;
                    }
                    let place = defaults.iter().position(|d| *d == position).unwrap_or_else(|| {
                        defaults.push(position);
                        defaults.len() - 1
                    });
                    pairs.push((position, first + values + place));
                }
                MergeAction::Insert(pairs)
            }
        });
    }
    Ok((actions, defaults))
}

/// The counts a `MERGE` returns: one for each kind of action its clauses name.
fn kinds(clauses: &[MergeClause]) -> [bool; 3] {
    [
        clauses
            .iter()
            .any(|c| matches!(c, MergeClause::Insert { .. })),
        clauses.iter().any(|c| matches!(c, MergeClause::Update(_))),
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
            ty: SfType::INTEGER,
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

    /// A MERGE's result shape, after the checks compiling it does (the table
    /// and the named columns exist). Nothing is written.
    pub(crate) fn describe_merge(&self, merge: &Merge) -> SfResult<Output> {
        let (target, _) = self.table_input(&merge.table, merge.statement.name())?;
        actions(&target, &merge.clauses)?;
        self.check_conditions(merge)?;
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
    fn with_defaults(&self, sql: String, target: &Table, defaults: &[usize]) -> SfResult<String> {
        if defaults.is_empty() {
            return Ok(sql);
        }
        let extra = defaults
            .iter()
            .enumerate()
            .map(|(n, &position)| {
                let column = &target.columns[position];
                let value = match column.default.as_deref() {
                    None => crate::sequences::identity_expr(target, &column.name),
                    Some(default) => {
                        if is_large(default) {
                            self.take_turn();
                        }
                        self.default_expr(target, default)?
                    }
                };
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

    /// `MERGE`. A statement that changes no row leaves the version as it is.
    pub(crate) fn run_merge(&self, merge: &Merge) -> SfResult<Output> {
        self.check_conditions(merge)?;
        let bound = self.bound(&merge.source)?;
        let action = merge.statement.name();
        let error_on_nondeterministic =
            nondeterministic_parameter(merge.statement).is_some_and(|(name, default)| {
                snowmock_catalog::parameters::effective(self.session_parameters, name)
                    .map_or(default, |v| v.eq_ignore_ascii_case("true"))
            });
        // As for DELETE and UPDATE: when another statement changed the table
        // while this one computed its next version, this one starts again.
        for _ in 0..CHANGE_ATTEMPTS {
            let (target, input) = self.table_input(&merge.table, action)?;
            let (actions, defaults) = actions(&target, &merge.clauses)?;
            let (sql, tables) = self.prepare(&bound, action)?;
            let sql = self.with_defaults(sql, &target, &defaults)?;
            let read = version_read(&tables, &input.name, action)?;
            let planning = self.planning(stack_for(&sql, &tables));
            let merged = self.engine.merge_as(
                input.columns,
                snowmock_exec::Merge {
                    actions,
                    error_on_nondeterministic,
                },
                &sql,
                tables,
                self.statement_time(),
                planning,
            )?;
            let [d, s, t] = &input.name;
            let replaced = merged.changed() == 0
                || self
                    .store
                    .replace_partitions(
                        (d, s, t),
                        Some(&read),
                        self.catalog_partitions(merged.partitions.clone()),
                    )
                    .map_err(|e| {
                        if e.code == "002003" {
                            does_not_exist("Table", t)
                        } else {
                            e
                        }
                    })?;
            if replaced {
                let row = result_row(merge, &merged);
                return Ok(Output {
                    columns: result_columns(merge),
                    rows: vec![row],
                    scan: Some(merged.scan),
                });
            }
        }
        Err(SfError::internal(format!(
            "{action}: table '{}' kept changing while the statement ran",
            merge.table
        )))
    }
}
