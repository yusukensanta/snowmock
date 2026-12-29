//! The engine puts the windows with one sort key into one node and then needs
//! them to keep one. A rewrite of one window's key, ours or its own (the one that
//! computes a common expression once), leaves a node with two, which it panics
//! on (#1283). So such a node becomes one for each key.
//!
//! It panics too on a `RANGE` frame whose start can be behind its end for a row,
//! which an offset below zero makes, or months beside days. Those are refused
//! here, where every interval has been read as the engine reads it.

use std::sync::Arc;

use arrow::datatypes::IntervalMonthDayNano;
use datafusion::common::tree_node::Transformed;
use datafusion::common::{Column, ScalarValue};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::expr::WindowFunction;
use datafusion::logical_expr::{
    Expr, LogicalPlan, Projection, Window, WindowFrame, WindowFrameBound, WindowFrameUnits,
};
use datafusion::optimizer::{ApplyOrder, OptimizerConfig, OptimizerRule};
use snowmock_core::SfError;

use crate::date_trunc::days_from_civil;

#[derive(Debug)]
pub(crate) struct Rule;

impl OptimizerRule for Rule {
    fn name(&self) -> &'static str {
        "snowmock_window_sorts"
    }

    fn apply_order(&self) -> Option<ApplyOrder> {
        Some(ApplyOrder::BottomUp)
    }

    fn rewrite(
        &self,
        plan: LogicalPlan,
        _config: &dyn OptimizerConfig,
    ) -> Result<Transformed<LogicalPlan>> {
        if let LogicalPlan::Window(node) = &plan {
            for expr in &node.window_expr {
                if let Some(call) = window(expr) {
                    check(&call.params.window_frame)?;
                }
            }
        }
        split(plan)
    }
}

const DAY: i128 = 86_400_000_000_000;

/// The shortest and the longest that `months` months can be, in days, wherever they
/// begin. A day that a month doesn't have counts as its last one.
fn month_days(months: i64) -> (i64, i64) {
    if months < 0 {
        let (shortest, longest) = month_days(-months);
        return (-longest, -shortest);
    }
    // The first day of the month that is `n` after January 2000, and how many it has.
    let month = |n: i64| {
        let first = |n: i64| days_from_civil(2000 + n / 12, 1 + n % 12, 1);
        (first(n), first(n + 1) - first(n))
    };
    // The calendar begins again after 400 years.
    let (cycles, months) = (months / 4800, months % 4800);
    let (mut shortest, mut longest) = (i64::MAX, 0);
    for start in 0..4800 {
        let ((from, from_length), (to, to_length)) = (month(start), month(start + months));
        for day in 28..=31 {
            let days = to + to_length.min(day) - from - from_length.min(day);
            (shortest, longest) = (shortest.min(days), longest.max(days));
        }
    }
    (shortest + cycles * 146_097, longest + cycles * 146_097)
}

/// The shortest and the longest that `far` can be beyond `near`, in nanoseconds:
/// a month has 28 to 31 days, and the same months on both sides cancel out.
/// `None` for offsets that aren't both intervals, or both counts.
fn beyond(far: &ScalarValue, near: &ScalarValue) -> Option<(i128, i128)> {
    use ScalarValue::{Decimal128, IntervalMonthDayNano};
    match (far, near) {
        (Decimal128(Some(far), _, _), Decimal128(Some(near), _, _)) => {
            let more = far - near;
            Some((more, more))
        }
        (IntervalMonthDayNano(Some(far)), IntervalMonthDayNano(Some(near))) => {
            let rest = (i128::from(far.days) - i128::from(near.days)) * DAY
                + i128::from(far.nanoseconds)
                - i128::from(near.nanoseconds);
            let (shortest, longest) = month_days(i64::from(far.months) - i64::from(near.months));
            let nanos = |days: i64| i128::from(days) * DAY + rest;
            Some((nanos(shortest), nanos(longest)))
        }
        _ => None,
    }
}

/// How far from the row an offset can be, as [`beyond`].
fn lengths(value: &ScalarValue) -> Option<(i128, i128)> {
    let zero = match value {
        ScalarValue::Decimal128(_, precision, scale) => {
            ScalarValue::Decimal128(Some(0), *precision, *scale)
        }
        ScalarValue::IntervalMonthDayNano(_) => {
            ScalarValue::IntervalMonthDayNano(Some(IntervalMonthDayNano::ZERO))
        }
        _ => return None,
    };
    beyond(value, &zero)
}

/// Fails for a frame that the engine can't compute.
fn check(frame: &WindowFrame) -> Result<()> {
    use WindowFrameBound::{CurrentRow, Following, Preceding};
    if frame.units != WindowFrameUnits::Range {
        return Ok(());
    }
    let offset = |bound: &WindowFrameBound| match bound {
        Preceding(v) | Following(v) => lengths(v),
        CurrentRow => None,
    };
    let refused = |error| Err(DataFusionError::External(Box::new(error)));
    for (shortest, longest) in [offset(&frame.start_bound), offset(&frame.end_bound)]
        .into_iter()
        .flatten()
    {
        if longest < 0 {
            return refused(SfError::new(
                "010055",
                "42601",
                "SQL compilation error:\nInvalid interval frame: an offset below zero has an \
                 invalid interval frame range.",
            ));
        }
        if shortest < 0 {
            return refused(SfError::not_supported(
                "a RANGE offset that is below zero in some months only",
            ));
        }
    }
    // Two offsets to the same side: the start has to be the farther one before
    // the row, and the nearer one after it, in every month.
    let behind = match (&frame.start_bound, &frame.end_bound) {
        (Preceding(far), Preceding(near)) | (Following(near), Following(far)) => {
            beyond(far, near).is_some_and(|(shortest, _)| shortest < 0)
        }
        _ => false,
    };
    if behind {
        return refused(SfError::not_supported(
            "a RANGE frame whose start can be behind its end",
        ));
    }
    Ok(())
}

/// The window of `expr`, below any alias.
fn window(expr: &Expr) -> Option<&WindowFunction> {
    match expr {
        Expr::Alias(alias) => window(&alias.expr),
        Expr::WindowFunction(call) => Some(call),
        _ => None,
    }
}

fn split(plan: LogicalPlan) -> Result<Transformed<LogicalPlan>> {
    let LogicalPlan::Window(node) = &plan else {
        return Ok(Transformed::no(plan));
    };
    let mut keys = Vec::new();
    // The places of the windows that sort alike.
    let mut alike: Vec<Vec<usize>> = Vec::new();
    for (place, expr) in node.window_expr.iter().enumerate() {
        let key = window(expr).map(|w| (&w.params.partition_by, &w.params.order_by));
        if let Some(found) = keys.iter().position(|k| *k == key) {
            alike[found].push(place);
        } else {
            keys.push(key);
            alike.push(vec![place]);
        }
    }
    if alike.len() < 2 {
        return Ok(Transformed::no(plan));
    }
    let mut out = node.input.as_ref().clone();
    for places in &alike {
        let exprs = places
            .iter()
            .map(|&p| node.window_expr[p].clone())
            .collect();
        out = LogicalPlan::Window(Window::try_new(exprs, Arc::new(out))?);
    }
    // The columns in the order that they had.
    let inputs = node.input.schema().fields().len();
    let mut columns: Vec<Expr> = (0..inputs)
        .map(|i| Expr::Column(Column::from(node.schema.qualified_field(i))))
        .collect();
    for place in 0..node.window_expr.len() {
        let field = node.schema.qualified_field(inputs + place);
        columns.push(Expr::Column(Column::from(field)));
    }
    let projection = Projection::try_new_with_schema(columns, Arc::new(out), node.schema.clone())?;
    Ok(Transformed::yes(LogicalPlan::Projection(projection)))
}

#[cfg(test)]
mod tests {
    use super::month_days;

    #[test]
    fn months_have_the_days_that_a_calendar_can_give_them() {
        for (months, days) in [
            (0, (0, 0)),
            (1, (28, 31)),
            (2, (59, 62)),
            (3, (89, 92)),
            (12, (365, 366)),
            (-1, (-31, -28)),
            (48, (1460, 1461)),
            (4800, (146_097, 146_097)),
            (4801, (146_125, 146_128)),
        ] {
            assert_eq!(month_days(months), days, "{months}");
        }
    }
}
