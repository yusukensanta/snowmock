//! Casts from a semi-structured value, and the uses of one that are refused.
//!
//! The engine sees a `VARIANT` as a struct ([`super`]). Left alone it would
//! cast one to text as a struct (`{variant: …}`), compare and order two by
//! their JSON text, and coerce one to another type where a statement mixes
//! them. None of that is Snowflake's answer, so [`rewrite`] goes over a
//! statement's plan before anything else does:
//!
//! - A cast of a value to `VARCHAR`, a number, `BOOLEAN`, `DATE`, `TIME` or a
//!   timestamp first reads the value as text with `snowmock_variant_scalar`:
//!   the content of a string, the digits of a number, `true` or `false`, and
//!   NULL for JSON `null`. The cast the statement wrote then converts that
//!   text as it converts any string, with the same rounding and errors.
//! - Every other expression over a semi-structured value fails with
//!   `SNOWMOCK-0001`, unless it is known to give Snowflake's answer: the
//!   functions of [`super::functions`], [`super::path`] and
//!   [`super::construct`], `IS [NOT] NULL`, a `CASE` whose
//!   results are of one type, `COUNT`, and the SELECT list itself. So do
//!   `ORDER BY`, `GROUP BY`, `DISTINCT`, a join key and a set operation over
//!   one, and a `VALUES` list that builds one.
//!
//! A statement that names no semi-structured column and calls none of the
//! functions is not looked at.

use arrow::datatypes::DataType;
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{DFSchema, ScalarValue};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::expr::ScalarFunction;
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawBinaryExpr};
use datafusion::logical_expr::{BinaryExpr, Expr, ExprSchemable, LogicalPlan, Operator};
use snowmock_core::SfError;

use super::Kind;
use super::construct::{self, ARRAY_AGG};
use super::functions::{CELL, NAMES, SCALAR, scalar_call};
use super::path::{self, COMPARE, compare_call};
use crate::ltz::{input_schema, map_named};

/// Engine functions that hand a value on as it is: the INSERT's wrapper of a
/// cell, and the mark of a length or scale on a `CASE`.
const PASS: [&str; 2] = [CELL, "snowmock_width"];

/// Whether `name` is one of the functions that know semi-structured values.
fn ours(name: &str) -> bool {
    NAMES.contains(&name)
        || path::NAMES.contains(&name)
        || construct::is_ours(name)
        || name == super::flatten::FLATTEN
}

fn refused(what: impl std::fmt::Display) -> DataFusionError {
    DataFusionError::External(Box::new(SfError::not_supported(what)))
}

/// Whether `plan` reads a semi-structured column or calls one of the
/// functions.
fn mentions(plan: &LogicalPlan) -> Result<bool> {
    let mut found = false;
    plan.apply_with_subqueries(|node| {
        found |= node
            .schema()
            .fields()
            .iter()
            .any(|f| Kind::of(f.data_type()).is_some());
        if let LogicalPlan::TableScan(scan) = node {
            found |= scan
                .source
                .schema()
                .fields()
                .iter()
                .any(|f| Kind::of(f.data_type()).is_some());
        }
        node.apply_expressions(|expr| {
            expr.apply(|e| {
                found |= matches!(e, Expr::ScalarFunction(f) if ours(f.func.name()))
                    || matches!(e, Expr::AggregateFunction(f) if f.func.name() == ARRAY_AGG)
                    || matches!(e, Expr::WindowFunction(w) if w.fun.name() == ARRAY_AGG);
                Ok(TreeNodeRecursion::Continue)
            })
        })?;
        Ok(if found {
            TreeNodeRecursion::Stop
        } else {
            TreeNodeRecursion::Continue
        })
    })?;
    Ok(found)
}

/// The kind of `expr`, if it is semi-structured. Only the expressions that
/// can be are asked for their type.
fn kind(expr: &Expr, schema: &DFSchema) -> Result<Option<Kind>> {
    match expr {
        Expr::ScalarFunction(f) if f.func.name() == SCALAR || f.func.name() == COMPARE => Ok(None),
        Expr::Column(_)
        | Expr::OuterReferenceColumn(..)
        | Expr::Alias(_)
        | Expr::ScalarFunction(_)
        | Expr::Case(_)
        | Expr::ScalarSubquery(_)
        | Expr::Literal(ScalarValue::Struct(_), _)
        | Expr::AggregateFunction(_)
        | Expr::WindowFunction(_) => Ok(Kind::of(&expr.get_type(schema)?)),
        _ => Ok(None),
    }
}

/// The name `snowmock_variant_scalar` knows a cast's target by.
fn target(to: &DataType) -> Option<&'static str> {
    Some(match to {
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => "VARCHAR",
        DataType::Decimal128(..) => "FIXED",
        DataType::Float64 => "REAL",
        DataType::Boolean => "BOOLEAN",
        DataType::Date32 => "DATE",
        DataType::Time64(_) => "TIME",
        DataType::Timestamp(_, None) => "TIMESTAMP_NTZ",
        DataType::Timestamp(_, Some(_)) => "TIMESTAMP_LTZ",
        _ => return None,
    })
}

/// `value`, of `kind`, read as text for a cast to `target`.
fn as_text(value: &mut Expr, kind: Kind, target: Option<&'static str>) -> Result<()> {
    let Some(target) = target else {
        return Err(refused("a cast of a VARIANT, OBJECT or ARRAY to this type"));
    };
    if kind != Kind::Variant && target != "VARCHAR" {
        return Err(refused(format!("a cast of an OBJECT or ARRAY to {target}")));
    }
    let inner = std::mem::replace(value, Expr::Literal(ScalarValue::Null, None));
    *value = scalar_call(inner, target);
    Ok(())
}

/// Whether the cast function's `try` argument is set.
fn tries(f: &ScalarFunction) -> bool {
    matches!(
        f.args.get(2),
        Some(Expr::Literal(ScalarValue::Boolean(Some(true)), _))
    )
}

/// Plans a comparison of a `VARIANT` with a scalar as a comparison of
/// `snowmock_variant_compare(v, x)` with 0: the value inside is compared as
/// a cast to the scalar's type would read it, without the rounding or the
/// length of a type. It is planned here, with the statement, because the
/// engine types a SELECT list before any pass over the plan runs. Two
/// semi-structured values are left as they are, and refused later.
#[derive(Debug)]
pub(super) struct Planner;

impl ExprPlanner for Planner {
    fn plan_binary_op(
        &self,
        expr: RawBinaryExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawBinaryExpr>> {
        use datafusion::sql::sqlparser::ast::BinaryOperator;
        let (op, mirrored) = match expr.op {
            BinaryOperator::Eq => (Operator::Eq, Operator::Eq),
            BinaryOperator::NotEq => (Operator::NotEq, Operator::NotEq),
            BinaryOperator::Lt => (Operator::Lt, Operator::Gt),
            BinaryOperator::LtEq => (Operator::LtEq, Operator::GtEq),
            BinaryOperator::Gt => (Operator::Gt, Operator::Lt),
            BinaryOperator::GtEq => (Operator::GtEq, Operator::LtEq),
            _ => return Ok(PlannerResult::Original(expr)),
        };
        // A type that can't be told yet is not a `VARIANT` column's.
        let of = |e: &Expr| kind(e, schema).ok().flatten();
        let (variant, scalar, op) = match (of(&expr.left), of(&expr.right)) {
            (Some(Kind::Variant), None) => (expr.left, expr.right, op),
            (None, Some(Kind::Variant)) => (expr.right, expr.left, mirrored),
            _ => return Ok(PlannerResult::Original(expr)),
        };
        Ok(PlannerResult::Planned(Expr::BinaryExpr(BinaryExpr::new(
            Box::new(compare_call(variant, scalar)),
            op,
            Box::new(datafusion::prelude::lit(0i8)),
        ))))
    }
}

/// `expr` with a semi-structured value under a cast read as text.
fn unwrap_cast(mut expr: Expr, schema: &DFSchema) -> Result<Transformed<Expr>> {
    let changed = match &mut expr {
        Expr::Cast(c) => match kind(&c.expr, schema)? {
            Some(k) => {
                as_text(&mut c.expr, k, target(c.field.data_type()))?;
                true
            }
            None => false,
        },
        Expr::TryCast(c) if kind(&c.expr, schema)?.is_some() => {
            return Err(refused("TRY_CAST of a VARIANT, OBJECT or ARRAY"));
        }
        Expr::ScalarFunction(f) => {
            let target = match f.func.name() {
                "snowmock_cast_varchar" => "VARCHAR",
                "snowmock_to_ltz" => "TIMESTAMP_LTZ",
                _ => return Ok(Transformed::no(expr)),
            };
            let Some(first) = f.args.first() else {
                return Ok(Transformed::no(expr));
            };
            match kind(first, schema)? {
                Some(_) if tries(f) => {
                    return Err(refused("TRY_CAST of a VARIANT, OBJECT or ARRAY"));
                }
                Some(k) => {
                    as_text(&mut f.args[0], k, Some(target))?;
                    true
                }
                None => false,
            }
        }
        _ => false,
    };
    Ok(Transformed::new_transformed(expr, changed))
}

/// How a refusal names `expr`.
fn described(expr: &Expr) -> String {
    match expr {
        Expr::ScalarFunction(f) => f.func.name().to_ascii_uppercase(),
        Expr::AggregateFunction(f) => f.func.name().to_ascii_uppercase(),
        Expr::BinaryExpr(b) => format!("the operator {}", b.op),
        other => other.variant_name().to_string(),
    }
}

/// Fails if `expr`, which is not known to treat a semi-structured value as
/// Snowflake does, has one as an operand.
fn no_operand(expr: &Expr, schema: &DFSchema) -> Result<()> {
    expr.apply_children(|child| {
        if kind(child, schema)?.is_some() {
            return Err(refused(format!(
                "{} over a VARIANT, OBJECT or ARRAY value",
                described(expr)
            )));
        }
        Ok(TreeNodeRecursion::Continue)
    })?;
    Ok(())
}

/// Fails unless the semi-structured values among `types` are of one kind and
/// the others are NULLs: the engine would convert one to the other's type.
fn one_kind(types: impl IntoIterator<Item = DataType>, what: &str) -> Result<()> {
    let types: Vec<DataType> = types.into_iter().collect();
    let mut kinds = types.iter().filter_map(Kind::of);
    let Some(first) = kinds.next() else {
        return Ok(());
    };
    let same = kinds.all(|k| k == first)
        && types
            .iter()
            .all(|t| Kind::of(t).is_some() || *t == DataType::Null);
    if same {
        Ok(())
    } else {
        Err(refused(format!(
            "{what} of a VARIANT, OBJECT or ARRAY and a value of another type"
        )))
    }
}

/// Fails if an expression of `node` uses a semi-structured value in a way
/// that is not known to give Snowflake's answer.
fn check_expr(expr: &Expr, schema: &DFSchema) -> Result<()> {
    expr.apply(|e| {
        match e {
            Expr::Alias(_) | Expr::IsNull(_) | Expr::IsNotNull(_) => {}
            // The six columns of a FLATTEN each evaluate its input: they must
            // all see the same value.
            Expr::ScalarFunction(f)
                if f.func.name() == super::flatten::FLATTEN
                    && f.args.first().is_some_and(Expr::is_volatile) =>
            {
                return Err(refused(
                    "FLATTEN of a value that changes each time it is read",
                ));
            }
            Expr::ScalarFunction(f) if ours(f.func.name()) || PASS.contains(&f.func.name()) => {}
            Expr::AggregateFunction(f)
                if f.func.name() == "count"
                    && !f.params.distinct
                    && f.params.order_by.is_empty() => {}
            Expr::AggregateFunction(f) if f.func.name() == ARRAY_AGG && f.params.distinct => {
                return Err(refused("ARRAY_AGG(DISTINCT …)"));
            }
            // The accumulator gives a group's values once, not row by row.
            Expr::WindowFunction(w) if w.fun.name() == ARRAY_AGG => {
                return Err(refused("ARRAY_AGG as a window function"));
            }
            // Its values can be semi-structured; what it is ordered by can't.
            Expr::AggregateFunction(f) if f.func.name() == ARRAY_AGG && !f.params.distinct => {
                for key in &f.params.order_by {
                    if kind(&key.expr, schema)?.is_some() {
                        return Err(refused("ORDER BY over a VARIANT, OBJECT or ARRAY value"));
                    }
                }
            }
            Expr::Case(case) => {
                if let Some(operand) = &case.expr
                    && kind(operand, schema)?.is_some()
                {
                    return Err(refused("CASE over a VARIANT, OBJECT or ARRAY value"));
                }
                let results = case
                    .when_then_expr
                    .iter()
                    .map(|(_, then)| then.as_ref())
                    .chain(case.else_expr.as_deref());
                one_kind(
                    results
                        .map(|r| r.get_type(schema))
                        .collect::<Result<Vec<_>>>()?,
                    "a CASE, IFF or DECODE",
                )?;
            }
            // A struct from elsewhere that only looks like one.
            Expr::Cast(_) | Expr::TryCast(_) if Kind::of(&e.get_type(schema)?).is_some() => {
                return Err(refused("a cast to a struct that looks like a VARIANT"));
            }
            Expr::ScalarFunction(_) | Expr::Literal(ScalarValue::Struct(_), _)
                if kind(e, schema)?.is_some() =>
            {
                return Err(refused(format!(
                    "{} as a VARIANT, OBJECT or ARRAY value",
                    described(e)
                )));
            }
            other => no_operand(other, schema)?,
        }
        Ok(TreeNodeRecursion::Continue)
    })?;
    Ok(())
}

fn any_semi(exprs: &[Expr], schema: &DFSchema) -> Result<bool> {
    for expr in exprs {
        let mut found = false;
        expr.apply(|e| {
            // The keys of a ROLLUP, CUBE or GROUPING SETS are inside one.
            found |= !matches!(e, Expr::GroupingSet(_)) && kind(e, schema)?.is_some();
            Ok(if matches!(e, Expr::GroupingSet(_)) {
                TreeNodeRecursion::Continue
            } else {
                TreeNodeRecursion::Jump
            })
        })?;
        if found {
            return Ok(true);
        }
    }
    Ok(false)
}

fn has_semi(schema: &DFSchema) -> bool {
    schema
        .fields()
        .iter()
        .any(|f| Kind::of(f.data_type()).is_some())
}

/// Fails if `node` itself needs to compare, order or convert semi-structured
/// values.
fn check_node(node: &LogicalPlan, schema: &DFSchema) -> Result<()> {
    let over = |what: &str| refused(format!("{what} over a VARIANT, OBJECT or ARRAY value"));
    match node {
        LogicalPlan::Sort(sort) => {
            let keys: Vec<Expr> = sort.expr.iter().map(|s| s.expr.clone()).collect();
            if any_semi(&keys, schema)? {
                return Err(over("ORDER BY"));
            }
        }
        LogicalPlan::Aggregate(aggregate) if any_semi(&aggregate.group_expr, schema)? => {
            return Err(over("GROUP BY"));
        }
        LogicalPlan::Distinct(_) if has_semi(schema) => return Err(over("DISTINCT")),
        LogicalPlan::RecursiveQuery(query) if query.is_distinct && has_semi(schema) => {
            return Err(over("a recursive UNION"));
        }
        // A list of values is taken apart (FLATTEN does); a value is not.
        LogicalPlan::Unnest(unnest)
            if unnest
                .struct_type_columns
                .iter()
                .any(|&i| Kind::of(unnest.input.schema().field(i).data_type()).is_some()) =>
        {
            return Err(over("UNNEST"));
        }
        LogicalPlan::Join(join) => {
            for (left, right) in &join.on {
                if kind(left, schema)?.is_some() || kind(right, schema)?.is_some() {
                    return Err(over("a join"));
                }
            }
        }
        LogicalPlan::Union(union) => {
            for column in 0..union.schema.fields().len() {
                one_kind(
                    union
                        .inputs
                        .iter()
                        .filter_map(|i| i.schema().fields().get(column))
                        .map(|f| f.data_type().clone()),
                    "a set operation",
                )?;
            }
        }
        LogicalPlan::Values(values) => {
            for cell in values.values.iter().flatten() {
                let mut built = None;
                cell.apply(|e| {
                    if let Expr::ScalarFunction(f) = e
                        && ours(f.func.name())
                    {
                        built = Some(f.func.name().to_ascii_uppercase());
                        return Ok(TreeNodeRecursion::Stop);
                    }
                    Ok(TreeNodeRecursion::Continue)
                })?;
                if let Some(name) = built {
                    return Err(DataFusionError::External(Box::new(SfError::new(
                        "002014",
                        "22000",
                        format!(
                            "SQL compilation error:\nInvalid expression [{name}(...)] in VALUES clause"
                        ),
                    ))));
                }
            }
        }
        _ => {}
    }
    node.apply_expressions(|expr| {
        check_expr(expr, schema)?;
        Ok(TreeNodeRecursion::Continue)
    })?;
    Ok(())
}

/// `plan` with its casts from semi-structured values made as Snowflake makes
/// them, or the error for a use of one that snowmock can't answer yet.
pub(crate) fn rewrite(plan: LogicalPlan) -> Result<LogicalPlan> {
    if !mentions(&plan)? {
        return Ok(plan);
    }
    let plan = super::lateral::decorrelate(plan)?;
    let rewritten = plan.transform_up_with_subqueries(|node| {
        let schema = input_schema(&node)?;
        let node = map_named(node, |e| e.transform_up(|e| unwrap_cast(e, &schema)))?;
        check_node(&node.data, &schema)?;
        if node.transformed {
            node.map_data(LogicalPlan::recompute_schema)
        } else {
            Ok(node)
        }
    })?;
    Ok(rewritten.data)
}
