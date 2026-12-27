//! The precision of what counts and places: Snowflake types the ranking
//! functions and `LENGTH` as `NUMBER(18,0)`, `CHARINDEX` as
//! `NUMBER(9,0)` and `ASCII` as `NUMBER(4,0)` (recorded 2026-12-26, #724),
//! where the engine's integers are `NUMBER(38,0)`.
//!
//! Only the type that is reported changes, and with it that of a column that a
//! `CREATE TABLE … AS` makes: the result columns that are such a call, also
//! through subqueries, `WITH`, `MIN`, `MAX` and set operations, get the
//! precision in their field's metadata ([`crate::sized::with_length`]).
//! Arithmetic over them keeps the engine's type.

use std::collections::BTreeMap;

use datafusion::common::Column;
use datafusion::common::metadata::FieldMetadata;
use datafusion::error::Result;
use datafusion::logical_expr::{Distinct, Expr, LogicalPlan, Projection};

use crate::{sized, stored_paths};

/// Result-field metadata key holding the precision of a whole number.
pub(crate) const PRECISION: &str = "snowmock.precision";

/// `plan` with, on each result column that has one, its precision, or the note
/// that it is a path into a stored column ([`crate::stored_paths`]).
pub(crate) fn declare(plan: LogicalPlan) -> Result<LogicalPlan> {
    let fields = plan.schema().fields();
    let found: Vec<Option<(&str, String)>> = fields
        .iter()
        .enumerate()
        .map(|(at, field)| {
            if field.data_type().is_integer() {
                of_column(&plan, at).map(|precision| (PRECISION, precision.to_string()))
            } else {
                stored_paths::is_cast(&plan, at)
                    .then(|| (sized::STORED_PATH, sized::STORED_PATH.to_string()))
            }
        })
        .collect();
    if found.iter().all(Option::is_none) {
        return Ok(plan);
    }
    let exprs = plan
        .schema()
        .columns()
        .into_iter()
        .zip(found)
        .map(|(column, note)| {
            let Some((key, value)) = note else {
                return Expr::Column(column);
            };
            let Column { relation, name, .. } = column.clone();
            let metadata: FieldMetadata = BTreeMap::from([(key.to_string(), value)]).into();
            Expr::Column(column).alias_qualified_with_metadata(relation, name, Some(metadata))
        })
        .collect();
    Projection::try_new(exprs, plan.into()).map(LogicalPlan::Projection)
}

/// The precision of the column at `at` of `plan`, if a call gives it one.
fn of_column(plan: &LogicalPlan, at: usize) -> Option<u8> {
    match plan {
        LogicalPlan::Projection(p) => of(p.expr.get(at)?, &p.input),
        LogicalPlan::SubqueryAlias(a) => of_column(&a.input, at),
        LogicalPlan::Filter(f) => of_column(&f.input, at),
        LogicalPlan::Sort(s) => of_column(&s.input, at),
        LogicalPlan::Limit(l) => of_column(&l.input, at),
        LogicalPlan::Distinct(Distinct::All(input)) => of_column(input, at),
        LogicalPlan::Aggregate(a) => {
            // The keys come first, then the calls.
            let keys = a.schema.fields().len() - a.aggr_expr.len();
            let listed = !matches!(a.group_expr.first(), Some(Expr::GroupingSet(_)));
            match at.checked_sub(keys) {
                Some(call) => of(a.aggr_expr.get(call)?, &a.input),
                None if listed => of(a.group_expr.get(at)?, &a.input),
                None => None,
            }
        }
        LogicalPlan::Window(w) => {
            let inputs = w.input.schema().fields().len();
            if at < inputs {
                of_column(&w.input, at)
            } else {
                of(w.window_expr.get(at - inputs)?, &w.input)
            }
        }
        LogicalPlan::Union(u) => u
            .inputs
            .iter()
            .map(|input| of_column(input, at))
            .try_fold(0, |widest, one| Some(widest.max(one?))),
        LogicalPlan::Join(j) => {
            let left = j.left.schema().fields().len();
            if at < left {
                of_column(&j.left, at)
            } else {
                of_column(&j.right, at - left)
            }
        }
        _ => None,
    }
}

/// The precision of `expr`, which reads the columns of `input`.
pub(crate) fn of(expr: &Expr, input: &LogicalPlan) -> Option<u8> {
    let counted = |name: &str| {
        matches!(
            name,
            "approx_distinct" | "grouping" | "row_number" | "rank" | "dense_rank" | "ntile"
        )
        .then_some(18)
    };
    match expr {
        Expr::Alias(alias) => of(&alias.expr, input),
        Expr::Column(column) => of_column(input, input.schema().maybe_index_of_column(column)?),
        Expr::ScalarFunction(f) => match f.func.name() {
            "character_length" | "octet_length" | "regexp_count" => Some(18),
            "bit_length" => Some(19),
            "strpos" | "position" => Some(9),
            "ascii" => Some(4),
            _ => None,
        },
        Expr::AggregateFunction(f) => match f.func.name() {
            "min" | "max" => of(f.params.args.first()?, input),
            name => counted(name),
        },
        Expr::WindowFunction(w) => counted(w.fun.name()),
        Expr::ScalarSubquery(s) => of_column(&s.subquery, 0),
        _ => None,
    }
}
