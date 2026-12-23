//! Long conditions, grouped so that the engine takes time in proportion to their length.
//!
//! `snowmock-sql` groups a long `AND` or `OR` in halves and limits its length. The engine's
//! rules take the conditions apart and join them again one by one, as a tree as deep as
//! there are conditions. Rules that look at the whole of each part then take time that
//! grows with the square of their number, so this module groups them again.

use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::error::Result;
use datafusion::logical_expr::utils::split_binary_owned;
use datafusion::logical_expr::{Expr, LogicalPlan, Operator, binary_expr};

/// The conditions from which an `AND` or `OR` is grouped in halves, as in `snowmock-sql`.
/// Shorter ones stay as the engine groups them.
pub(crate) const LONG: usize = 500;

/// `conditions` joined by `op` (`AND` or `OR`), grouped in halves.
pub(crate) fn balanced(mut conditions: Vec<Expr>, op: Operator) -> Option<Expr> {
    while conditions.len() > 1 {
        let mut rest = conditions.into_iter();
        let mut pairs = Vec::with_capacity(rest.len().div_ceil(2));
        while let Some(left) = rest.next() {
            pairs.push(match rest.next() {
                Some(right) => binary_expr(left, op, right),
                None => left,
            });
        }
        conditions = pairs;
    }
    conditions.pop()
}

/// `node`, a filter, join or table scan, with its long conditions [`balanced`] again: the
/// engine's rules split and join them. Not of other nodes, as an expression in a
/// select list can be named after its text. Without the nodes below it.
pub(crate) fn balance(node: LogicalPlan) -> Result<Transformed<LogicalPlan>> {
    if !matches!(
        node,
        LogicalPlan::Filter(_) | LogicalPlan::Join(_) | LogicalPlan::TableScan(_)
    ) {
        return Ok(Transformed::no(node));
    }
    node.map_expressions(|e| {
        e.transform_down(|e| match &e {
            Expr::BinaryExpr(b)
                if matches!(b.op, Operator::And | Operator::Or) && is_long(&e, b.op) =>
            {
                let op = b.op;
                let joined = balanced(split_binary_owned(e, op), op).unwrap_or_default();
                Ok(Transformed::yes(joined))
            }
            _ => Ok(Transformed::no(e)),
        })
    })
}

/// Whether `expr` has at least [`LONG`] conditions joined by `op` from left to right.
fn is_long(mut expr: &Expr, op: Operator) -> bool {
    let mut count = 1;
    while let Expr::BinaryExpr(b) = expr
        && b.op == op
        && count < LONG
    {
        count += 1;
        expr = &b.left;
    }
    count >= LONG
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use datafusion::common::tree_node::TreeNodeRecursion;
    use datafusion::logical_expr::utils::{conjunction, disjunction};
    use datafusion::logical_expr::{LogicalPlanBuilder, col, lit};
    use snowmock_core::stack::on_deep_stack;

    use super::*;

    fn conditions(count: i64) -> Vec<Expr> {
        (0..count).map(|i| col("column1").not_eq(lit(i))).collect()
    }

    fn depth(expr: &Expr) -> usize {
        let mut below = 0;
        expr.apply_children(|e| {
            below = below.max(depth(e));
            Ok(TreeNodeRecursion::Continue)
        })
        .unwrap();
        below + 1
    }

    #[test]
    fn halves_keep_the_order() {
        for count in [1, 2, 3, 7, 64, 1000] {
            let joined = balanced(conditions(count), Operator::Or).unwrap();
            assert!(depth(&joined) <= 12, "{count}");
            assert_eq!(
                split_binary_owned(joined, Operator::Or),
                conditions(count),
                "{count}"
            );
        }
        assert_eq!(balanced(Vec::new(), Operator::And), None);
    }

    #[test]
    fn only_long_conditions_of_filters_are_grouped_again() {
        on_deep_stack(group_long_conditions).unwrap();
    }

    fn group_long_conditions() {
        let values = || LogicalPlanBuilder::values(vec![vec![lit(1_i64)]]).unwrap();
        let filter = |e: Expr| values().filter(e).unwrap().build().unwrap();
        let short = filter(conjunction(conditions(499)).unwrap());
        assert!(!balance(short).unwrap().transformed);

        for join in [conjunction, disjunction] {
            let long = balance(filter(join(conditions(500)).unwrap())).unwrap();
            assert!(long.transformed);
            let LogicalPlan::Filter(long) = long.data else {
                panic!("not a filter")
            };
            assert!(depth(&long.predicate) <= 12);
        }

        // Its text can be the column's name.
        let item = disjunction(conditions(500)).unwrap();
        let select = values().project([item]).unwrap().build().unwrap();
        assert!(!balance(select).unwrap().transformed);
    }
}
