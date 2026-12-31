//! The argument checks of functions whose call nothing asks the type of.
//!
//! A function here refuses its arguments when the engine asks for the type of
//! the call. The engine doesn't ask where the type of what holds the call
//! doesn't follow from it, as in `f(x) IS NULL`, so the check didn't run and
//! the statement returned rows. Snowflake refuses the arguments wherever the
//! call stands (#1630).

use std::sync::Arc;

use datafusion::common::tree_node::{TreeNode, TreeNodeRecursion};
use datafusion::common::{DFSchema, DFSchemaRef};
use datafusion::error::Result;
use datafusion::logical_expr::{Expr, ExprSchemable, LogicalPlan};

/// Fails with the refusal of the first function of `plan` that has one.
///
/// Typing an expression types what its type follows from, so only the whole
/// expression is typed, and the parts of what holds them otherwise. Typing
/// every call instead takes the square of a long chain's length.
///
/// Only snowmock's own refusals count: the engine can't type every
/// expression away from where it planned it, such as a lambda's body.
pub(crate) fn check(plan: &LogicalPlan) -> Result<()> {
    plan.apply_with_subqueries(|node| {
        let schema = read_by(node);
        let typed = |e: &Expr| match e.get_type(schema.as_ref()) {
            Err(error) if crate::now::sf_cause(&error).is_some() => Err(error),
            _ => Ok(TreeNodeRecursion::Continue),
        };
        node.apply_expressions(|expr| {
            typed(expr)?;
            expr.apply(|holder| {
                if matches!(
                    holder,
                    Expr::ScalarFunction(_) | Expr::BinaryExpr(_) | Expr::Alias(_)
                ) {
                    Ok(TreeNodeRecursion::Continue)
                } else {
                    holder.apply_children(&typed)
                }
            })
        })
    })?;
    Ok(())
}

/// The columns that the expressions of `node` read: those of what it reads,
/// or its own where it reads nothing.
fn read_by(node: &LogicalPlan) -> DFSchemaRef {
    let inputs = node.inputs();
    let Some((first, rest)) = inputs.split_first() else {
        return Arc::clone(node.schema());
    };
    let mut schema = DFSchema::clone(first.schema());
    for input in rest {
        schema.merge(input.schema());
    }
    Arc::new(schema)
}
