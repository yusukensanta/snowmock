//! Which types compare with which (#760).
//!
//! In `=`, `<`, `IN`, `BETWEEN`, a join's `ON`, `CASE x WHEN` and
//! `IS NOT DISTINCT FROM`, Snowflake reads the other value as the type of the
//! first where it can, and else fails with `001038`, or with `001010` for a
//! `TIME` and a timestamp (recorded 2026-12-26,
//! `crates/service/tests/it/comparison_types.rs`). The engine compares more, such
//! as a date with a number, and answers. [`check`] refuses what Snowflake
//! refuses before the engine has added its casts, while the types are still
//! those of the statement.

use crate::instants::is_ntz_or_ltz;
use crate::typing::{IsBytes as _, TypeOf as _};
use arrow::datatypes::DataType;
use datafusion::common::tree_node::{TreeNode, TreeNodeRecursion};
use datafusion::common::{DFSchema, NullEquality};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawBinaryExpr};
use datafusion::logical_expr::{
    Expr, LogicalPlan, Operator, WindowFunctionDefinition, binary_expr,
};
use datafusion::sql::sqlparser::ast::BinaryOperator;
use snowmock_core::SfError;

use crate::date_compare;
use crate::ltz::{self, input_schema};
use crate::mixed_bytes::{type_name, unlike, unlike_columns};
use crate::timestamp_tz::is_timestamp_tz;
use crate::variant::Kind;

/// The types that compare alike.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Family {
    Number,
    Text,
    Binary,
    Boolean,
    Date,
    Time,
    Timestamp,
    Variant,
    Object,
    Array,
}

fn family(ty: &DataType) -> Option<Family> {
    Some(match ty {
        ty if ty.is_integer() || ty.is_floating() => Family::Number,
        DataType::Decimal128(..) => Family::Number,
        ty if ty.is_string() => Family::Text,
        ty if ty.is_bytes() => Family::Binary,
        DataType::Boolean => Family::Boolean,
        DataType::Date32 => Family::Date,
        DataType::Time64(_) => Family::Time,
        ty if is_ntz_or_ltz(ty) || is_timestamp_tz(ty) => Family::Timestamp,
        ty => match Kind::of(ty)? {
            Kind::Variant => Family::Variant,
            Kind::Object => Family::Object,
            Kind::Array => Family::Array,
        },
    })
}

/// Whether Snowflake compares values of the two.
fn compare(a: Family, b: Family) -> bool {
    use Family::{Array, Binary, Boolean, Date, Number, Object, Text, Timestamp, Variant};
    let pair = |x: Family, y: Family| (a == x && b == y) || (a == y && b == x);
    a == b
        || match (a, b) {
            (Binary, _) | (_, Binary) => false,
            (Variant, _) | (_, Variant) => true,
            (Object | Array, _) | (_, Object | Array) => false,
            (Text, _) | (_, Text) => true,
            _ => pair(Number, Boolean) || pair(Date, Timestamp),
        }
}

/// Fails with `001038` when `values`, what a conditional or a column of a set
/// operation gives, have a date, a time or a timestamp beside a number or a boolean:
/// the first of either kind decides what is expected (#1373).
pub(crate) fn dated_numbers<'a>(
    values: impl IntoIterator<Item = &'a Expr>,
    schema: &DFSchema,
) -> Result<()> {
    let mut first: Option<(&Expr, bool)> = None;
    for value in values {
        let Some(dated) = dated(&value.type_of(schema)?) else {
            continue;
        };
        match first {
            None => first = Some((value, dated)),
            Some((expected, kind)) if kind != dated => {
                return Err(unlike(expected, value, schema)?);
            }
            Some(_) => {}
        }
    }
    Ok(())
}

/// Whether `ty` is a date, a time or a timestamp, or else a number or a boolean.
/// `None` for another type.
pub(crate) fn dated(ty: &DataType) -> Option<bool> {
    match family(ty)? {
        Family::Date | Family::Time | Family::Timestamp => Some(true),
        Family::Number | Family::Boolean => Some(false),
        _ => None,
    }
}

/// Whether the engine's type of `expr` is Snowflake's: arithmetic and `CASE`
/// are typed once more after this.
pub(crate) fn typed(expr: &Expr) -> bool {
    match expr {
        Expr::Column(_)
        | Expr::OuterReferenceColumn(..)
        | Expr::Literal(..)
        | Expr::Cast(_)
        | Expr::TryCast(_)
        | Expr::ScalarFunction(_) => true,
        Expr::Alias(alias) => typed(&alias.expr),
        Expr::ScalarSubquery(q) => typed_column(&q.subquery),
        _ => false,
    }
}

/// [`typed`] for the only column of a subquery.
fn typed_column(query: &LogicalPlan) -> bool {
    match query {
        LogicalPlan::Projection(p) => p.expr.first().is_some_and(typed),
        LogicalPlan::Sort(s) => typed_column(&s.input),
        LogicalPlan::Limit(l) => typed_column(&l.input),
        LogicalPlan::Distinct(datafusion::logical_expr::Distinct::All(input)) => {
            typed_column(input)
        }
        _ => false,
    }
}

/// The values of a tuple: `(x, v)`.
fn tuple(expr: &Expr) -> Option<&[Expr]> {
    match expr {
        Expr::ScalarFunction(f) if f.func.name() == "struct" => Some(&f.args),
        _ => None,
    }
}

/// Fails if `value` can't be compared with `first`, the value that decides.
fn pair(first: &Expr, value: &Expr, schema: &DFSchema) -> Result<()> {
    if let (Some(first), Some(value)) = (tuple(first), tuple(value)) {
        for (first, value) in first.iter().zip(value) {
            pair(first, value, schema)?;
        }
        return Ok(());
    }
    if !(typed(first) && typed(value)) {
        return Ok(());
    }
    let (Some(a), Some(b)) = (
        family(&first.type_of(schema)?),
        family(&value.type_of(schema)?),
    ) else {
        return Ok(());
    };
    // Bytes beside text are [`crate::mixed_bytes`]'s, which knows their lengths.
    let bytes = matches!(
        (a, b),
        (Family::Binary, Family::Text) | (Family::Text, Family::Binary)
    );
    if compare(a, b) || bytes {
        return Ok(());
    }
    let time_and_timestamp = matches!(
        (a, b),
        (Family::Time, Family::Timestamp) | (Family::Timestamp, Family::Time)
    );
    if !time_and_timestamp {
        return Err(unlike(first, value, schema)?);
    }
    let (time, other) = if a == Family::Time {
        (first, value)
    } else {
        (value, first)
    };
    let message = format!(
        "SQL compilation error:\nincompatible types: [{}] and [{}]",
        type_name(time, schema)?,
        type_name(other, schema)?
    );
    Err(DataFusionError::External(Box::new(SfError::new(
        "001010", "42846", message,
    ))))
}

pub(crate) fn is_comparison(op: Operator) -> bool {
    matches!(
        op,
        Operator::Eq
            | Operator::NotEq
            | Operator::Lt
            | Operator::LtEq
            | Operator::Gt
            | Operator::GtEq
            | Operator::IsDistinctFrom
            | Operator::IsNotDistinctFrom
    )
}

/// Checks `expr` itself, not what is inside it.
fn check_expr(expr: &Expr, schema: &DFSchema) -> Result<()> {
    match expr {
        Expr::BinaryExpr(b) if is_comparison(b.op) => pair(&b.left, &b.right, schema),
        Expr::Between(b) => {
            pair(&b.expr, &b.low, schema)?;
            pair(&b.expr, &b.high, schema)
        }
        Expr::InList(l) => l
            .list
            .iter()
            .try_for_each(|value| pair(&l.expr, value, schema)),
        Expr::Case(c) => match &c.expr {
            Some(value) => c
                .when_then_expr
                .iter()
                .try_for_each(|(when, _)| pair(value, when, schema)),
            // `LAG` or `LEAD` with a default that isn't a literal, whose value is the `ELSE`.
            None => match c.else_expr.as_deref() {
                Some(value @ Expr::Column(column))
                    if column.name.starts_with(crate::shift::VALUE) =>
                {
                    let defaults = c.when_then_expr.iter().map(|(_, then)| then.as_ref());
                    dated_numbers(std::iter::once(value).chain(defaults), schema)
                }
                _ => Ok(()),
            },
        },
        Expr::WindowFunction(f) => match (&f.fun, f.params.args.as_slice()) {
            (WindowFunctionDefinition::WindowUDF(udf), [value, _, default])
                if matches!(udf.name(), "lag" | "lead") =>
            {
                dated_numbers([value, default], schema)
            }
            _ => Ok(()),
        },
        Expr::SetComparison(q) => {
            let query = &q.subquery.subquery;
            let column = Expr::Column(query.schema().columns()[0].clone());
            let mut joined = schema.clone();
            joined.merge(query.schema());
            if typed_column(query) {
                pair(&q.expr, &column, &joined)
            } else {
                Ok(())
            }
        }
        Expr::InSubquery(q) => {
            let query = &q.subquery.subquery;
            let column = Expr::Column(query.schema().columns()[0].clone());
            let types = (
                family(&q.expr.type_of(schema)?),
                family(query.schema().field(0).data_type()),
            );
            match types {
                (Some(a), Some(b)) if typed(&q.expr) && !compare(a, b) => {
                    let mut joined = schema.clone();
                    joined.merge(query.schema());
                    pair(&q.expr, &column, &joined)
                }
                _ => Ok(()),
            }
        }
        _ => Ok(()),
    }
}

/// Whether a type is among those that don't compare with every other.
fn narrow(ty: &DataType) -> bool {
    !matches!(
        family(ty),
        None | Some(Family::Number | Family::Text | Family::Boolean)
    )
}

/// Whether `plan` has such a value anywhere. Most statements don't, and need no
/// look at their types.
fn has_narrow(plan: &LogicalPlan) -> Result<bool> {
    let mut found = false;
    plan.apply_with_subqueries(|node| {
        found |= node.schema().fields().iter().any(|f| narrow(f.data_type()))
            || matches!(node, LogicalPlan::TableScan(scan)
                if scan.source.schema().fields().iter().any(|f| narrow(f.data_type())));
        if !found {
            node.apply_expressions(|expr| {
                expr.apply(|e| {
                    found |= match e {
                        Expr::Literal(value, _) => narrow(&value.data_type()),
                        Expr::Cast(c) => narrow(c.field.data_type()),
                        Expr::TryCast(c) => narrow(c.field.data_type()),
                        Expr::ScalarFunction(_) => {
                            e.type_of(&DFSchema::empty()).is_ok_and(|t| narrow(&t))
                        }
                        _ => false,
                    };
                    Ok(if found {
                        TreeNodeRecursion::Stop
                    } else {
                        TreeNodeRecursion::Continue
                    })
                })
            })?;
        }
        Ok(if found {
            TreeNodeRecursion::Stop
        } else {
            TreeNodeRecursion::Continue
        })
    })?;
    Ok(found)
}

/// [`check`] for a binary operator while it is planned: the engine gives up on
/// some pairs there with an error of its own.
///
/// It also gives two values of different date and timestamp types one type, which the
/// engine looks for as soon as it has the comparison. It doesn't know how a timestamp is
/// held (ADR 0016).
#[derive(Debug)]
pub(crate) struct Planner {
    time_zone: String,
}

impl Planner {
    pub(crate) fn new(time_zone: &str) -> Self {
        Self {
            time_zone: time_zone.to_string(),
        }
    }
}

/// Makes what `left <op> right` compares one type if one of them is a `TIMESTAMP_NTZ` or
/// `TIMESTAMP_LTZ` and the other a `DATE`, a string or the other of the two.
pub(crate) fn meet(
    left: &mut Expr,
    op: Operator,
    right: &mut Expr,
    schema: &DFSchema,
    time_zone: &str,
) -> Result<bool> {
    if date_compare::pair((&mut *left, op, &mut *right), schema, time_zone)? {
        return Ok(true);
    }
    let (Expr::ScalarFunction(a), Expr::ScalarFunction(b)) = (&mut *left, &mut *right) else {
        return ltz::meet(&mut [left, right], schema, time_zone);
    };
    // Two rows, value by value.
    if [&a, &b].iter().any(|f| f.func.name() != "struct") || a.args.len() != b.args.len() {
        return ltz::meet(&mut [left, right], schema, time_zone);
    }
    let mut changed = false;
    for (a, b) in a.args.iter_mut().zip(&mut b.args) {
        changed |= ltz::meet(&mut [a, b], schema, time_zone)?;
    }
    Ok(changed)
}

impl ExprPlanner for Planner {
    fn plan_binary_op(
        &self,
        expr: RawBinaryExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawBinaryExpr>> {
        use BinaryOperator as B;
        let op = match expr.op {
            B::Eq => Operator::Eq,
            B::NotEq => Operator::NotEq,
            B::Lt => Operator::Lt,
            B::LtEq => Operator::LtEq,
            B::Gt => Operator::Gt,
            B::GtEq => Operator::GtEq,
            B::Spaceship => Operator::IsNotDistinctFrom,
            _ => return Ok(PlannerResult::Original(expr)),
        };
        pair(&expr.left, &expr.right, schema)?;
        let mut expr = expr;
        if crate::boolean_text::pair(&expr.left, &mut expr.right, schema)? {
            let planned = binary_expr(expr.left, op, expr.right);
            return Ok(PlannerResult::Planned(planned));
        }
        let (left, right) = (&mut expr.left, &mut expr.right);
        // The engine types a comparison of the two as soon as it has it.
        if crate::boolean_numbers::pair(left, right, schema)? {
            let planned = binary_expr(expr.left, op, expr.right);
            return Ok(PlannerResult::Planned(planned));
        }
        if meet(left, op, right, schema, &self.time_zone)? {
            let planned = binary_expr(expr.left, op, expr.right);
            return Ok(PlannerResult::Planned(planned));
        }
        Ok(PlannerResult::Original(expr))
    }
}

/// Fails with `001790` when the branches of a set operation have a column that is a
/// date, a time or a timestamp in one and a number or a boolean in another (#1373).
fn set_columns(node: &LogicalPlan) -> Result<()> {
    let branches: Vec<&LogicalPlan> = match node {
        LogicalPlan::Union(union) => union.inputs.iter().map(AsRef::as_ref).collect(),
        // `EXCEPT` and `INTERSECT`, in which NULLs are equal.
        LogicalPlan::Join(join) if join.null_equality == NullEquality::NullEqualsNull => {
            vec![&join.left, &join.right]
        }
        _ => return Ok(()),
    };
    let Some(columns) = branches.first().map(|b| b.schema().fields().len()) else {
        return Ok(());
    };
    for index in 0..columns {
        let mut first: Option<(&LogicalPlan, bool)> = None;
        for &branch in &branches {
            let fields = branch.schema().fields();
            let Some(kind) = fields.get(index).and_then(|f| dated(f.data_type())) else {
                continue;
            };
            match first {
                None => first = Some((branch, kind)),
                Some((before, other)) if other != kind => {
                    let column =
                        |p: &LogicalPlan| Expr::Column(p.schema().columns()[index].clone());
                    return Err(unlike_columns(
                        (&column(before), before.schema()),
                        (&column(branch), branch.schema()),
                    )?);
                }
                Some(_) => {}
            }
        }
    }
    Ok(())
}

/// Fails with Snowflake's error for a statement that compares what it can't.
pub(crate) fn check(plan: &LogicalPlan) -> Result<()> {
    if !has_narrow(plan)? {
        return Ok(());
    }
    plan.apply_with_subqueries(|node| {
        let schema = input_schema(node)?;
        // `EXCEPT` and `INTERSECT` are joins too, of columns that need not match
        // as a comparison's.
        if let LogicalPlan::Join(join) = node
            && join.null_equality == NullEquality::NullEqualsNothing
        {
            for (left, right) in &join.on {
                pair(left, right, &schema)?;
            }
        }
        set_columns(node)?;
        node.apply_expressions(|expr| {
            expr.apply(|e| {
                check_expr(e, &schema)?;
                Ok(TreeNodeRecursion::Continue)
            })
        })
    })
    .map(drop)
}
