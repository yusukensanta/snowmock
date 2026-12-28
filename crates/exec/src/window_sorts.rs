//! The engine puts the windows with one sort key into one node and then needs
//! them to keep one. A rewrite of one window's key, ours or its own (the one that
//! computes a common expression once), leaves a node with two, which it panics
//! on (#1283). So such a node becomes one for each key.

use std::sync::Arc;

use datafusion::common::Column;
use datafusion::common::tree_node::Transformed;
use datafusion::error::Result;
use datafusion::logical_expr::expr::WindowFunction;
use datafusion::logical_expr::{Expr, LogicalPlan, Projection, Window};
use datafusion::optimizer::{ApplyOrder, OptimizerConfig, OptimizerRule};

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
        split(plan)
    }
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
