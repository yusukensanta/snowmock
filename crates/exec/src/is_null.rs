//! `IS [NOT] NULL` of what can fail.
//!
//! The engine answers it for an expression that is declared NOT NULL without
//! computing the expression, so a bad pattern, number or text failed nothing
//! over NOT NULL columns (#599). Snowflake fails (recorded 2026-12-26).

use std::sync::Arc;

use datafusion::common::DFSchema;
use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::error::Result;
use datafusion::logical_expr::{Expr, ExprSchemable, LogicalPlan, ScalarUDF, lit};

use crate::{branches, guard, ltz, outer_refs};

/// `plan` with each such expression declared nullable.
pub(crate) fn rewrite(plan: LogicalPlan) -> Result<LogicalPlan> {
    let nullable = Arc::new(branches::nullable());
    outer_refs::transform_up(plan, |node| {
        let schema = ltz::input_schema(&node)?;
        ltz::map_named(node, |e| {
            e.transform_up(|e| Ok(kept(e, &schema, &nullable)))
        })
    })
    .map(|t| t.data)
}

fn kept(expr: Expr, schema: &DFSchema, nullable: &Arc<ScalarUDF>) -> Transformed<Expr> {
    let (Expr::IsNull(value) | Expr::IsNotNull(value)) = &expr else {
        return Transformed::no(expr);
    };
    // What has no type here, the engine refuses itself.
    let folded = value.nullable(schema).is_ok_and(|nullable| !nullable);
    if !folded || guard::never_fails(value, schema) {
        return Transformed::no(expr);
    }
    let wrap = |value: Box<Expr>| Box::new(nullable.call(vec![*value, lit(true)]));
    match expr {
        Expr::IsNull(value) => Transformed::yes(Expr::IsNull(wrap(value))),
        Expr::IsNotNull(value) => Transformed::yes(Expr::IsNotNull(wrap(value))),
        expr => Transformed::no(expr),
    }
}
