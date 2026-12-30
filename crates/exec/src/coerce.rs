//! Conversions the engine lacks or makes differently, added to a planned
//! statement.
//!
//! - A `NUMBER` cast to `BOOLEAN` is false for zero and true otherwise
//!   (recorded on Snowflake 2026-12-23); the engine has no such cast, so it
//!   goes through `FLOAT`.
//! - A `NUMBER` compared with a `FLOAT` is compared as a `FLOAT` (recorded on
//!   Snowflake 2026-12-23). The engine would take both to `DECIMAL(30,15)`,
//!   which fails for a large `FLOAT`.
//! - A text compared with a `NUMBER` is read exactly: a literal by its own
//!   digits, any other with five places or those of the number if it has more,
//!   as `NUMBER(18,s)` beside a literal and `NUMBER(38,s)` beside anything
//!   else (recorded 2026-12-28, #1237). The engine would round it to the
//!   number's scale, so `'1.6' = 1 + 1` was true.

use crate::typing::TypeOf as _;
use std::collections::HashMap;
use std::sync::Arc;

use arrow::datatypes::{DataType, Field};
use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::common::{Column, DFSchema};
use datafusion::error::Result;
use datafusion::logical_expr::expr::Cast;
use datafusion::logical_expr::{Expr, JoinConstraint, LogicalPlan, Operator, Projection, Subquery};

use crate::arith::{self, Operand, operand};
use crate::ltz::{input_schema, map_named};
use crate::{comparisons, mixed_texts};

/// Whether values of these types are numbers, some of them fixed-point and
/// some floating-point.
pub(crate) fn float_meets_number(types: &[DataType]) -> bool {
    types.iter().any(DataType::is_floating)
        && types.iter().any(|t| matches!(t, DataType::Decimal128(..)))
        && types.iter().all(|t| t.is_numeric() || *t == DataType::Null)
}

/// `values` cast to `FLOAT` where [`float_meets_number`] says so.
pub(crate) fn to_floats(values: &mut [&mut Expr], schema: &DFSchema) -> Result<bool> {
    let types = values
        .iter()
        .map(|v| v.type_of(schema))
        .collect::<Result<Vec<_>>>()?;
    if !float_meets_number(&types) {
        return Ok(false);
    }
    for (value, ty) in values.iter_mut().zip(types) {
        if ty != DataType::Float64 {
            float(value);
        }
    }
    Ok(true)
}

/// The name the column of a subquery has beside the outer row.
const SUBQUERY_COLUMN: &str = "\u{1f}subquery";

/// The places a text that isn't a literal is read with, at least.
const TEXT_SCALE: u8 = 5;
/// The digits it is read with beside a number literal, and beside any other.
const BESIDE_LITERAL: u8 = 18;
const BESIDE_VALUE: u8 = 38;

/// `values`, which are compared, with each text cast to a number if the others
/// are fixed-point ones ([`number_for_text`]).
fn texts_to_numbers(values: &mut [&mut Expr], schema: &DFSchema) -> Result<bool> {
    let mut texts = Vec::new();
    let (mut scale, mut literals, mut numbers) = (TEXT_SCALE, true, false);
    for (at, value) in values.iter().enumerate() {
        let ty = value.type_of(schema)?;
        if ty.is_string() {
            texts.push(at);
        } else if let Some(Operand::Number((_, s))) = operand(value, schema) {
            numbers = true;
            scale = scale.max(s);
            literals &= matches!(value, Expr::Literal(..));
        } else if ty != DataType::Null {
            return Ok(false);
        }
    }
    if !numbers || texts.is_empty() {
        return Ok(false);
    }
    for at in texts {
        if let Some(value) = values.get_mut(at) {
            let ty = number_for_text(value, scale, literals)?;
            **value = Expr::Cast(Cast::new(Box::new(std::mem::take(*value)), ty));
        }
    }
    Ok(true)
}

/// The type `text` is read as beside numbers of up to `scale` places.
pub(crate) fn number_for_text(text: &Expr, scale: u8, literals: bool) -> Result<DataType> {
    if let Some(fixed) = mixed_texts::digits(text) {
        return arith::decimal(fixed);
    }
    let precision = if literals && scale == TEXT_SCALE {
        BESIDE_LITERAL
    } else {
        BESIDE_VALUE
    };
    // A literal that writes no number fails when it is cast.
    arith::decimal((precision, scale.min(BESIDE_VALUE - 1)))
}

/// [`texts_to_numbers`] and then [`to_floats`].
fn compared(values: &mut [&mut Expr], schema: &DFSchema) -> Result<bool> {
    let numbers = texts_to_numbers(values, schema)?;
    Ok(to_floats(values, schema)? || numbers)
}

fn float(expr: &mut Expr) {
    *expr = Expr::Cast(Cast::new(Box::new(std::mem::take(expr)), DataType::Float64));
}

/// `plan` with the conversions added.
pub(crate) fn rewrite(plan: LogicalPlan) -> Result<LogicalPlan> {
    plan.transform_up_with_subqueries(|node| {
        let schema = input_schema(&node)?;
        let mut node = map_named(node, |e| e.transform_up(|e| coerce(e, &schema)))?;
        // A join's keys are pairs of expressions, compared with each other.
        if let LogicalPlan::Join(join) = &mut node.data {
            for (left, right) in &mut join.on {
                node.transformed |= compared(&mut [left, right], &schema)?;
            }
        }
        // As are an `ASOF` join's, and the values of its match condition.
        if let LogicalPlan::AsOfJoin(join) = &mut node.data {
            let mut cast = false;
            for (left, right) in &mut join.on {
                cast |= to_floats(&mut [left, right], &schema)?;
            }
            // The keys of `USING` have to be columns; the output is the same.
            if cast {
                join.join_constraint = JoinConstraint::On;
            }
            let matched = &mut join.match_condition;
            cast |= to_floats(&mut [&mut matched.left, &mut matched.right], &schema)?;
            node.transformed |= cast;
        }
        Ok(node)
    })
    .map(|t| t.data)
}

/// [`compared`] for the value of an `IN`, `ANY` or `ALL` and the column its
/// subquery gives.
fn subquery_compared(value: &mut Expr, subquery: &mut Subquery, schema: &DFSchema) -> Result<bool> {
    let plan = Arc::clone(&subquery.subquery);
    let mut columns = plan.schema().iter();
    let (Some((qualifier, field)), None) = (columns.next(), columns.next()) else {
        return Ok(false);
    };
    // The column is read beside the outer row under a name of its own: one of
    // the outer row may have its name, and would be taken for it.
    let stand_in = Column::from_name(SUBQUERY_COLUMN);
    let named = Field::new(
        SUBQUERY_COLUMN,
        field.data_type().clone(),
        field.is_nullable(),
    );
    let mut joined = schema.clone();
    joined.merge(&DFSchema::from_unqualified_fields(
        vec![named].into(),
        HashMap::new(),
    )?);
    let mut cast = Expr::Column(stand_in.clone());
    let changed = compared(&mut [value, &mut cast], &joined)?;
    if cast != Expr::Column(stand_in.clone()) {
        let column = Expr::Column(Column::new(qualifier.cloned(), field.name()));
        let cast = cast
            .transform_up(|e| {
                Ok(match e {
                    Expr::Column(c) if c == stand_in => Transformed::yes(column.clone()),
                    e => Transformed::no(e),
                })
            })?
            .data
            .alias_qualified(qualifier.cloned(), field.name());
        subquery.subquery = Arc::new(LogicalPlan::Projection(Projection::try_new(
            vec![cast],
            Arc::clone(&plan),
        )?));
    }
    Ok(changed)
}

fn coerce(mut expr: Expr, schema: &DFSchema) -> Result<Transformed<Expr>> {
    let through_float = |to: &DataType, from: &mut Expr| -> Result<bool> {
        let decimal = matches!(from.type_of(schema)?, DataType::Decimal128(..));
        if !decimal || *to != DataType::Boolean {
            return Ok(false);
        }
        float(from);
        Ok(true)
    };
    let changed = match &mut expr {
        Expr::Cast(c) => through_float(c.field.data_type(), &mut c.expr)?,
        Expr::TryCast(c) => through_float(c.field.data_type(), &mut c.expr)?,
        Expr::BinaryExpr(b)
            if b.op.supports_propagation() && !matches!(b.op, Operator::And | Operator::Or) =>
        {
            let values = &mut [b.left.as_mut(), b.right.as_mut()];
            if comparisons::is_comparison(b.op) {
                compared(values, schema)?
            } else {
                to_floats(values, schema)?
            }
        }
        Expr::Between(b) => compared(
            &mut [b.expr.as_mut(), b.low.as_mut(), b.high.as_mut()],
            schema,
        )?,
        Expr::InList(list) => {
            let mut values: Vec<&mut Expr> = std::iter::once(list.expr.as_mut())
                .chain(&mut list.list)
                .collect();
            compared(&mut values, schema)?
        }
        Expr::InSubquery(s) => subquery_compared(&mut s.expr, &mut s.subquery, schema)?,
        Expr::SetComparison(s) => subquery_compared(&mut s.expr, &mut s.subquery, schema)?,
        Expr::Case(case) => match &mut case.expr {
            Some(operand) => {
                let mut values: Vec<&mut Expr> = std::iter::once(operand.as_mut())
                    .chain(case.when_then_expr.iter_mut().map(|(w, _)| w.as_mut()))
                    .collect();
                compared(&mut values, schema)?
            }
            None => false,
        },
        _ => false,
    };
    Ok(if changed {
        Transformed::yes(expr)
    } else {
        Transformed::no(expr)
    })
}
