//! A column of a set operation that has a `FLOAT` and decimals, or numbers and
//! texts, typed as Snowflake does (#934, #1218).
//!
//! The engine gives such a column a decimal, and the query around it is planned
//! for that while the statement is read, so a later cast of the branches is too
//! late. Such a statement is planned again with each column of each branch in a
//! function, [`SetCell`] (`snowmock_sql::mark_set_branches`). It is its
//! argument until [`learn`] has found that the column mixes the two, and from
//! then on of the column's type: a `FLOAT`, or the number that
//! [`crate::set_numbers`] gives a column with texts. So what reads the column is
//! planned for a number. What can't be marked keeps the casts of
//! [`crate::set_numbers`].

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion, TreeNodeVisitor};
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
use crate::set_numbers;
use crate::typing::TypeOf as _;

/// The function to register in every engine session.
pub(crate) fn function() -> ScalarUDF {
    ScalarUDF::from(SetCell {
        types: Arc::default(),
        signature: Signature::any(2, Volatility::Immutable),
    })
}

#[derive(Debug)]
struct SetCell {
    /// The types of the marked columns that have another one than their value,
    /// by their numbers.
    types: Arc<Mutex<HashMap<i64, DataType>>>,
    signature: Signature,
}

impl PartialEq for SetCell {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.types, &other.types)
    }
}

impl Eq for SetCell {}

impl std::hash::Hash for SetCell {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        SET_CELL.hash(state);
    }
}

impl SetCell {
    fn types(&self) -> Result<std::sync::MutexGuard<'_, HashMap<i64, DataType>>> {
        let Ok(types) = self.types.lock() else {
            return internal_err!("the columns of a set operation are poisoned");
        };
        Ok(types)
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
        Ok(if let Some(ty) = self.types()?.get(number) {
            Arc::new(Field::new(SET_CELL, ty.clone(), input.is_nullable()))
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
/// columns themselves. A marked column that has another type is cast to it.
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
    let mut columns = mixes(plan)?;
    columns.extend(
        number_targets(plan, &HashMap::new())?
            .into_iter()
            .filter(|target| target.texts)
            .map(|target| target.column),
    );
    columns.sort_unstable();
    columns.dedup();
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

/// Whether column `i` of the branches is an integer of the engine's own in one and
/// a decimal in another.
fn integers_meet_decimals(branches: &[&LogicalPlan], i: usize) -> bool {
    let types = || branches.iter().map(|p| p.schema().field(i).data_type());
    types().any(DataType::is_integer) && types().any(|t| matches!(t, DataType::Decimal128(..)))
}

/// Whether column `i` of the branches is a `VARIANT` in one and a decimal in another.
/// What calculates with it is refused by the cast that the engine adds to an integer
/// (`variant/rewrite.rs`), which a decimal needn't get.
fn variants_meet_decimals(branches: &[&LogicalPlan], i: usize) -> bool {
    let types = || branches.iter().map(|p| p.schema().field(i).data_type());
    types().any(DataType::is_nested) && types().any(|t| matches!(t, DataType::Decimal128(..)))
}

/// Whether a branch that `UNION BY NAME` read is another number than the column that
/// the engine made of it: it puts the type of the whole column on every branch.
fn retyped_by_name(branches: &[&LogicalPlan]) -> Result<bool> {
    for branch in branches {
        let LogicalPlan::Projection(p) = branch else {
            continue;
        };
        for (expr, field) in p.expr.iter().zip(p.schema.fields()) {
            let own = expr.type_of(p.input.schema())?;
            let numbers = own.is_numeric() && field.data_type().is_numeric();
            let decimals = matches!(own, DataType::Decimal128(..))
                && matches!(field.data_type(), DataType::Decimal128(..));
            if numbers && !decimals && own != *field.data_type() {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Forgets what the marks of the session `ctx` stand for: another text has marks of
/// the same numbers.
pub(crate) fn forget(ctx: &SessionContext) -> Result<()> {
    let function = ctx.udf(SET_CELL)?;
    let Some(cell) = function.inner().downcast_ref::<SetCell>() else {
        return internal_err!("{SET_CELL} is another function");
    };
    cell.types()?.clear();
    Ok(())
}

/// Whether a set operation of `plan` has a decimal in a column with a `FLOAT`, a
/// `VARIANT` or an integer of the engine's own.
pub(crate) fn mixes_decimals(plan: &LogicalPlan) -> Result<bool> {
    let mut found = false;
    plan.apply_with_subqueries(|node| {
        let branches = branches(node);
        let columns = branches.first().map_or(0, |p| p.schema().fields().len());
        found |= retyped_by_name(&branches)?
            || !mixed_columns(&branches).is_empty()
            || (0..columns).any(|i| {
                integers_meet_decimals(&branches, i) || variants_meet_decimals(&branches, i)
            });
        Ok(if found {
            TreeNodeRecursion::Stop
        } else {
            TreeNodeRecursion::Continue
        })
    })?;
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

/// A number column of a set operation.
struct NumberColumn {
    /// Its place.
    column: usize,
    /// The numbers of the marks it comes from.
    marks: Vec<i64>,
    ty: DataType,
    /// Whether it has a text in a branch.
    texts: bool,
    /// Whether a set operation under it has a number column whose marks have
    /// no type yet.
    waits: bool,
}

/// The number columns of `plan`'s set operations, the inner ones before those
/// around them. `typed` are the marks that have a type.
fn number_targets(plan: &LogicalPlan, typed: &HashMap<i64, DataType>) -> Result<Vec<NumberColumn>> {
    // A chain gives its type together.
    let plan = set_numbers::flatten(plan.clone())?;
    let mut columns = Columns {
        typed,
        under: vec![false],
        found: Vec::new(),
    };
    plan.visit_with_subqueries(&mut columns)?;
    Ok(columns.found)
}

/// Collects [`number_targets`] in one pass.
struct Columns<'a> {
    typed: &'a HashMap<i64, DataType>,
    /// For each node on the way down, whether a mark under it has no type.
    under: Vec<bool>,
    found: Vec<NumberColumn>,
}

impl<'n> TreeNodeVisitor<'n> for Columns<'_> {
    type Node = LogicalPlan;

    fn f_down(&mut self, _: &'n LogicalPlan) -> Result<TreeNodeRecursion> {
        self.under.push(false);
        Ok(TreeNodeRecursion::Continue)
    }

    fn f_up(&mut self, node: &'n LogicalPlan) -> Result<TreeNodeRecursion> {
        let waits = self.under.pop().unwrap_or_default();
        let mut untyped = waits;
        let branches = branches(node);
        for (column, ty, texts) in set_numbers::number_columns(&branches)? {
            let mut marks = Vec::new();
            for branch in &branches {
                numbers_of(branch, column, &mut marks);
            }
            untyped |= marks.iter().any(|mark| !self.typed.contains_key(mark));
            self.found.push(NumberColumn {
                column,
                marks,
                ty,
                texts,
                waits,
            });
        }
        if let Some(parent) = self.under.last_mut() {
            *parent |= untyped;
        }
        Ok(TreeNodeRecursion::Continue)
    }
}

/// Gives each marked column of `plan` that stands in a column of a set operation
/// with a `FLOAT` and a decimal, or with numbers and texts, its type. Whether
/// there is a new one, so that the statement is to be planned once more.
fn learn(ctx: &SessionContext, plan: &LogicalPlan) -> Result<bool> {
    let mut found = Vec::new();
    plan.apply_with_subqueries(|node| {
        let branches = branches(node);
        for i in mixed_columns(&branches) {
            let mut numbers = Vec::new();
            for branch in &branches {
                numbers_of(branch, i, &mut numbers);
            }
            found.push((i, numbers, DataType::Float64));
        }
        Ok(TreeNodeRecursion::Continue)
    })?;
    // The inner ones first: a set operation around one of them is typed from
    // its result, the next time. Around a subquery or CTE it has marks of its
    // own, so it waits until those under it are typed (#1305). A `FLOAT` one
    // need not wait: nothing under it can make it another type.
    // Only the cells of columns that needed marks have numbers: one of them that
    // has no text any more, around a column just typed, is typed too.
    let function = ctx.udf(SET_CELL)?;
    let Some(cell) = function.inner().downcast_ref::<SetCell>() else {
        return internal_err!("{SET_CELL} is another function");
    };
    let mut types = cell.types()?;
    let mut texts = number_targets(plan, &types)?;
    texts.retain(|target| !target.waits || target.ty.is_floating());
    let mut new = HashSet::new();
    // The first type of a mark stays: each turn has to add something.
    let mut add = |numbers: Vec<i64>, ty: &DataType, new: &mut HashSet<i64>| {
        for number in numbers {
            if let Entry::Vacant(entry) = types.entry(number) {
                entry.insert(ty.clone());
                new.insert(number);
            }
        }
    };
    for (_, numbers, ty) in found {
        add(numbers, &ty, &mut new);
    }
    for target in texts {
        if !target.marks.iter().any(|mark| new.contains(mark)) {
            add(target.marks, &target.ty, &mut new);
        }
    }
    Ok(!new.is_empty())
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
