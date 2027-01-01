//! `MERGE`, `UPDATE` and `DELETE`: a table's next version from the rows of the
//! statement's source query.
//!
//! The source ([`Engine::merge_as`] describes it) has one row for every pair
//! of a target row and a source row that the statement joins, and one
//! for every row of either side that has no partner. Each row names the
//! `WHEN` clause that takes it; an `UPDATE` or a `DELETE` has one. This module decides from them what becomes of
//! each target row: it stays, gets new values or is left out; and which
//! source rows become new rows.
//!
//! A target row that several source rows match is in several joined rows. It
//! is written once, and when two of them would change it in ways that depend
//! on which one is used, the statement fails, as Snowflake's default
//! (`ERROR_ON_NONDETERMINISTIC_MERGE`) has it.

use std::collections::BTreeMap;
use std::sync::Arc;

use arrow::array::{Array, ArrayRef, AsArray, RecordBatch, UInt32Array, new_null_array};
use arrow::compute::{cast, concat_batches, interleave, take};
use arrow::datatypes::{DataType, Int64Type};
use datafusion::common::metadata::FieldMetadata;
use datafusion::common::tree_node::Transformed;
use datafusion::logical_expr::{Expr, ExprSchemable as _, LogicalPlan};
use snowmock_core::{SfError, SfResult};
use snowmock_storage::PartitionInfo;

use crate::session_formats::Storing;
use crate::table::ScanCounter;
use crate::{
    Engine, Plan, Planning, ScanStats, StatementTime, TableInput, Target, assign, context,
    engine_error, file_schema, sized, ungrouped, widths,
};

/// What one `WHEN` clause does with the rows it takes. A pair is a column of
/// the table (its index) and the source column that holds its value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeAction {
    /// The target row gets new values in these columns.
    Update(Vec<(usize, usize)>),
    /// The target row is left out of the next version.
    Delete,
    /// The source row becomes a new row with these columns; the others are NULL.
    Insert(Vec<(usize, usize)>),
}

/// A `MERGE` for the engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Merge {
    /// The `WHEN` clauses, in the order of the statement.
    pub actions: Vec<MergeAction>,
    /// The source columns that are string constants, which a
    /// semi-structured column reads as JSON.
    pub constants: Vec<usize>,
    /// Whether a target row that several source rows would update, or update
    /// and delete, fails the statement. Otherwise the first of them is used.
    pub error_on_nondeterministic: bool,
}

/// What a `MERGE` wrote.
#[derive(Debug, Clone)]
pub struct Merged {
    /// Source rows that became new rows.
    pub inserted: u64,
    /// Target rows that got new values.
    pub updated: u64,
    /// Target rows that were left out.
    pub deleted: u64,
    /// Target rows that got new values and that more than one source row
    /// would have changed; counted in `updated` too.
    pub multi_joined: u64,
    /// Target rows that the source query had: all rows of the table.
    pub target_rows: u64,
    /// The partitions of the table's new version, for the catalog. Empty
    /// when no row changed (the version stays) and when no row is left.
    pub partitions: Vec<PartitionInfo>,
    /// How many of [`Self::partitions`], counted from the last, hold the new
    /// rows and nothing else.
    pub of_new_rows: usize,
    /// Partitions the source query considered and read.
    pub scan: ScanStats,
}

impl Merged {
    /// The rows the statement changed.
    #[must_use]
    pub fn changed(&self) -> u64 {
        self.inserted + self.updated + self.deleted
    }
}

/// Snowflake's error for a target row that several source rows change. It
/// shows the row.
fn duplicate_row(target: &Target, source: &RecordBatch, joined: usize) -> SfError {
    SfError::new(
        "100090",
        "42P18",
        format!(
            "Duplicate row detected during DML action\nRow Values: {}",
            target.row_values(source.columns(), joined)
        ),
    )
}

fn internal(detail: impl std::fmt::Display) -> SfError {
    SfError::internal(format!("merge: {detail}"))
}

fn arrow_error(e: arrow::error::ArrowError) -> SfError {
    internal(e)
}

impl Engine {
    /// Writes a table's next version for a `MERGE`: no partition is edited,
    /// the rows that stay are written again.
    ///
    /// `source_sql` joins the table with the statement's source. It gives the
    /// table's columns in order (as `target` has them); then the number of
    /// the target row, NULL in a row that has none; then a column that this
    /// function doesn't read; then the index in `merge.actions` of the clause
    /// that takes the row, or NULL; and then the value columns that the
    /// actions name. New values are cast to their column's type as an
    /// `INSERT` casts them.
    ///
    /// # Errors
    /// `100090` for a target row that several source rows change, unless the
    /// statement allows that; and as [`Self::insert`] for a value that does
    /// not convert, is too long or is NULL in a NOT NULL column.
    pub fn merge_as(
        &self,
        target: impl Into<Target>,
        merge: Merge,
        source_sql: &str,
        tables: Vec<TableInput>,
        time: impl Into<StatementTime>,
        planning: Planning<impl FnOnce()>,
    ) -> SfResult<Merged> {
        let (sql, time) = (source_sql.to_string(), time.into());
        let (read, storage) = (self.storage.clone(), self.storage.clone());
        let target: Target = target.into();
        let rows: u64 = tables
            .iter()
            .filter(|t| t.name[2] == snowmock_sql::TARGET)
            .flat_map(|t| &t.partitions)
            .map(|p| p.row_count)
            .sum();
        let sources = self.sources();
        let plan = async move {
            let counter = Arc::new(ScanCounter::default());
            let ctx = context(&read, &tables, &counter, &time)?;
            sources.register(&ctx, &time)?;
            let plan = Plan::new(&ctx, &sql, &time, &[]).await;
            let plan = plan.map_err(|error| {
                // A key that `GROUP BY` refuses is the statement's own error.
                if snowmock_sql::has_group_by_error(&sql) {
                    error
                } else {
                    ungrouped::in_written_query(error)
                }
            })?;
            Ok((plan, target, merge, time, counter))
        };
        self.run(
            planning,
            plan,
            move |(plan, target, merge, time, counter)| async move {
                assign::check_types(merge.actions.iter().flat_map(|action| {
                    let (MergeAction::Update(pairs) | MergeAction::Insert(pairs)) = action else {
                        return Vec::new();
                    };
                    pairs
                        .iter()
                        .filter(|(to, from)| {
                            let semi = target
                                .columns
                                .get(*to)
                                .is_some_and(|c| crate::variant::Kind::of_sf(c.ty).is_some());
                            !(semi && merge.constants.contains(from))
                        })
                        .filter_map(|&(to, from)| {
                            Some((
                                target.columns.get(to)?,
                                plan.schema.fields().get(from)?.as_ref(),
                            ))
                        })
                        .collect()
                }))?;
                let (schema, batches) = plan.collect().await?;
                let source = concat_batches(&schema, &batches).map_err(arrow_error)?;
                let storing = Storing::new(&time).map_err(|e| engine_error(&e))?;
                let (mut merged, batch) = merged(&target, &merge, &source, &storing)?;
                // A row that the source left out would be lost without a word.
                if merged.target_rows != rows {
                    return Err(internal(format!(
                        "the source has {} of the table's {rows} rows",
                        merged.target_rows
                    )));
                }
                if let Some(batch) = batch {
                    // The new rows come last. They get partitions of their own,
                    // which the log of a stream takes (ADR 0020).
                    let new = usize::try_from(merged.inserted).unwrap_or(usize::MAX);
                    let old = batch.num_rows().saturating_sub(new);
                    let new = batch.slice(old, batch.num_rows() - old);
                    let form = &crate::wide_files::Form;
                    merged.partitions = storage.write_as(&batch.slice(0, old), form).await?;
                    let added = storage.write_as(&new, form).await?;
                    merged.of_new_rows = added.len();
                    merged.partitions.extend(added);
                }
                merged.scan = counter.stats();
                Ok(merged)
            },
        )
    }
}

/// Where a row of the next version comes from.
enum Origin {
    /// A target row as it is: the joined row that holds it.
    Kept(usize),
    /// A row that a clause wrote: the clause, the joined row, and the row's
    /// place among the rows of that clause.
    Written(usize, usize, usize),
}

/// What the joined rows seen so far make of one target row: the joined row
/// that decides, the clause that takes it, if one does, and whether a clause
/// takes more than one of the target row's joined rows.
type Fate = (usize, Option<usize>, bool);

/// What becomes of each target row, by its number, and the joined rows that
/// become new rows, each with its clause.
type Fates = (BTreeMap<i64, Fate>, Vec<(usize, usize)>);

/// Reads the joined rows: see [`Fates`].
fn fates(
    merge: &Merge,
    row_numbers: &arrow::array::PrimitiveArray<Int64Type>,
    clauses: &arrow::array::PrimitiveArray<Int64Type>,
    duplicate: impl Fn(usize) -> SfError,
) -> SfResult<Fates> {
    let mut targets: BTreeMap<i64, Fate> = BTreeMap::new();
    let mut inserts = Vec::new();
    for joined in 0..row_numbers.len() {
        let clause = clauses
            .is_valid(joined)
            .then(|| usize::try_from(clauses.value(joined)).ok())
            .flatten();
        let action = match clause {
            Some(n) => Some(
                merge
                    .actions
                    .get(n)
                    .ok_or_else(|| internal("no such clause"))?,
            ),
            None => None,
        };
        if row_numbers.is_null(joined) {
            if let (Some(n), Some(MergeAction::Insert(_))) = (clause, action) {
                inserts.push((n, joined));
            }
            continue;
        }
        if matches!(action, Some(MergeAction::Insert(_))) {
            return Err(internal("an INSERT for a row that is matched"));
        }
        let fate = targets
            .entry(row_numbers.value(joined))
            .or_insert((joined, None, false));
        let before = fate.1.and_then(|n| merge.actions.get(n));
        match (before, action) {
            (None, Some(_)) => *fate = (joined, clause, false),
            // Deleted by several source rows is deleted once.
            (Some(before), Some(action))
                if merge.error_on_nondeterministic
                    && !matches!((before, action), (MergeAction::Delete, MergeAction::Delete)) =>
            {
                return Err(duplicate(joined));
            }
            // The first one is used.
            (Some(_), Some(_)) => fate.2 = true,
            // No clause takes this joined row.
            (_, None) => {}
        }
    }
    Ok((targets, inserts))
}

/// The rows of a table's next version after `merge`, from the source
/// [`Engine::merge_as`] describes, and the counts. No batch when no row
/// changed: the version stays as it is.
fn merged(
    target: &Target,
    merge: &Merge,
    source: &RecordBatch,
    storing: &Storing,
) -> SfResult<(Merged, Option<RecordBatch>)> {
    let width = target.columns.len();
    if source.num_columns() < width + 3 {
        return Err(internal("the source is not shaped like the table"));
    }
    let int = |column: usize| {
        cast(source.column(column), &DataType::Int64)
            .map(|c| c.as_primitive::<Int64Type>().clone())
            .map_err(arrow_error)
    };
    let (targets, inserts) = fates(merge, &int(width)?, &int(width + 2)?, |joined| {
        duplicate_row(target, source, joined)
    })?;
    let mut counts = Merged {
        inserted: u64::try_from(inserts.len()).unwrap_or(u64::MAX),
        updated: 0,
        deleted: 0,
        multi_joined: 0,
        target_rows: u64::try_from(targets.len()).unwrap_or(u64::MAX),
        partitions: Vec::new(),
        of_new_rows: 0,
        scan: ScanStats::default(),
    };
    // The rows of the next version, and for each clause the joined rows it writes.
    let mut rows = Vec::with_capacity(targets.len() + inserts.len());
    let mut written: Vec<Vec<usize>> = vec![Vec::new(); merge.actions.len()];
    let changes = targets
        .into_values()
        .map(|(joined, clause, several)| (clause, joined, several))
        .chain(
            inserts
                .into_iter()
                .map(|(clause, joined)| (Some(clause), joined, false)),
        );
    for (clause, joined, several) in changes {
        match clause.and_then(|n| merge.actions.get(n).map(|action| (n, action))) {
            None => rows.push(Origin::Kept(joined)),
            Some((_, MergeAction::Delete)) => counts.deleted += 1,
            Some((n, action)) => {
                let update = matches!(action, MergeAction::Update(_));
                counts.updated += u64::from(update);
                counts.multi_joined += u64::from(update && several);
                rows.push(Origin::Written(n, joined, written[n].len()));
                written[n].push(joined);
            }
        }
    }
    if counts.changed() == 0 {
        return Ok((counts, None));
    }
    let batch = next_version(target, merge, source, storing, &rows, &written)?;
    Ok((counts, Some(batch)))
}

/// The batch of `rows`: each column is put together from the target's old
/// values, the clauses' new ones and NULL.
fn next_version(
    target: &Target,
    merge: &Merge,
    source: &RecordBatch,
    storing: &Storing,
    rows: &[Origin],
    written: &[Vec<usize>],
) -> SfResult<RecordBatch> {
    let schema = file_schema(&target.columns)?;
    let index = |row: usize| u32::try_from(row).map_err(|_| internal("too many rows"));
    let written: Vec<UInt32Array> = written
        .iter()
        .map(|joined| joined.iter().map(|&row| index(row)).collect())
        .collect::<SfResult<_>>()?;
    let mut columns: Vec<ArrayRef> = Vec::with_capacity(target.columns.len());
    for (i, field) in schema.fields().iter().enumerate() {
        let old = source.column(i);
        let old = if old.data_type() == field.data_type() {
            Arc::clone(old)
        } else {
            cast(old, field.data_type()).map_err(arrow_error)?
        };
        // Array 0 is the old values and array 1 is one NULL. Then each clause
        // that writes the column has one, with a value per row it writes.
        let mut arrays = vec![old, new_null_array(field.data_type(), 1)];
        let mut of_clause = vec![None; merge.actions.len()];
        for (n, action) in merge.actions.iter().enumerate() {
            let (MergeAction::Update(pairs) | MergeAction::Insert(pairs)) = action else {
                continue;
            };
            // A later value for the same column wins over an earlier one.
            let Some(&(_, from)) = pairs.iter().rev().find(|(column, _)| *column == i) else {
                continue;
            };
            let values = source
                .columns()
                .get(from)
                .ok_or_else(|| internal("no such value column"))?;
            // Only the values of the rows the clause writes are converted.
            let values = take(values, &written[n], None).map_err(arrow_error)?;
            of_clause[n] = Some(arrays.len());
            let constant = merge.constants.contains(&from);
            let values = (source.schema_ref().field(from), &values);
            arrays.push(target.stored(i, field.data_type(), values, constant, storing)?);
        }
        let from: Vec<(usize, usize)> = rows
            .iter()
            .map(|row| match *row {
                Origin::Kept(joined) => (0, joined),
                Origin::Written(n, joined, place) => match (of_clause[n], &merge.actions[n]) {
                    (Some(array), _) => (array, place),
                    (None, MergeAction::Update(_)) => (0, joined),
                    (None, _) => (1, 0),
                },
            })
            .collect();
        let arrays: Vec<&dyn Array> = arrays.iter().map(AsRef::as_ref).collect();
        columns.push(interleave(&arrays, &from).map_err(arrow_error)?);
    }
    target.check_not_null(&columns)?;
    RecordBatch::try_new(schema, columns).map_err(|e| internal(format!("batch: {e}")))
}

/// The source of a `MERGE` with the length of each value on the `CASE` that
/// holds it, which otherwise loses it: a column takes a value that `LOWER` made
/// longer only if its type fits (#1435).
pub(crate) fn keep_lengths(plan: LogicalPlan) -> datafusion::error::Result<LogicalPlan> {
    let plan = plan.transform_up_with_subqueries(|node| {
        let LogicalPlan::Projection(projection) = &node else {
            return Ok(Transformed::no(node));
        };
        let schema = projection.input.schema();
        let changed = node.clone().map_expressions(|expr| {
            let Expr::Alias(alias) = &expr else {
                return Ok(Transformed::no(expr));
            };
            // The `CASE` may be tagged with its width.
            let case = match alias.expr.as_ref() {
                Expr::ScalarFunction(f) if f.func.name() == widths::TAG => f.args.first(),
                other => Some(other),
            };
            let Some(Expr::Case(case)) = case else {
                return Ok(Transformed::no(expr));
            };
            let ([(_, value)], None) = (case.when_then_expr.as_slice(), &case.else_expr) else {
                return Ok(Transformed::no(expr));
            };
            if !alias.name.starts_with(snowmock_sql::MERGE_VALUE) {
                return Ok(Transformed::no(expr));
            }
            let (_, field) = value.to_field(schema)?;
            let Some(length) = field.metadata().get(sized::LENGTH) else {
                return Ok(Transformed::no(expr));
            };
            let entry = (sized::LENGTH.to_string(), length.clone());
            let metadata = FieldMetadata::from(BTreeMap::from([entry]));
            Ok(Transformed::yes(Expr::Alias(
                alias.clone().with_metadata(Some(metadata)),
            )))
        })?;
        changed.map_data(LogicalPlan::recompute_schema)
    })?;
    if !plan.transformed {
        return Ok(plan.data);
    }
    // What reads those columns takes their fields anew.
    plan.data
        .transform_up_with_subqueries(|node| node.recompute_schema().map(Transformed::yes))
        .map(|t| t.data)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use arrow::array::{BooleanArray, Int64Array, StringArray};
    use arrow::datatypes::{Field, Schema};
    use snowmock_core::SfType;

    use crate::ColumnSpec;

    fn target() -> Target {
        let column = |id, name: &str, ty, nullable| ColumnSpec {
            id,
            name: name.to_string(),
            ty,
            nullable,
            fill: None,
        };
        vec![
            column(1, "ID", SfType::INTEGER, false),
            column(2, "V", SfType::Varchar { length: 3 }, true),
        ]
        .into()
    }

    /// Joined rows: the target's `id` and `v`, the target row's number, the
    /// clause, and the source's `id` and `v` as the value columns 5 and 6.
    type Joined = (
        Option<i64>,
        Option<&'static str>,
        Option<i64>,
        Option<i64>,
        Option<i64>,
        Option<&'static str>,
    );

    fn joined(rows: &[Joined]) -> RecordBatch {
        let ints = |f: fn(&Joined) -> Option<i64>| -> ArrayRef {
            Arc::new(rows.iter().map(f).collect::<Int64Array>())
        };
        let texts = |f: fn(&Joined) -> Option<&'static str>| -> ArrayRef {
            Arc::new(rows.iter().map(f).collect::<StringArray>())
        };
        let columns: Vec<ArrayRef> = vec![
            ints(|r| r.0),
            texts(|r| r.1),
            ints(|r| r.2),
            Arc::new(
                rows.iter()
                    .map(|r| r.4.map(|_| true))
                    .collect::<BooleanArray>(),
            ),
            ints(|r| r.3),
            ints(|r| r.4),
            texts(|r| r.5),
        ];
        let fields: Vec<Field> = columns
            .iter()
            .enumerate()
            .map(|(n, c)| Field::new(format!("c{n}"), c.data_type().clone(), true))
            .collect();
        RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).unwrap()
    }

    fn upsert(error_on_nondeterministic: bool) -> Merge {
        Merge {
            actions: vec![
                MergeAction::Delete,
                MergeAction::Update(vec![(1, 6)]),
                MergeAction::Insert(vec![(0, 5), (1, 6)]),
            ],
            constants: Vec::new(),
            error_on_nondeterministic,
        }
    }

    fn run(merge: &Merge, rows: &[Joined]) -> SfResult<((u64, u64, u64), Vec<String>)> {
        let (counts, batch) = merged(
            &target(),
            merge,
            &joined(rows),
            &Storing::new(&StatementTime::from(snowmock_core::Timestamp::from_micros(
                0,
            )))
            .unwrap(),
        )?;
        let rows = batch.map_or_else(Vec::new, |batch| {
            let ids = cast(batch.column(0), &DataType::Int64).unwrap();
            let ids = ids.as_primitive::<Int64Type>();
            let texts = batch.column(1).as_string::<i32>();
            (0..batch.num_rows())
                .map(|i| {
                    let text = if texts.is_null(i) {
                        "NULL"
                    } else {
                        texts.value(i)
                    };
                    format!("{}|{text}", ids.value(i))
                })
                .collect()
        });
        Ok(((counts.inserted, counts.updated, counts.deleted), rows))
    }

    #[test]
    fn each_target_row_is_kept_changed_or_left_out_and_new_rows_follow() {
        let (counts, rows) = run(
            &upsert(true),
            &[
                // In the order a join gives them, not the table's.
                (Some(3), Some("c"), Some(3), Some(1), Some(3), Some("C")),
                (None, None, None, Some(2), Some(9), Some("new")),
                (Some(1), Some("a"), Some(1), None, None, None),
                (Some(2), Some("b"), Some(2), Some(0), Some(2), Some("B")),
                // A source row that no clause takes.
                (None, None, None, None, Some(8), Some("no")),
                // A matched row that no clause takes stays.
                (Some(4), Some("d"), Some(4), None, Some(4), Some("D")),
            ],
        )
        .unwrap();
        assert_eq!(counts, (1, 1, 1));
        assert_eq!(rows, ["1|a", "3|C", "4|d", "9|new"]);
    }

    #[test]
    fn nothing_to_do_writes_nothing() {
        let (counts, rows) = run(
            &upsert(true),
            &[
                (Some(1), Some("a"), Some(1), None, None, None),
                (None, None, None, None, Some(8), Some("no")),
            ],
        )
        .unwrap();
        assert_eq!(counts, (0, 0, 0));
        assert_eq!(rows, Vec::<String>::new());
    }

    #[test]
    fn a_target_row_that_several_source_rows_change_is_an_error() {
        let twice = |first, second| {
            [
                (Some(1), Some("a"), Some(1), first, Some(1), Some("X")),
                (Some(1), Some("a"), Some(1), second, Some(1), Some("Y")),
                (Some(2), Some("b"), Some(2), None, None, None),
            ]
        };
        for (first, second) in [(1, 1), (1, 0), (0, 1)] {
            let rows = twice(Some(first), Some(second));
            let err = run(&upsert(true), &rows).unwrap_err();
            assert_eq!(
                (err.code.as_str(), err.sqlstate.as_str()),
                ("100090", "42P18")
            );
            // Allowed: the first of them is used.
            let multi = merged(
                &target(),
                &upsert(false),
                &joined(&rows),
                &Storing::new(&StatementTime::from(snowmock_core::Timestamp::from_micros(
                    0,
                )))
                .unwrap(),
            )
            .unwrap()
            .0
            .multi_joined;
            assert_eq!(multi, u64::from(first == 1));
            let (counts, rows) = run(&upsert(false), &rows).unwrap();
            let expected: &[&str] = if first == 0 {
                &["2|b"]
            } else {
                &["1|X", "2|b"]
            };
            assert_eq!(rows, expected);
            assert_eq!(counts, (0, u64::from(first == 1), u64::from(first == 0)));
        }
        // Deleted twice is deleted once, and a second source row that no
        // clause takes changes nothing: the row is written once.
        let (counts, rows) = run(&upsert(true), &twice(Some(0), Some(0))).unwrap();
        assert_eq!((counts, rows), ((0, 0, 1), vec!["2|b".to_string()]));
        for rows in [twice(Some(1), None), twice(None, Some(1))] {
            let changed = if rows[0].3.is_some() { "1|X" } else { "1|Y" };
            let (counts, rows) = run(&upsert(true), &rows).unwrap();
            assert_eq!(
                (counts, rows),
                ((0, 1, 0), vec![changed.to_string(), "2|b".to_string()])
            );
        }
        // Source rows without a target row are all inserted.
        let (counts, rows) = run(
            &upsert(true),
            &[
                (None, None, None, Some(2), Some(3), Some("P")),
                (None, None, None, Some(2), Some(3), Some("Q")),
            ],
        )
        .unwrap();
        assert_eq!(
            (counts, rows),
            ((2, 0, 0), vec!["3|P".to_string(), "3|Q".to_string()])
        );
    }

    #[test]
    fn new_values_are_converted_and_checked_like_an_insert_s() {
        // Only the rows a clause writes are converted: the long value of the
        // row that stays is never looked at.
        let (_, rows) = run(
            &upsert(true),
            &[
                (Some(1), Some("a"), Some(1), None, Some(1), Some("too long")),
                (Some(2), Some("b"), Some(2), Some(1), Some(2), Some("ok")),
            ],
        )
        .unwrap();
        assert_eq!(rows, ["1|a", "2|ok"]);
        let code = |rows: &[Joined]| run(&upsert(true), rows).unwrap_err().code;
        assert_eq!(
            code(&[(Some(1), Some("a"), Some(1), Some(1), Some(1), Some("long"))]),
            "100078"
        );
        // An INSERT without the NOT NULL column.
        let merge = Merge {
            actions: vec![MergeAction::Insert(vec![(1, 6)])],
            constants: Vec::new(),
            error_on_nondeterministic: true,
        };
        let err = run(&merge, &[(None, None, None, Some(0), Some(1), Some("x"))]).unwrap_err();
        assert_eq!(err.code, "100072");
    }
}
