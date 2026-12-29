//! The engine puts the windows with one sort key into one node and then needs
//! them to keep one. A rewrite of one window's key, ours or its own (the one that
//! computes a common expression once), leaves a node with two, which it panics
//! on (#1283). So such a node becomes one for each key.
//!
//! It panics too on a `RANGE` frame whose start can be behind its end for a row,
//! which an offset below zero makes, or months beside days. Those are refused
//! here, where every interval has been read as the engine reads it.

use std::sync::Arc;

use datafusion::common::tree_node::Transformed;
use datafusion::common::{Column, ScalarValue};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::expr::WindowFunction;
use datafusion::logical_expr::{
    Expr, LogicalPlan, Projection, Window, WindowFrame, WindowFrameBound, WindowFrameUnits,
};
use datafusion::optimizer::{ApplyOrder, OptimizerConfig, OptimizerRule};
use snowmock_core::SfError;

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

/// An offset as its months and the nanoseconds of the rest. `None` for one that
/// is no interval or count.
fn parts(value: &ScalarValue) -> Option<(i128, i128)> {
    match value {
        ScalarValue::Decimal128(Some(nanos), _, _) => Some((0, *nanos)),
        ScalarValue::IntervalMonthDayNano(Some(interval)) => {
            let rest = i128::from(interval.days) * DAY + i128::from(interval.nanoseconds);
            Some((i128::from(interval.months), rest))
        }
        _ => None,
    }
}

/// The fewest and the most days that `months` months in a row can have.
fn days(months: i128) -> (i128, i128) {
    const FEWEST: [i128; 12] = [0, 28, 59, 89, 120, 150, 181, 212, 242, 273, 303, 334];
    const MOST: [i128; 12] = [0, 31, 62, 92, 123, 153, 184, 215, 245, 276, 306, 337];
    let count = months.abs();
    let (years, left) = (count / 12, usize::try_from(count % 12).unwrap_or(0));
    let (fewest, most) = (years * 365 + FEWEST[left], years * 366 + MOST[left]);
    if months < 0 {
        (-most, -fewest)
    } else {
        (fewest, most)
    }
}

/// The shortest and the longest that an offset can be, in nanoseconds.
fn span((months, rest): (i128, i128)) -> (i128, i128) {
    let (fewest, most) = days(months);
    (fewest * DAY + rest, most * DAY + rest)
}

/// Fails for a frame that the engine can't compute.
fn check(frame: &WindowFrame) -> Result<()> {
    use WindowFrameBound::{CurrentRow, Following, Preceding};
    if frame.units != WindowFrameUnits::Range {
        return Ok(());
    }
    let offset = |bound: &WindowFrameBound| match bound {
        Preceding(v) | Following(v) => parts(v),
        CurrentRow => None,
    };
    let refused = |error| Err(DataFusionError::External(Box::new(error)));
    for (shortest, longest) in [offset(&frame.start_bound), offset(&frame.end_bound)]
        .into_iter()
        .flatten()
        .map(span)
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
    // Two offsets to the same side: what parts them can't be below zero in any
    // month. The months that both have are the same ones.
    let apart = match (&frame.start_bound, &frame.end_bound) {
        (Preceding(start), Preceding(end)) => parts(start).zip(parts(end)),
        (Following(start), Following(end)) => parts(end).zip(parts(start)),
        _ => None,
    };
    if apart.is_some_and(|(far, near)| span((far.0 - near.0, far.1 - near.1)).0 < 0) {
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
