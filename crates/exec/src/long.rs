//! Long conditions, grouped so that the engine takes time in proportion to their length.
//!
//! `snowmock-sql` groups a long `AND` or `OR` in halves and limits its length. The engine's
//! rules take the conditions apart and join them again one by one, as a tree as deep as
//! there are conditions. Rules that look at the whole of each part then take time that
//! grows with the square of their number, so this module groups them again.

use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;

use datafusion::common::DFSchema;
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::error::Result;
use datafusion::logical_expr::simplify::SimplifyContext;
use datafusion::logical_expr::utils::split_binary_owned;
use datafusion::logical_expr::{BinaryExpr, Expr, LogicalPlan, Operator, binary_expr};
use datafusion::optimizer::optimizer::ApplyOrder;
use datafusion::optimizer::simplify_expressions::ExprSimplifier;
use datafusion::optimizer::{OptimizerConfig, OptimizerRule};

use crate::guard::can_fail;
use crate::ltz::{input_schema, map_named};

/// The conditions from which an `AND` or `OR` is grouped in halves, as in `snowmock-sql`.
/// Shorter ones stay as the engine groups them.
pub(crate) const LONG: usize = 500;

/// The conditions that can fail around and in a chain whose order is kept. Each is a level of
/// its tree, so there can be as many as other operators may be deep.
const IN_ORDER: usize = 1000;

/// `conditions` joined by `op` (`AND` or `OR`), grouped in halves as `snowmock-sql` does.
pub(crate) fn balanced(conditions: Vec<Expr>, op: Operator) -> Option<Expr> {
    let count = conditions.len();
    halves(&mut conditions.into_iter(), op, count)
}

/// The next `count` conditions, joined by `op`.
fn halves(conditions: &mut impl Iterator<Item = Expr>, op: Operator, count: usize) -> Option<Expr> {
    if count < 2 {
        return conditions.next();
    }
    let left = halves(conditions, op, count.div_ceil(2))?;
    let right = halves(conditions, op, count / 2)?;
    Some(binary_expr(left, op, right))
}

/// Whether `expr` is `count` conditions as [`halves`] joins them. Looks at the right side
/// first, which tells at once in what the engine has joined one by one.
fn is_balanced(expr: &Expr, op: Operator, count: usize) -> bool {
    match expr {
        Expr::BinaryExpr(b) if b.op == op => {
            count > 1
                && is_balanced(&b.right, op, count / 2)
                && is_balanced(&b.left, op, count.div_ceil(2))
        }
        _ => count == 1,
    }
}

/// `node`, a filter, join or table scan, with its long conditions [`balanced`] again: the
/// engine's rules split and join them. The engine tells by the form of a condition that a
/// scan already has it, and gives it a long one again, so this drops the repeated ones. Not
/// of other nodes, as an expression in a select list can be named after its text. Without
/// the nodes below it.
pub(crate) fn balance(node: LogicalPlan) -> Result<Transformed<LogicalPlan>> {
    if !drops_rows(&node) {
        return Ok(Transformed::no(node));
    }
    let mut node = node.map_expressions(|e| {
        e.transform_down(|e| match &e {
            Expr::BinaryExpr(b) if matches!(b.op, Operator::And | Operator::Or) => {
                let (op, count) = (b.op, length(&e, b.op));
                if count < LONG || is_balanced(&e, op, count) {
                    return Ok(Transformed::no(e));
                }
                let joined = balanced(split_binary_owned(e, op), op).unwrap_or_default();
                Ok(Transformed::yes(joined))
            }
            _ => Ok(Transformed::no(e)),
        })
    })?;
    if node.transformed
        && let LogicalPlan::TableScan(scan) = &mut node.data
    {
        let mut seen = HashSet::new();
        scan.filters.retain(|filter| seen.insert(filter.clone()));
    }
    Ok(node)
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
        if filters {
            in_conditions(e, &mut |e| in_order(e, &schema, IN_ORDER))
        } else {
            in_order(e, &schema, IN_ORDER)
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

/// [`keep_order`] of an expression. Each condition that can fail adds a level or two to those
/// around it, and `left` says how many more there may be. Chains with more stay as they are.
fn in_order(expr: Expr, schema: &DFSchema, left: usize) -> Result<Transformed<Expr>> {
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
    if count == 0 || count > left {
        return Ok(Transformed::no(expr));
    }
    let left = left - count;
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

/// Drops the repeated conditions of long chains, before the engine simplifies them.
///
/// The engine does that too, but only looks for a condition in what is joined to it on one
/// side, so in a chain that is grouped in halves it misses most. That matters outside a
/// filter: with `s::int = 7 OR n = 1 OR s::int = 7`, the second conversion can read rows that
/// an earlier condition decided, as the engine evaluates all rows once `n = 1` is NULL.
#[derive(Debug)]
pub(crate) struct DropRepeated;

impl OptimizerRule for DropRepeated {
    fn name(&self) -> &'static str {
        "snowmock_drop_repeated"
    }

    fn apply_order(&self) -> Option<ApplyOrder> {
        Some(ApplyOrder::BottomUp)
    }

    fn rewrite(
        &self,
        plan: LogicalPlan,
        config: &dyn OptimizerConfig,
    ) -> Result<Transformed<LogicalPlan>> {
        let mut any = false;
        plan.apply_expressions(|e| {
            any = any || is_long_grouped(e)?;
            Ok(TreeNodeRecursion::Continue)
        })?;
        if !any {
            return Ok(Transformed::no(plan));
        }
        let info = SimplifyContext::builder()
            .with_schema(Arc::new(input_schema(&plan)?))
            .with_config_options(config.options())
            .with_query_execution_start_time(config.query_execution_start_time())
            .build();
        let simplifier = ExprSimplifier::new(info);
        map_named(plan, |e| {
            if is_long_grouped(&e)? {
                without_repeated(e, &simplifier)
            } else {
                Ok(Transformed::no(e))
            }
        })
    }
}

/// Whether `expr` has at least [`LONG`] conditions in `AND`s and `OR`s, some in halves.
fn is_long_grouped(expr: &Expr) -> Result<bool> {
    let (mut count, mut grouped) = (0, false);
    expr.apply(|e| {
        if is_condition_of(e) {
            count += 1;
            grouped |= is_grouped(e);
        }
        Ok(TreeNodeRecursion::Continue)
    })?;
    Ok(grouped && count + 1 >= LONG)
}

fn is_condition_of(expr: &Expr) -> bool {
    matches!(expr, Expr::BinaryExpr(b) if matches!(b.op, Operator::And | Operator::Or))
}

/// `expr` without the repeated conditions of its chains that are grouped in halves. Of each
/// the first stays, as in the engine, and those that are volatile all do. Each condition is
/// simplified first, as those that the engine compares are.
fn without_repeated(expr: Expr, simplifier: &ExprSimplifier) -> Result<Transformed<Expr>> {
    if !is_grouped(&expr) {
        return expr.map_children(|e| without_repeated(e, simplifier));
    }
    let Expr::BinaryExpr(BinaryExpr { op, .. }) = expr else {
        return Ok(Transformed::no(expr));
    };
    let mut known = HashSet::new();
    let mut kept = Vec::new();
    let mut dropped = false;
    for condition in split_binary_owned(expr, op) {
        let mut condition = without_repeated(condition, simplifier)?.data;
        if !is_condition_of(&condition) {
            condition = simplifier.simplify(condition)?;
        }
        if condition.is_volatile() || known.insert(comparable(condition.clone())?) {
            kept.push(condition);
        } else {
            dropped = true;
        }
    }
    let joined = balanced(kept, op).unwrap_or_default();
    Ok(Transformed::new_transformed(joined, dropped))
}

/// What two conditions have in common if they are the same to the engine: it doesn't look at
/// the order of the sides of `=`, `+` and the like (`NormalizeEq`).
fn comparable(expr: Expr) -> Result<Expr> {
    let hash = |e: &Expr| {
        let mut hasher = DefaultHasher::new();
        e.hash(&mut hasher);
        hasher.finish()
    };
    let same = expr.transform_up(|e| match e {
        Expr::BinaryExpr(b)
            if matches!(
                b.op,
                Operator::Plus
                    | Operator::Multiply
                    | Operator::BitwiseAnd
                    | Operator::BitwiseOr
                    | Operator::BitwiseXor
                    | Operator::Eq
                    | Operator::NotEq
            ) && hash(&b.left) > hash(&b.right) =>
        {
            Ok(Transformed::yes(binary_expr(*b.right, b.op, *b.left)))
        }
        e => Ok(Transformed::no(e)),
    });
    Ok(same?.data)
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

/// The conditions that `op` joins in `expr`, however they are grouped.
fn length(expr: &Expr, op: Operator) -> usize {
    let mut count = 0;
    let mut open = vec![expr];
    while let Some(expr) = open.pop() {
        match expr {
            Expr::BinaryExpr(b) if b.op == op => open.extend([b.left.as_ref(), b.right.as_ref()]),
            _ => count += 1,
        }
    }
    count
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
        let written = |count| (0..count).map(fails).collect::<Vec<_>>();
        let most = keep_order(select(written(1000))).unwrap().data;
        let item = most.expressions().remove(0).unalias();
        assert_eq!(depth(&item), 1000 + depth(&fails(0)) - 1);
        let more = keep_order(select(written(1001))).unwrap();
        assert!(!more.transformed);
    }

    /// The conditions of an item of a select list after [`DropRepeated`].
    fn unrepeated(conditions: Vec<Expr>, op: Operator) -> Vec<Expr> {
        let item = balanced(conditions, op).unwrap();
        let values = LogicalPlanBuilder::values(vec![vec![lit(1_i64)]]).unwrap();
        let select = values.project([item]).unwrap().build().unwrap();
        let schema = Arc::clone(select.schema());
        let context = datafusion::optimizer::OptimizerContext::new();
        let plan = DropRepeated.rewrite(select, &context).unwrap().data;
        // The column keeps its name.
        assert_eq!(plan.schema(), &schema);
        split_binary_owned(plan.expressions().remove(0).unalias(), op)
    }

    #[test]
    fn repeated_conditions_are_dropped_from_long_chains() {
        on_deep_stack(|| {
            for op in [Operator::Or, Operator::And] {
                let once = conditions(600);
                let mut twice = once.clone();
                twice.insert(300, once[7].clone());
                twice.push(once[299].clone());
                assert_eq!(unrepeated(twice.clone(), op), once);
                twice.truncate(400);
                assert_eq!(unrepeated(twice.clone(), op), twice, "short");

                // Also with its sides the other way round, or once simplified.
                let sum = |a: Expr, b: Expr| (a + b).gt(lit(5_i64));
                let mut same = once.clone();
                same.push(sum(col("column1"), lit(7_i64)));
                let expected = same.clone();
                same.push(sum(lit(7_i64), col("column1")));
                same.push(sum(col("column1"), lit(3_i64) + lit(4_i64)));
                assert_eq!(unrepeated(same, op), expected);

                // Each of these is another number.
                let random = datafusion::functions::math::random()
                    .call(vec![])
                    .gt(lit(0.5));
                let mut volatile = once.clone();
                volatile.extend([random.clone(), random]);
                assert_eq!(unrepeated(volatile.clone(), op), volatile);
            }
        })
        .unwrap();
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
