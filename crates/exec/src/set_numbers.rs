//! The number columns of set operations, typed as Snowflake does.
//!
//! The engine gives a `UNION` column the type that holds every branch's
//! type, working from the engine's types: an integer is a 64-bit integer, so
//! `select 1 union all select 1.5` is `DECIMAL(21,1)`. Snowflake works from
//! the branches' `NUMBER(p,s)`, where an integer literal has as many digits as
//! it is written with, and gives the column the most digits before the point
//! and the largest scale of them (`NUMBER(2,1)`), at most 38 digits with the
//! scale kept (recorded in #165, the same rule as for `IFF`, #150).
//! `INTERSECT` and `EXCEPT`, which the engine plans as semi and anti joins that
//! keep the left side's types, are typed the same way.
//!
//! [`union`] and [`join`] find each branch's own type, before the engine casts
//! the branches to a common one, and cast every branch of a number column to
//! the result type. A column with a branch that isn't a number, a string or an
//! untyped `NULL` keeps the engine's type.
//!
//! A string beside a number is converted to a number, as on Snowflake
//! (recorded 2026-12-26, #231): it counts as `NUMBER(18,5)`, a string literal
//! as the digits of its value, and it is cast to the column's type, which fails
//! with `100038` for text that isn't a number. Beside a `FLOAT` the column is
//! `FLOAT`. [`flatten`] makes one union of a chain first, so that a string is
//! cast once, to the type that all branches give.
//!
//! The query around such a column was planned for a string. [`as_texts`] gives
//! that string back, now the number's text (`'1.00000'`), to everything but the
//! uses that work on a number as well.
//!
//! That is the type the statement was planned with. The engine works it out
//! again from the branches when it runs the plan, and a branch that is a set
//! operation itself may have another type by then: beside a `FLOAT`, an integer
//! makes a `FLOAT` but the `NUMBER` it becomes here a `DECIMAL(30,15)`. [`union`]
//! settles such a column, so that nothing above it was typed for another one.

use std::collections::BTreeMap;
use std::sync::Arc;

use arrow::datatypes::DataType;
use datafusion::common::metadata::FieldMetadata;
use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::common::{Column, DFSchema, internal_err};
use datafusion::error::Result;
use datafusion::logical_expr::{
    Distinct, Expr, ExprSchemable, Join, Limit, LogicalPlan, Operator, Projection, Sort, Union,
    cast,
};
use snowmock_core::SfError;

use crate::arith::{Fixed, MAX_PRECISION, Operand, operand, string_literal};
use crate::iff;
use crate::iff::sf;
use crate::ltz::{input_schema, map_named};

/// `union` with each number column cast to the type Snowflake gives it, and
/// its other columns' types settled.
pub(crate) fn union(union: Union) -> Result<Union> {
    let inputs: Vec<&LogicalPlan> = union.inputs.iter().map(AsRef::as_ref).collect();
    let mut targets = targets(&inputs)?;
    let now = Union::try_new_with_loose_types(union.inputs.clone())?;
    let mut settled = true;
    let columns = union.schema.fields().iter().zip(now.schema.fields());
    for (target, (planned, now)) in targets.iter_mut().zip(columns) {
        let (planned, now) = (planned.data_type(), now.data_type());
        if target.is_none() && planned != now {
            settled = false;
            if planned.is_floating() {
                *target = Some(Target {
                    to: planned.clone(),
                    texts: false,
                });
            }
        }
    }
    if targets.iter().all(Option::is_none) {
        return Ok(if settled { union } else { now });
    }
    let inputs = union
        .inputs
        .into_iter()
        .map(|input| cast_columns(input, &targets))
        .collect::<Result<Vec<_>>>()?;
    Union::try_new_with_loose_types(inputs)
}

/// `join`, an `INTERSECT` or `EXCEPT`, with each number column of both sides
/// cast to the type Snowflake gives it.
pub(crate) fn join(join: Join) -> Result<Join> {
    let targets = targets(&[&join.left, &join.right])?;
    if targets.iter().all(Option::is_none) {
        return Ok(join);
    }
    let left = cast_columns(join.left, &targets)?;
    let right = cast_columns(join.right, &targets)?;
    let schema = LogicalPlan::Join(Join {
        left,
        right,
        ..join
    })
    .recompute_schema()?;
    match schema {
        LogicalPlan::Join(join) => Ok(join),
        other => internal_err!("a join stays a join, got {}", other.display()),
    }
}

/// The mark of a column that was planned as a string and is now a number.
const WAS_TEXT: &str = "snowmock.was_text";

/// What a column of the branches is cast to.
#[derive(Clone)]
struct Target {
    to: DataType,
    /// Whether a branch has a string there.
    texts: bool,
}

/// The type each column of the branches is cast to, `None` for a column that
/// keeps the engine's type.
fn targets(branches: &[&LogicalPlan]) -> Result<Vec<Option<Target>>> {
    let columns = branches.first().map_or(0, |p| p.schema().fields().len());
    (0..columns).map(|i| target(branches, i)).collect()
}

/// What one branch of a set operation has in a column.
#[derive(Clone, Copy)]
enum Branch<'a> {
    /// An untyped `NULL`, or a `NULL` cast to a string.
    Null,
    Number(Fixed),
    Float,
    /// A string literal.
    Literal(&'a str),
    /// Any other string.
    Text,
    Other,
}

/// The number type of a string that isn't a literal.
const TEXT_TYPE: Fixed = (18, 5);

fn target(branches: &[&LogicalPlan], i: usize) -> Result<Option<Target>> {
    let mut number: Option<Fixed> = None;
    let mut texts: Option<Fixed> = None;
    let mut float = false;
    let add = |to: &mut Option<Fixed>, f: Fixed| {
        *to = Some(to.map_or(f, |t| iff::common(t, f)));
    };
    for plan in branches {
        let (expr, schema) = original(plan, i);
        match branch(&expr, schema) {
            Branch::Null => {}
            Branch::Number(f) => add(&mut number, f),
            Branch::Float => float = true,
            Branch::Literal(text) => add(&mut texts, literal_type(text)?),
            Branch::Text => add(&mut texts, TEXT_TYPE),
            Branch::Other => return Ok(None),
        }
    }
    if float {
        // Numbers beside a `FLOAT` are left to the engine and [`union`].
        return Ok(texts.map(|_| Target {
            to: DataType::Float64,
            texts: true,
        }));
    }
    let Some(mut found) = number else {
        return Ok(None);
    };
    let has_texts = texts.is_some();
    if let Some(texts) = texts {
        found = iff::common(found, texts);
    }
    let (p, s) = found;
    Ok(Some(Target {
        to: DataType::Decimal128(p, i8::try_from(s).unwrap_or(0)),
        texts: has_texts,
    }))
}

fn branch<'a>(expr: &'a Expr, schema: &DFSchema) -> Branch<'a> {
    let null = |e: &Expr| matches!(e, Expr::Literal(value, _) if value.is_null());
    if null(expr) || matches!(expr, Expr::Cast(c) if null(&c.expr)) {
        return match expr.get_type(schema) {
            Ok(ty) if ty == DataType::Null || ty.is_string() => Branch::Null,
            _ => match operand(expr, schema) {
                Some(Operand::Number(f)) => Branch::Number(f),
                _ => Branch::Other,
            },
        };
    }
    if let Some(text) = string_literal(expr) {
        return Branch::Literal(text);
    }
    match operand(expr, schema) {
        Some(Operand::Null) => Branch::Null,
        Some(Operand::Number(f)) => Branch::Number(f),
        None => match expr.get_type(schema) {
            Ok(ty) if ty.is_string() => Branch::Text,
            Ok(ty) if ty.is_floating() => Branch::Float,
            _ => Branch::Other,
        },
    }
}

/// The number type of a string literal beside a number: the digits of its value
/// (`'2.50'` is `NUMBER(2,1)`, `'1e3'` `NUMBER(4,0)`), and `NUMBER(18,5)` for
/// one with blanks around it or that isn't a number, which then fails.
fn literal_type(text: &str) -> Result<Fixed> {
    if text.trim() != text {
        return Ok(TEXT_TYPE);
    }
    let (mantissa, exponent) = text.split_once(['e', 'E']).unwrap_or((text, "0"));
    let plain = mantissa.strip_prefix(['+', '-']).unwrap_or(mantissa);
    let (whole, fraction) = plain.split_once('.').unwrap_or((plain, ""));
    let digits = whole.bytes().chain(fraction.bytes());
    let Ok(exponent) = exponent.parse::<i64>() else {
        return Ok(TEXT_TYPE);
    };
    if (whole.is_empty() && fraction.is_empty()) || !digits.clone().all(|b| b.is_ascii_digit()) {
        return Ok(TEXT_TYPE);
    }
    let significant: Vec<u8> = digits.skip_while(|b| *b == b'0').collect();
    let zeros = significant.iter().rev().take_while(|b| **b == b'0').count();
    if significant.is_empty() {
        return Ok((1, 0));
    }
    let length = |n: usize| i64::try_from(n).unwrap_or(i64::MAX / 4);
    // The places after the point of the last digit that isn't 0.
    let places = length(fraction.len())
        .saturating_sub(length(zeros))
        .saturating_sub(exponent);
    let scale = places.max(0);
    let count = length(significant.len() - zeros)
        .saturating_add(scale.saturating_sub(places))
        .max(scale);
    match (u8::try_from(count), u8::try_from(scale)) {
        (Ok(p), Ok(s)) if p <= MAX_PRECISION => Ok((p, s)),
        _ => Err(sf(SfError::new(
            "001814",
            "22000",
            format!(
                "SQL compilation error: Invalid intermediate datatype: NUMBER({},{scale}).",
                count.saturating_add(1)
            ),
        ))),
    }
}

/// The expression column `i` of `plan` has as its own query wrote it, which an
/// integer literal's digits and a cast still show, before the engine casts it.
fn original(plan: &LogicalPlan, i: usize) -> (Expr, &DFSchema) {
    // The nodes a set operation's branch may have above its `SELECT` list
    // (`DISTINCT`, `ORDER BY`, `LIMIT`) keep the columns as they are.
    match plan {
        LogicalPlan::Distinct(Distinct::All(input)) => return original(input, i),
        LogicalPlan::Sort(Sort { input, .. }) | LogicalPlan::Limit(Limit { input, .. }) => {
            return original(input, i);
        }
        _ => {}
    }
    if let LogicalPlan::Projection(p) = plan
        && let Some(expr) = p.expr.get(i)
    {
        let expr = match expr {
            Expr::Alias(alias) => alias.expr.as_ref(),
            other => other,
        };
        return (expr.clone(), p.input.schema());
    }
    let (qualifier, field) = plan.schema().qualified_field(i);
    let column = Expr::Column(Column::new(qualifier.cloned(), field.name()));
    (column, plan.schema())
}

/// `plan` with each chain of unions that mixes strings with numbers in a column
/// as one union.
pub(crate) fn flatten(plan: LogicalPlan) -> Result<LogicalPlan> {
    plan.transform_up_with_subqueries(|node| {
        let LogicalPlan::Union(union) = node else {
            return Ok(Transformed::no(node));
        };
        let nested = |p: &Arc<LogicalPlan>| matches!(p.as_ref(), LogicalPlan::Union(_));
        if !union.inputs.iter().any(nested) {
            return Ok(Transformed::no(LogicalPlan::Union(union)));
        }
        let mut leaves = Vec::new();
        for input in &union.inputs {
            match input.as_ref() {
                LogicalPlan::Union(inner) => leaves.extend(inner.inputs.iter().cloned()),
                _ => leaves.push(Arc::clone(input)),
            }
        }
        if !mixed(&leaves) {
            return Ok(Transformed::no(LogicalPlan::Union(union)));
        }
        Union::try_new_with_loose_types(leaves).map(|u| Transformed::yes(LogicalPlan::Union(u)))
    })
    .map(|t| t.data)
}

fn was_text() -> FieldMetadata {
    FieldMetadata::from(BTreeMap::from([(WAS_TEXT.to_string(), String::new())]))
}

/// Whether `expr` is a column that was planned as a string and is now a number.
fn retyped(expr: &Expr, schema: &DFSchema) -> bool {
    let Expr::Column(column) = expr else {
        return false;
    };
    schema
        .qualified_field_from_column(column)
        .is_ok_and(|(_, f)| f.metadata().contains_key(WAS_TEXT) && !f.data_type().is_string())
}

fn read_as_text(expr: &mut Expr, schema: &DFSchema) -> bool {
    let found = retyped(expr, schema);
    if found {
        *expr = cast(std::mem::take(expr), DataType::Utf8);
    }
    found
}

/// `expr` with each retyped column that it reads as a string cast back to one.
/// Comparisons, arithmetic, sorting, grouping and `COUNT`, `SUM`, `AVG`, `MIN`
/// and `MAX` take the number.
fn text_uses(mut expr: Expr, schema: &DFSchema) -> Result<Transformed<Expr>> {
    let mut changed = false;
    match &mut expr {
        Expr::ScalarFunction(f) => {
            for arg in &mut f.args {
                changed |= read_as_text(arg, schema);
            }
        }
        Expr::AggregateFunction(f) => match f.func.name() {
            "count" | "sum" | "avg" => {}
            // The result is the number too, so it carries the mark on.
            "min" | "max" => {
                if f.params.args.iter().any(|a| retyped(a, schema)) {
                    let name = expr.schema_name().to_string();
                    let expr = expr.alias_with_metadata(name, Some(was_text()));
                    return Ok(Transformed::yes(expr));
                }
            }
            _ => {
                for arg in &mut f.params.args {
                    changed |= read_as_text(arg, schema);
                }
            }
        },
        Expr::Like(like) | Expr::SimilarTo(like) => {
            changed |= read_as_text(&mut like.expr, schema);
        }
        Expr::BinaryExpr(b) if b.op == Operator::StringConcat => {
            changed |= read_as_text(&mut b.left, schema);
            changed |= read_as_text(&mut b.right, schema);
        }
        _ => {}
    }
    Ok(Transformed::new_transformed(expr, changed))
}

/// `node`, over inputs already typed, with the uses of its [`WAS_TEXT`] columns
/// that need a string given one. It comes before the node's schema is built
/// again, which fails for a string function over a number.
pub(crate) fn as_texts(node: LogicalPlan) -> Result<LogicalPlan> {
    let schema = input_schema(&node)?;
    if !(schema.fields().iter()).any(|f| f.metadata().contains_key(WAS_TEXT)) {
        return Ok(node);
    }
    map_named(node, |e| e.transform_up(|e| text_uses(e, &schema))).map(|t| t.data)
}

/// Whether a column has a string in one branch and a number in another.
fn mixed(branches: &[Arc<LogicalPlan>]) -> bool {
    let columns = branches.first().map_or(0, |p| p.schema().fields().len());
    (0..columns).any(|i| {
        let (mut text, mut number) = (false, false);
        for plan in branches {
            let (expr, schema) = original(plan, i);
            match branch(&expr, schema) {
                Branch::Literal(_) | Branch::Text => text = true,
                Branch::Number(_) | Branch::Float => number = true,
                Branch::Null | Branch::Other => {}
            }
        }
        text && number
    })
}

/// `plan` with each column that has a target cast to it.
fn cast_columns(plan: Arc<LogicalPlan>, targets: &[Option<Target>]) -> Result<Arc<LogicalPlan>> {
    let exprs = plan
        .schema()
        .iter()
        .zip(targets)
        .map(|((qualifier, field), target)| {
            let column = Expr::Column(Column::new(qualifier.cloned(), field.name()));
            let expr = match target {
                Some(t) if field.data_type() != &t.to => cast(column, t.to.clone()),
                _ => column,
            };
            let mark = target.as_ref().filter(|t| t.texts).map(|_| was_text());
            expr.alias_qualified_with_metadata(qualifier.cloned(), field.name(), mark)
        })
        .collect();
    Ok(Arc::new(LogicalPlan::Projection(Projection::try_new(
        exprs, plan,
    )?)))
}
