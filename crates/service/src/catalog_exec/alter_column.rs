//! `ALTER TABLE … ALTER | MODIFY` of columns: what Snowflake lets change, with
//! its errors and messages (recorded 2026-12-26).

use std::collections::BTreeSet;

use snowmock_catalog::{ColumnDef, PartitionMeta, Table};
use snowmock_core::{SfError, SfResult, SfType};
use snowmock_sql::{ColumnAction, ColumnAlter, ObjName};

/// Makes the changes, and returns the status for a statement in which one had
/// nothing to do: that of the last such change (recorded 2026-12-28).
pub(super) fn alter_columns(
    table: &mut Table,
    partitions: &[PartitionMeta],
    changes: Vec<ColumnAlter>,
    sequence_default: &dyn Fn(&ObjName) -> Option<String>,
) -> SfResult<Option<String>> {
    let mut named = BTreeSet::new();
    let mut idle = Vec::new();
    for change in changes {
        let ColumnAlter { column, at, action } = change;
        let Some(found) = table.columns.iter_mut().find(|c| c.name == column) else {
            let (line, position) = at;
            return Err(SfError::new(
                "000904",
                "42000",
                format!(
                    "SQL compilation error: error line {line} at position {position}\ninvalid identifier '{column}'"
                ),
            ));
        };
        // Comments replace each other. Two changes of the nullability, the
        // default or the type of a column give answers on Snowflake that
        // follow no rule that was recorded (#1195).
        let property = match action {
            ColumnAction::Comment(_) => None,
            ColumnAction::SetNotNull | ColumnAction::DropNotNull => Some(0),
            ColumnAction::DropDefault | ColumnAction::SetDefault { .. } => Some(1),
            ColumnAction::SetType { .. } => Some(2),
        };
        if property.is_some_and(|p| !named.insert((column.clone(), p))) {
            return Err(SfError::not_supported(
                "ALTER TABLE with two changes of one property of a column",
            ));
        }
        match action {
            ColumnAction::Comment(comment) => found.comment = comment,
            ColumnAction::SetNotNull if !found.nullable => idle.push(format!(
                "Not null constraint already exists for column '{column}'"
            )),
            ColumnAction::SetNotNull => {
                if has_null(found, partitions) {
                    return Err(SfError::new(
                        "001471",
                        "42601",
                        format!(
                            "SQL compilation error:\nColumn '{column}' contains null values. Not null constraint cannot be added.\n"
                        ),
                    ));
                }
                found.nullable = false;
            }
            ColumnAction::DropNotNull if found.nullable => idle.push(format!(
                "Not null constraint does not exist for column '{column}'"
            )),
            ColumnAction::DropNotNull => found.nullable = true,
            // Also without one, and when the rows are gone since. A rollback
            // can bring back rows from before a column that was added to an
            // empty table.
            ColumnAction::DropDefault
                if found.added_to_rows
                    || partitions
                        .iter()
                        .any(|p| p.row_count > 0 && stats(found, p).is_none()) =>
            {
                return Err(SfError::new(
                    "001484",
                    "42601",
                    format!(
                        "Dropping default value is not allowed for column '{column}' because the column was added after table was created."
                    ),
                ));
            }
            ColumnAction::DropDefault if found.identity.is_some() => found.identity = None,
            ColumnAction::DropDefault => {
                if found.default.take().is_none() {
                    idle.push(format!(
                        "Default constraint does not exist for column '{column}'"
                    ));
                }
            }
            // Only a column that reads a sequence gets another default, and only
            // another sequence that is there (recorded 2026-12-30).
            ColumnAction::SetDefault { sequence } => {
                let new = found
                    .default
                    .as_deref()
                    .filter(|d| reads_sequence(d))
                    .and_then(|_| sequence_default(sequence.as_ref()?));
                let Some(new) = new else {
                    return Err(SfError::new(
                        "000002",
                        "0A000",
                        "Unsupported feature 'Alter Column Set Default'.",
                    ));
                };
                found.default = Some(new);
            }
            ColumnAction::SetType { ty, declared } => {
                if ty != found.ty {
                    check_type(found, ty, partitions)?;
                    found.ty = ty;
                    found.declared = Some(declared);
                }
            }
        }
    }
    Ok(idle.pop())
}

fn reads_sequence(default: &str) -> bool {
    snowmock_catalog::sequence::default_sequence(default).is_some()
}

/// The statistics of `column` in `partition`, matched as a scan does.
fn stats<'p>(
    column: &ColumnDef,
    partition: &'p PartitionMeta,
) -> Option<&'p snowmock_catalog::ColumnStats> {
    let by_id = partition.columns.iter().any(|c| c.id != 0);
    partition.columns.iter().find(|c| {
        if by_id {
            c.id == column.id
        } else {
            c.name == column.name
        }
    })
}

fn has_null(column: &ColumnDef, partitions: &[PartitionMeta]) -> bool {
    partitions
        .iter()
        .filter(|p| p.row_count > 0)
        .any(|p| match stats(column, p) {
            Some(stats) => stats.null_count > 0,
            // Written before the column: its default, if it had one.
            // Only a constant is known not to be NULL.
            None => !column.default.as_deref().is_some_and(is_constant),
        })
}

/// Whether a default is digits, with a sign and a point at most, and no more
/// decimals than a column of `ty` keeps: one that is rounded could need a
/// digit more before the point.
fn is_number(default: &str, ty: SfType) -> bool {
    let SfType::Number { scale, .. } = ty else {
        return false;
    };
    let digits = default.strip_prefix('-').unwrap_or(default);
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    !whole.is_empty()
        && fraction.len() <= usize::from(scale)
        && whole
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
}

/// Whether a default is a number, a text or a boolean as written.
fn is_constant(default: &str) -> bool {
    let number = default.strip_prefix('-').unwrap_or(default);
    let quoted = default.len() > 1
        && default.starts_with('\'')
        && default.ends_with('\'')
        && !default[1..default.len() - 1]
            .replace("''", "")
            .contains('\'');
    quoted
        || default.eq_ignore_ascii_case("TRUE")
        || default.eq_ignore_ascii_case("FALSE")
        || (number.starts_with(|c: char| c.is_ascii_digit()) && number.parse::<f64>().is_ok())
}

/// Snowflake changes the length of a text and the precision of a number, and
/// no other part of a type.
fn check_type(column: &ColumnDef, to: SfType, partitions: &[PartitionMeta]) -> SfResult<()> {
    let from = column.ty;
    let refused = |code: &str, why: String| {
        Err(SfError::new(
            code,
            "22000",
            format!(
                "SQL compilation error: cannot change column {} from type {from} to {to}{why}\n",
                column.name
            ),
        ))
    };
    match (from, to) {
        (SfType::Varchar { length: old }, SfType::Varchar { length: new }) if new < old => refused(
            "040050",
            " because reducing the byte-length of a varchar is not supported.".into(),
        ),
        (SfType::Varchar { .. }, SfType::Varchar { .. }) => Ok(()),
        (SfType::Number { scale: old, .. }, SfType::Number { scale: new, .. }) if old != new => {
            refused(
                "040052",
                " because changing the scale of a number is not supported.".into(),
            )
        }
        (
            SfType::Number { precision: old, .. },
            SfType::Number {
                precision: new,
                scale,
            },
        ) => {
            let digits = usize::from(new.saturating_sub(scale));
            if new < old && !all_fit(column, digits, partitions)? {
                return refused(
                    "040051",
                    format!(
                        " because some existing values cannot be represented using precision {new} instead of precision {old}."
                    ),
                );
            }
            Ok(())
        }
        // Also another scale of a time or length of a binary (recorded
        // 2026-12-30).
        _ => refused("002108", String::new()),
    }
}

/// Whether every number of `column` has at most `digits` before the point, by
/// the smallest and largest of each partition.
fn all_fit(column: &ColumnDef, digits: usize, partitions: &[PartitionMeta]) -> SfResult<bool> {
    let fits = |value: &str| {
        let whole = value.trim_start_matches('-');
        let whole = whole.split('.').next().unwrap_or_default();
        whole.trim_start_matches('0').len() <= digits
    };
    for partition in partitions.iter().filter(|p| p.row_count > 0) {
        let Some(stats) = stats(column, partition) else {
            // Rows from before the column hold its default.
            match column.default.as_deref() {
                None => {}
                Some(number) if is_number(number, column.ty) => {
                    if !fits(number) {
                        return Ok(false);
                    }
                }
                Some(_) => {
                    return Err(SfError::not_supported(
                        "ALTER COLUMN to a lower precision of a column added with a default",
                    ));
                }
            }
            continue;
        };
        if ![&stats.min, &stats.max]
            .into_iter()
            .flatten()
            .all(|v| fits(v))
        {
            return Ok(false);
        }
    }
    Ok(true)
}
