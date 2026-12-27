//! A `FLOAT` column of a set operation that has decimals too, as Snowflake
//! types it (#934).
//!
//! The engine gives such a column a decimal, and the query around it is planned
//! for that while the statement is read, so a later cast of the branches is too
//! late. Such a statement is planned again with each column of each branch in a
//! function, [`SetCell`] (`snowmock_sql::mark_set_branches`). It is its
//! argument until [`learn`] has found that the column mixes the two, and from
//! then on a `FLOAT`. What can't be marked keeps the checked cast of
//! [`crate::set_numbers`].

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{ScalarValue, internal_err};
use datafusion::error::Result;
use datafusion::execution::FunctionRegistry;
use datafusion::logical_expr::expr::Cast;
use datafusion::logical_expr::{
    ColumnarValue, Distinct, Expr, LogicalPlan, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF,
    ScalarUDFImpl, Signature, Volatility,
};
use datafusion::prelude::SessionContext;
use snowmock_sql::SET_CELL;

use crate::ltz::{input_schema, map_named};
use crate::typing::TypeOf as _;

/// The function to register in every engine session.
pub(crate) fn function() -> ScalarUDF {
    ScalarUDF::from(SetCell {
        floats: Arc::default(),
        signature: Signature::any(2, Volatility::Immutable),
    })
}

#[derive(Debug)]
struct SetCell {
    /// The numbers of the columns that are `FLOAT`s.
    floats: Arc<Mutex<HashSet<i64>>>,
    signature: Signature,
}

impl PartialEq for SetCell {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.floats, &other.floats)
    }
}

impl Eq for SetCell {}

impl std::hash::Hash for SetCell {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        SET_CELL.hash(state);
    }
}

impl SetCell {
    fn floats(&self) -> Result<std::sync::MutexGuard<'_, HashSet<i64>>> {
        let Ok(floats) = self.floats.lock() else {
            return internal_err!("the columns of a set operation are poisoned");
        };
        Ok(floats)
    }
}

impl ScalarUDFImpl for SetCell {
    fn name(&self) -> &'static str {
        SET_CELL
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let number = args.scalar_arguments.get(1).copied().flatten();
        let (Some(input), Some(ScalarValue::Int64(Some(number)))) =
            (args.arg_fields.first(), number)
        else {
            return internal_err!("{SET_CELL} takes a column and a number");
        };
        Ok(if self.floats()?.contains(number) {
            Arc::new(Field::new(SET_CELL, DataType::Float64, input.is_nullable()))
        } else {
            Arc::new(input.as_ref().clone().with_name(SET_CELL))
        })
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let Some(value) = args.args.first() else {
            return internal_err!("{SET_CELL} takes a column and a number");
        };
        if value.data_type() == *args.return_field.data_type() {
            return Ok(value.clone());
        }
        value.cast_to(args.return_field.data_type(), None)
    }
}

/// `plan`, as planned with marks, without them: what comes after works on the
/// columns themselves. A marked column that became a `FLOAT` is cast to one.
pub(crate) fn strip(plan: LogicalPlan) -> Result<LogicalPlan> {
    plan.transform_up_with_subqueries(|node| {
        let schema = input_schema(&node)?;
        map_named(node, |e| {
            e.transform_up(|e| {
                let Some((value, _)) = marked(&e) else {
                    return Ok(Transformed::no(e));
                };
                if matches!(e, Expr::Alias(_)) {
                    return Ok(Transformed::no(e));
                }
                let (ty, to) = (value.type_of(&schema)?, e.type_of(&schema)?);
                Ok(Transformed::yes(if ty == to {
                    value.clone()
                } else {
                    Expr::Cast(Cast::new(Box::new(value.clone()), to))
                }))
            })
        })
    })
    .map(|t| t.data)
}

/// The value and the number of `expr`, if it is a marked column.
pub(crate) fn marked(expr: &Expr) -> Option<(&Expr, i64)> {
    match expr {
        Expr::Alias(alias) => marked(&alias.expr),
        Expr::ScalarFunction(f) if f.func.name() == SET_CELL => match f.args.as_slice() {
            [value, Expr::Literal(ScalarValue::Int64(Some(number)), _)] => Some((value, *number)),
            _ => None,
        },
        _ => None,
    }
}

/// The branches of a set operation.
fn branches(node: &LogicalPlan) -> Vec<&LogicalPlan> {
    match node {
        LogicalPlan::Union(union) => union.inputs.iter().map(AsRef::as_ref).collect(),
        LogicalPlan::Join(join) if crate::plan_widths::set_operation(join) => {
            vec![&join.left, &join.right]
        }
        _ => Vec::new(),
    }
}

/// Whether `sql`, which gave `plan`, has to be planned once more: `marked` is
/// the text to plan then, once a set operation is found to need it, and
/// `given_up` is set where the plan without marks is the better one.
pub(crate) fn again(
    ctx: &SessionContext,
    plan: &LogicalPlan,
    sql: &str,
    marked: &mut Option<String>,
    given_up: &mut bool,
) -> Result<bool> {
    if *given_up {
        return Ok(false);
    }
    if marked.is_some() {
        if learn(ctx, plan)? {
            return Ok(true);
        }
        if !merges_numbers(plan)? {
            return Ok(false);
        }
        *marked = None;
        *given_up = true;
        return Ok(true);
    }
    let columns = mixes(plan)?;
    if !columns.is_empty() {
        *marked = snowmock_sql::mark_set_branches(sql, &columns);
    }
    Ok(marked.is_some())
}

/// Whether a branch of `plan` groups, or removes duplicates of, a marked
/// column whose decimals a `FLOAT` can't all tell apart: the cast would come
/// first, and rows of different numbers would become one.
fn merges_numbers(plan: &LogicalPlan) -> Result<bool> {
    let mut found = false;
    plan.apply_with_subqueries(|node| {
        let (keys, input) = match node {
            LogicalPlan::Aggregate(a) => (&a.group_expr, &a.input),
            // `SELECT DISTINCT`: the list right under it.
            LogicalPlan::Distinct(Distinct::All(input)) => match input.as_ref() {
                LogicalPlan::Projection(p) => (&p.expr, &p.input),
                _ => return Ok(TreeNodeRecursion::Continue),
            },
            _ => return Ok(TreeNodeRecursion::Continue),
        };
        for key in keys {
            if let Some((value, _)) = marked(key)
                && key.type_of(input.schema())?.is_floating()
                && let DataType::Decimal128(precision, _) = value.type_of(input.schema())?
            {
                // A `FLOAT` keeps any 15 digits apart.
                found |= precision > 15;
            }
        }
        Ok(TreeNodeRecursion::Continue)
    })?;
    Ok(found)
}

/// The places of the columns of `plan`'s set operations that have a `FLOAT`
/// and a decimal.
fn mixes(plan: &LogicalPlan) -> Result<Vec<usize>> {
    let mut found = Vec::new();
    plan.apply_with_subqueries(|node| {
        found.extend(mixed_columns(&branches(node)));
        Ok(TreeNodeRecursion::Continue)
    })?;
    found.sort_unstable();
    found.dedup();
    Ok(found)
}

fn mixed_columns(branches: &[&LogicalPlan]) -> Vec<usize> {
    let columns = branches.first().map_or(0, |p| p.schema().fields().len());
    (0..columns)
        .filter(|&i| {
            let types = || branches.iter().map(|p| p.schema().field(i).data_type());
            types().any(DataType::is_floating)
                && types().any(|t| matches!(t, DataType::Decimal128(..)))
        })
        .collect()
}

/// Makes a `FLOAT` of each marked column of `plan` that stands in a column with
/// a `FLOAT` and a decimal. Whether there is a new one, so that the statement is
/// to be planned once more.
fn learn(ctx: &SessionContext, plan: &LogicalPlan) -> Result<bool> {
    let mut numbers = Vec::new();
    plan.apply_with_subqueries(|node| {
        let branches = branches(node);
        for i in mixed_columns(&branches) {
            for branch in &branches {
                numbers_of(branch, i, &mut numbers);
            }
        }
        Ok(TreeNodeRecursion::Continue)
    })?;
    let function = ctx.udf(SET_CELL)?;
    let Some(cell) = function.inner().downcast_ref::<SetCell>() else {
        return internal_err!("{SET_CELL} is another function");
    };
    let mut floats = cell.floats()?;
    let mut new = false;
    for number in numbers {
        new |= floats.insert(number);
    }
    Ok(new)
}

/// The numbers of the marked columns that column `i` of `plan` comes from.
fn numbers_of(plan: &LogicalPlan, i: usize, numbers: &mut Vec<i64>) {
    match plan {
        LogicalPlan::Projection(p) => match p.expr.get(i) {
            Some(expr) if marked(expr).is_some() => {
                numbers.extend(marked(expr).map(|(_, number)| number));
            }
            // A column of a grouped `SELECT` comes from below.
            Some(expr) => {
                let mut expr = expr;
                while let Expr::Alias(alias) = expr {
                    expr = alias.expr.as_ref();
                }
                if let Expr::Column(column) = expr
                    && let Some(at) = p.input.schema().maybe_index_of_column(column)
                {
                    numbers_of(&p.input, at, numbers);
                }
            }
            None => {}
        },
        LogicalPlan::Aggregate(a) => {
            numbers.extend(
                a.group_expr
                    .get(i)
                    .and_then(marked)
                    .map(|(_, number)| number),
            );
        }
        LogicalPlan::Union(_) | LogicalPlan::Join(_) => {
            for branch in branches(plan) {
                numbers_of(branch, i, numbers);
            }
        }
        other => {
            if let [input] = other.inputs().as_slice() {
                numbers_of(input, i, numbers);
            }
        }
    }
}
