//! Leaves out the columns of a `FLATTEN` that nothing reads.
//!
//! A `FLATTEN` is one list for each of its six columns, which are unnested side by
//! side ([`super::flatten`]), and the engine builds every list it unnests. `THIS`
//! has the input once for each element, so it takes time and memory with the square
//! of the input's size. After the engine has dropped what a query doesn't read from
//! its projections, a list that no expression names is replaced by a NULL, which
//! gives as many NULLs as the other lists have values.

use std::collections::BTreeSet;
use std::sync::Arc;

use datafusion::common::ScalarValue;
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::error::Result;
use datafusion::logical_expr::{Expr, ExprSchemable, LogicalPlan, Projection, Unnest};
use datafusion::optimizer::{OptimizerConfig, OptimizerRule};

use super::flatten::FLATTEN;

/// The rule, which looks at the whole plan at once.
#[derive(Debug)]
pub(crate) struct LeaveOutUnread;

impl OptimizerRule for LeaveOutUnread {
    fn name(&self) -> &'static str {
        "snowmock_leave_out_unread_flatten_columns"
    }

    fn rewrite(
        &self,
        plan: LogicalPlan,
        _config: &dyn OptimizerConfig,
    ) -> Result<Transformed<LogicalPlan>> {
        let read = names_read(&plan)?;
        plan.transform_up_with_subqueries(|node| match node {
            LogicalPlan::Unnest(unnest) => without(unnest, &read),
            other => Ok(Transformed::no(other)),
        })
    }
}

/// The names of the columns that an expression of `plan` reads, or that it gives.
fn names_read(plan: &LogicalPlan) -> Result<BTreeSet<String>> {
    let mut read: BTreeSet<String> = plan
        .schema()
        .columns()
        .into_iter()
        .map(|c| c.name)
        .collect();
    plan.apply_with_subqueries(|node| {
        // An unnest names every list that it takes apart.
        if !matches!(node, LogicalPlan::Unnest(_)) {
            node.apply_expressions(|expr| {
                expr.apply(|e| {
                    if let Expr::Column(column) | Expr::OuterReferenceColumn(_, column) = e {
                        read.insert(column.name.clone());
                    }
                    Ok(TreeNodeRecursion::Continue)
                })
            })?;
        }
        Ok(TreeNodeRecursion::Continue)
    })?;
    Ok(read)
}

/// `unnest` with a NULL for each list of a `FLATTEN` below it whose column isn't in
/// `read`.
fn without(mut unnest: Unnest, read: &BTreeSet<String>) -> Result<Transformed<LogicalPlan>> {
    // The places in the input of the lists whose columns are read.
    let outputs = unnest.schema.columns();
    let is_read = |at: usize| {
        let mut made = (unnest.dependency_indices.iter()).zip(&outputs);
        made.any(|(from, column)| *from == at && read.contains(&column.name))
    };
    let LogicalPlan::Projection(projection) = unnest.input.as_ref() else {
        return Ok(Transformed::no(LogicalPlan::Unnest(unnest)));
    };
    let is_left_out = |(at, expr): (usize, &Expr)| {
        let Expr::Alias(alias) = expr else {
            return false;
        };
        matches!(&*alias.expr, Expr::ScalarFunction(f) if f.func.name() == FLATTEN
            // `SEQ` counts the inputs, and gives the other lists their length.
            && !matches!(f.args.last(), Some(Expr::Literal(column, _))
                if column.try_as_str().flatten() == Some("SEQ")))
            && !is_read(at)
    };
    if !projection.expr.iter().enumerate().any(is_left_out) {
        return Ok(Transformed::no(LogicalPlan::Unnest(unnest)));
    }
    let mut exprs = Vec::with_capacity(projection.expr.len());
    for (at, expr) in projection.expr.iter().enumerate() {
        exprs.push(match expr {
            Expr::Alias(alias) if is_left_out((at, expr)) => {
                let ty = expr.get_type(projection.input.schema())?;
                let null = Expr::Literal(ScalarValue::try_from(&ty)?, None);
                null.alias_qualified(alias.relation.clone(), alias.name.clone())
            }
            other => other.clone(),
        });
    }
    let input = Projection::try_new(exprs, Arc::clone(&projection.input))?;
    unnest.input = Arc::new(LogicalPlan::Projection(input));
    Ok(Transformed::yes(LogicalPlan::Unnest(unnest)))
}
