//! Long conditions, grouped so that the engine takes time in proportion to their length.
//!
//! `snowmock-sql` groups a long `AND` or `OR` in halves and limits its length. The engine's
//! rules take the conditions apart and join them again one by one, as a tree as deep as
//! there are conditions. Rules that look at the whole of each part then take time that
//! grows with the square of their number, so this module groups them again.

use datafusion::common::DFSchema;
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::error::Result;
use datafusion::logical_expr::utils::split_binary_owned;
use datafusion::logical_expr::{Expr, LogicalPlan, Operator, binary_expr};

use crate::guard::can_fail;
use crate::ltz::{input_schema, map_named};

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
    if !drops_rows(&node) {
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

/// `node` with its conditions that can fail evaluated where those before them decide less
/// than a whole batch, as if nothing had been grouped.
///
/// The engine evaluates the right side of an `AND` or `OR` only if the left side leaves
/// something to decide. In `s = 'x' OR … OR s <> 'x' OR s::int > 5` that keeps the
/// conversion from reading `x`, but not if it is in a half of its own. So a condition that
/// can fail gets all that come before it on its left. Those of a filter are guarded for
/// each row ([`crate::guard`]), except inside other expressions.
pub(crate) fn keep_order(node: LogicalPlan) -> Result<Transformed<LogicalPlan>> {
    let mut any = false;
    node.apply_expressions(|e| {
        any = any || e.exists(|e| Ok(is_grouped(e)))?;
        Ok(TreeNodeRecursion::Continue)
    })?;
    if !any {
        return Ok(Transformed::no(node));
    }
    let schema = input_schema(&node)?;
    let filters = drops_rows(&node);
    map_named(node, |e| {
        let mut left = LONG;
        if filters {
            in_conditions(e, &mut |e| in_order(e, &schema, &mut left))
        } else {
            in_order(e, &schema, &mut left)
        }
    })
}

/// `f` over the conditions that `expr` joins with `AND` and `OR`.
fn in_conditions(
    expr: Expr,
    f: &mut impl FnMut(Expr) -> Result<Transformed<Expr>>,
) -> Result<Transformed<Expr>> {
    match &expr {
        Expr::BinaryExpr(b) if matches!(b.op, Operator::And | Operator::Or) => {
            expr.map_children(|e| in_conditions(e, f))
        }
        _ => f(expr),
    }
}

/// [`keep_order`] of an expression. Each condition that can fail adds a level or two, of
/// which `left` says how many more there may be. Chains with more stay as they are.
fn in_order(expr: Expr, schema: &DFSchema, left: &mut usize) -> Result<Transformed<Expr>> {
    let Expr::BinaryExpr(b) = &expr else {
        return expr.map_children(|e| in_order(e, schema, left));
    };
    let op = b.op;
    if !is_grouped(&expr) {
        return expr.map_children(|e| in_order(e, schema, left));
    }
    let conditions = split_binary_owned(expr.clone(), op);
    let fail: Vec<bool> = conditions.iter().map(|e| can_fail(e, schema)).collect();
    let count = fail.iter().filter(|fails| **fails).count();
    if count == 0 || count > *left {
        return Ok(Transformed::no(expr));
    }
    *left -= count;
    let mut before = None;
    let mut others = Vec::new();
    for (condition, fails) in conditions.into_iter().zip(fail) {
        if fails {
            let condition = in_order(condition, schema, left)?.data;
            before = join(before, balanced(std::mem::take(&mut others), op), op);
            before = join(before, Some(condition), op);
        } else {
            others.push(condition);
        }
    }
    let ordered = join(before, balanced(others, op), op);
    Ok(Transformed::yes(ordered.unwrap_or(expr)))
}

fn join(left: Option<Expr>, right: Option<Expr>, op: Operator) -> Option<Expr> {
    match (left, right) {
        (Some(left), Some(right)) => Some(binary_expr(left, op, right)),
        (left, right) => left.or(right),
    }
}

/// Whether `expr` is an `AND` or `OR` whose right side is one of the same kind.
fn is_grouped(expr: &Expr) -> bool {
    let Expr::BinaryExpr(b) = expr else {
        return false;
    };
    matches!(b.op, Operator::And | Operator::Or)
        && matches!(b.right.as_ref(), Expr::BinaryExpr(right) if right.op == b.op)
}

/// Whether `node` drops rows by its conditions.
fn drops_rows(node: &LogicalPlan) -> bool {
    matches!(
        node,
        LogicalPlan::Filter(_) | LogicalPlan::Join(_) | LogicalPlan::TableScan(_)
    )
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
    fn a_condition_that_can_fail_comes_after_all_before_it() {
        on_deep_stack(order_conditions).unwrap();
    }

    fn order_conditions() {
        let fails = |i: i64| (lit(100) / col("column1")).eq(lit(i));
        let select = |conditions: Vec<Expr>| {
            let item = balanced(conditions, Operator::Or).unwrap();
            let values = LogicalPlanBuilder::values(vec![vec![lit(1_i64)]]).unwrap();
            values.project([item]).unwrap().build().unwrap()
        };
        let mut some = conditions(1000);
        some.insert(300, fails(1));
        some.insert(700, fails(2));
        let select_some = select(some.clone());
        let ordered = keep_order(select_some.clone()).unwrap();
        assert!(ordered.transformed);
        let item = ordered.data.expressions().remove(0).unalias();
        assert_eq!(split_binary_owned(item.clone(), Operator::Or), some);
        assert!(depth(&item) <= 20);
        // Its left side is all that comes before the last one that can fail.
        let Expr::BinaryExpr(all) = item else {
            panic!("not an OR")
        };
        let Expr::BinaryExpr(to_last) = *all.left else {
            panic!("not an OR")
        };
        assert_eq!(*to_last.right, fails(2));
        assert_eq!(
            split_binary_owned(*to_last.left, Operator::Or),
            some[..700].to_vec()
        );
        // The column keeps its name.
        assert_eq!(ordered.data.schema(), select_some.schema());

        assert!(!keep_order(select(conditions(1000))).unwrap().transformed);
        let many = select((0..1000).map(fails).collect());
        assert!(!keep_order(many).unwrap().transformed);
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
