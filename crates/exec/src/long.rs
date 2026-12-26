//! Long conditions, grouped so that the engine takes time in proportion to their length.
//!
//! `snowmock-sql` groups a long `AND` or `OR` in halves and limits its length. The engine's
//! rules take the conditions apart and join them again one by one, as a tree as deep as
//! there are conditions. Rules that look at the whole of each part then take time that
//! grows with the square of their number, so this module groups them again.
//!
//! It also keeps a long `IN` list from the engine's estimate of how many rows a filter
//! keeps, which compares each value with all the others (#368).

use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;

use datafusion::arrow::datatypes::{DataType, FieldRef};
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{DFSchema, internal_err};
use datafusion::error::Result;
use datafusion::logical_expr::simplify::SimplifyContext;
use datafusion::logical_expr::utils::split_binary_owned;
use datafusion::logical_expr::{
    ColumnarValue, Expr, LogicalPlan, Operator, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF,
    ScalarUDFImpl, Signature, Volatility, binary_expr,
};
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

/// The values from which [`hold_lists`] hides what an `IN` list tests.
const LIST: usize = 1000;

/// The engine name of [`Listed`].
pub(crate) const LISTED: &str = "snowmock_listed";

/// `node`, a filter, with what a long `IN` list tests inside a call that gives it
/// back, where it is a column. The engine estimates a filter that restricts a column to
/// a list by counting its different values, one against all, in case the column holds
/// each value once. Only for the physical plan: scans keep their filters, to prune.
pub(crate) fn hold_lists(node: LogicalPlan) -> Result<Transformed<LogicalPlan>> {
    if !matches!(node, LogicalPlan::Filter(_)) {
        return Ok(Transformed::no(node));
    }
    node.map_expressions(|e| {
        e.transform_up(|e| {
            Ok(match e {
                // A negated list isn't counted.
                Expr::InList(mut list)
                    if !list.negated
                        && list.list.len() >= LIST
                        && matches!(list.expr.as_ref(), Expr::Column(_)) =>
                {
                    let listed = ScalarUDF::from(Listed {
                        signature: Signature::any(1, Volatility::Immutable),
                    });
                    *list.expr = listed.call(vec![std::mem::take(list.expr.as_mut())]);
                    Transformed::yes(Expr::InList(list))
                }
                e => Transformed::no(e),
            })
        })
    })
}

/// Its argument.
#[derive(Debug, PartialEq, Eq, Hash)]
struct Listed {
    signature: Signature,
}

impl ScalarUDFImpl for Listed {
    fn name(&self) -> &'static str {
        LISTED
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, arg_types: &[DataType]) -> Result<DataType> {
        arg_types
            .first()
            .cloned()
            .map_or_else(|| internal_err!("{LISTED} takes one argument"), Ok)
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        args.arg_fields
            .first()
            .cloned()
            .map_or_else(|| internal_err!("{LISTED} takes one argument"), Ok)
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let value = args.args.into_iter().next();
        value.map_or_else(|| internal_err!("{LISTED} takes one argument"), Ok)
    }
}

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
/// of other nodes, as an expression in a select list can be named after its text, nor inside
/// other expressions, which have their order from [`KeepOrder`]. Without the nodes below it.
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
            _ => Ok(Transformed::new(e, false, TreeNodeRecursion::Jump)),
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

/// The conditions of `expr` that `snowmock-sql` has joined by `op` in halves, as many as its
/// form allows. A part of a chain that the statement has in brackets is one condition, as is
/// what the engine writes for `NOT BETWEEN`: the engine evaluates it apart. Not where its
/// halves fit the form of a longer chain: that is at one place, or if most are such parts.
fn grouped(expr: &Expr, op: Operator) -> usize {
    match expr {
        Expr::BinaryExpr(b) if b.op == op => {
            // Looks at the right side first: in what is joined one by one that is enough.
            match grouped(&b.right, op) {
                1 => 2 + usize::from(joins(&b.left, op)),
                right => match grouped(&b.left, op) {
                    left if left > right => 2 * right + 1,
                    left => 2 * left,
                },
            }
        }
        _ => 1,
    }
}

fn joins(expr: &Expr, op: Operator) -> bool {
    matches!(expr, Expr::BinaryExpr(b) if b.op == op)
}

/// The conditions that `op` joins one by one in `expr`.
fn one_by_one(mut expr: &Expr, op: Operator) -> usize {
    let mut count = 1;
    while let Expr::BinaryExpr(b) = expr
        && b.op == op
    {
        count += 1;
        expr = &b.left;
    }
    count
}

/// The `count` conditions that [`halves`] has joined to `expr`.
fn split(expr: Expr, op: Operator, count: usize, conditions: &mut Vec<Expr>) {
    match expr {
        Expr::BinaryExpr(b) if count > 1 && b.op == op => {
            split(*b.left, op, count.div_ceil(2), conditions);
            split(*b.right, op, count / 2, conditions);
        }
        _ => conditions.push(expr),
    }
}

/// Gives long chains that are grouped in halves the order of evaluation that they had before,
/// and drops their repeated conditions. Runs before the engine simplifies them, as they have
/// the form then that `snowmock-sql` gave them. Others stay as they are.
///
/// The engine evaluates the right side of an `AND` or `OR` on the rows that the left side
/// leaves open if they are few, and else on all. In `s = 'x' OR … OR s <> 'x' OR s::int > 5`
/// that keeps the conversion from reading `x`, but not if it is in a half of its own. So a
/// condition that can fail gets all that come before it on its left. Those of a filter are
/// guarded for each row ([`crate::guard`]), and at last those inside other expressions
/// ([`crate::inside`]).
///
/// The engine drops repeated conditions too, but only looks for one in what is joined to it on
/// one side, so in halves it misses most. With `s::int = 7 OR n = 1 OR s::int = 7`, the second
/// conversion can read rows that an earlier condition decided, as the engine evaluates all
/// rows once `n = 1` is NULL.
#[derive(Debug)]
pub(crate) struct KeepOrder;

impl OptimizerRule for KeepOrder {
    fn name(&self) -> &'static str {
        "snowmock_keep_order"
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
        let schema = Arc::new(input_schema(&plan)?);
        let info = SimplifyContext::builder()
            .with_schema(Arc::clone(&schema))
            .with_config_options(config.options())
            .with_query_execution_start_time(config.query_execution_start_time())
            .build();
        let order = Order {
            schema,
            simplifier: ExprSimplifier::new(info),
        };
        let guarded = drops_rows(&plan);
        map_named(plan, |e| {
            if is_long_grouped(&e)? {
                order.keep(e, 0, guarded, &mut 0)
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

struct Order {
    schema: Arc<DFSchema>,
    simplifier: ExprSimplifier,
}

impl Order {
    /// [`KeepOrder`] for `expr`, which is inside `around` `AND`s and `OR`s. If it is
    /// `guarded`, a filter guards its conditions. Each that can fail adds a level or two to
    /// those around it, and `levels` becomes the most there are inside each other.
    fn keep(
        &self,
        expr: Expr,
        around: usize,
        guarded: bool,
        levels: &mut usize,
    ) -> Result<Transformed<Expr>> {
        self.keep_from(expr, 4, around, guarded, levels)
    }

    /// [`Self::keep`] for chains of at least `least` conditions.
    fn keep_from(
        &self,
        expr: Expr,
        least: usize,
        around: usize,
        guarded: bool,
        levels: &mut usize,
    ) -> Result<Transformed<Expr>> {
        let op = match &expr {
            Expr::BinaryExpr(b) if is_condition_of(&expr) => b.op,
            _ => return expr.map_children(|e| self.keep(e, around, false, levels)),
        };
        // As `snowmock-sql` decides it. Up to three are joined one by one in any case.
        let count = grouped(&expr, op);
        if count < least || around + count < LONG {
            // Would be in halves, had it not been put in order before.
            if around + one_by_one(&expr, op) >= LONG {
                return Ok(Transformed::no(expr));
            }
            let Expr::BinaryExpr(mut binary) = expr else {
                return Ok(Transformed::no(expr));
            };
            // The left side is mostly the rest of the same chain. With parts in brackets the
            // form of its start can be that of a few conditions in halves.
            let least = if joins(&binary.left, op) { 32 } else { 4 };
            let left = self.keep_from(*binary.left, least, around + 1, guarded, levels)?;
            let right = self.keep(*binary.right, around + 1, guarded, levels)?;
            let changed = left.transformed || right.transformed;
            (binary.left, binary.right) = (Box::new(left.data), Box::new(right.data));
            return Ok(Transformed::new_transformed(
                Expr::BinaryExpr(binary),
                changed,
            ));
        }
        let mut conditions = Vec::with_capacity(count);
        split(expr, op, count, &mut conditions);
        let around = around + count.next_power_of_two().ilog2() as usize;

        let mut changed = false;
        let mut inside = 0;
        let mut known = HashSet::new();
        let mut kept = Vec::with_capacity(count);
        for condition in conditions {
            let mut condition = self.keep(condition, around, guarded, &mut inside)?;
            if !is_condition_of(&condition.data) {
                // As those that the engine compares are.
                condition.data = self.simplifier.simplify(condition.data)?;
            }
            changed |= condition.transformed;
            let condition = condition.data;
            if condition.is_volatile() || known.insert(comparable(condition.clone())?) {
                // The engine also finds a condition in a part in brackets.
                if joins(&condition, op) {
                    for one in split_binary_owned(condition.clone(), op) {
                        known.insert(comparable(one)?);
                    }
                }
                kept.push(condition);
            } else {
                changed = true;
            }
        }

        let can_fail = |e: &Expr| !guarded && can_fail(e, &self.schema);
        let fail: Vec<bool> = kept.iter().map(can_fail).collect();
        let count = fail.iter().filter(|fails| **fails).count();
        let ordered = if count == 0 || inside + count > IN_ORDER {
            balanced(kept, op)
        } else {
            inside += count;
            changed = true;
            in_order(kept.into_iter().zip(fail), op)
        };
        *levels = inside.max(*levels);
        Ok(Transformed::new_transformed(
            ordered.unwrap_or_default(),
            changed,
        ))
    }
}

/// `conditions` joined by `op`, each that can fail with all that come before it on its left.
fn in_order(conditions: impl Iterator<Item = (Expr, bool)>, op: Operator) -> Option<Expr> {
    let mut before = None;
    let mut others = Vec::new();
    for (condition, fails) in conditions {
        if fails {
            before = join(before, balanced(std::mem::take(&mut others), op), op);
            before = join(before, Some(condition), op);
        } else {
            others.push(condition);
        }
    }
    join(before, balanced(others, op), op)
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

    fn keep_order(plan: LogicalPlan) -> Transformed<LogicalPlan> {
        let context = datafusion::optimizer::OptimizerContext::new();
        KeepOrder.rewrite(plan, &context).unwrap()
    }

    #[test]
    fn a_part_in_brackets_is_one_condition() {
        on_deep_stack(|| {
            for op in [Operator::Or, Operator::And] {
                let part = |count| {
                    conditions(count)
                        .into_iter()
                        .reduce(|a, b| binary_expr(a, op, b))
                };
                for (count, size) in [(4, 2), (7, 3), (500, 2), (500, 600), (512, 2)] {
                    let mut others = 0;
                    for at in 0..count {
                        let mut all = conditions(i64::try_from(count).unwrap());
                        all[at] = part(size).unwrap();
                        let joined = balanced(all.clone(), op).unwrap();
                        if grouped(&joined, op) != count {
                            others += 1;
                            continue;
                        }
                        let mut found = Vec::new();
                        split(joined, op, count, &mut found);
                        assert_eq!(found, all);
                    }
                    assert!(others <= 1, "{count} {size}: {others}");
                    let chain = balanced(conditions(i64::try_from(count).unwrap()), op).unwrap();
                    assert_eq!(grouped(&chain, op), count);
                }
                assert_eq!(grouped(&part(600).unwrap(), op), 3);
            }
        })
        .unwrap();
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
        let ordered = keep_order(select_some.clone());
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

        // Parts in brackets stay together, also when this runs again, and in shorter chains.
        let part = balanced(vec![fails(3), fails(4), fails(5), fails(6)], Operator::Or).unwrap();
        let parts: Vec<_> = (100..800)
            .map(|i| match i % 7 {
                0 => part.clone().or(fails(i)),
                _ => fails(i),
            })
            .collect();
        let one_by_one = |conditions: &[Expr]| conditions.iter().cloned().reduce(Expr::or).unwrap();
        let ordered = keep_order(select([conditions(2), parts.clone()].concat()));
        let item = ordered.data.expressions().remove(0).unalias();
        let first = balanced(conditions(2), Operator::Or).unwrap();
        let expected = one_by_one(&[vec![first], parts.clone()].concat());
        assert_eq!(item, expected);
        assert!(!keep_order(ordered.data).transformed);
        let short = one_by_one(&parts[..490]);
        let values = LogicalPlanBuilder::values(vec![vec![lit(1_i64)]]).unwrap();
        let short = values.project([short]).unwrap().build().unwrap();
        assert!(!keep_order(short).transformed);

        assert!(!keep_order(select(conditions(1000))).transformed);
        let written = |count| (0..count).map(fails).collect::<Vec<_>>();
        let most = keep_order(select(written(1000))).data;
        let item = most.expressions().remove(0).unalias();
        assert_eq!(depth(&item), 1000 + depth(&fails(0)) - 1);
        let more = keep_order(select(written(1001)));
        assert!(!more.transformed);
    }

    /// The conditions of an item of a select list after [`KeepOrder`].
    fn unrepeated(conditions: Vec<Expr>, op: Operator) -> Vec<Expr> {
        let item = balanced(conditions, op).unwrap();
        let values = LogicalPlanBuilder::values(vec![vec![lit(1_i64)]]).unwrap();
        let select = values.project([item]).unwrap().build().unwrap();
        let schema = Arc::clone(select.schema());
        let plan = keep_order(select).data;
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

    /// Whether what each `IN` list of a filter over `values` values tests is hidden.
    fn hidden(values: i64, negated: bool) -> bool {
        let rows = LogicalPlanBuilder::values(vec![vec![lit(1_i64)]]).unwrap();
        let list = (0..values).map(lit).collect();
        let filter = rows.filter(col("column1").in_list(list, negated)).unwrap();
        let held = hold_lists(filter.build().unwrap()).unwrap().data;
        let Some(Expr::InList(list)) = held.expressions().pop() else {
            panic!("not a list");
        };
        matches!(list.expr.as_ref(), Expr::ScalarFunction(f) if f.func.name() == LISTED)
    }

    /// By the form of the plan: the engine takes the time of the square of the values
    /// for a column.
    #[test]
    fn a_long_list_does_not_test_a_column_itself() {
        let long = i64::try_from(LIST).unwrap();
        assert!(hidden(long, false));
        assert!(!hidden(long - 1, false));
        assert!(!hidden(long, true));
    }

    #[test]
    fn a_long_list_keeps_the_same_rows() {
        let engine = crate::Engine::new(snowmock_storage::PartitionStore::in_memory());
        let list: Vec<_> = (2..5000).map(|i| i.to_string()).collect();
        let sql = format!(
            "select column1 from (values (1), (2), (null), (4999), (5000)) \
             where column1 in ({}) order by 1",
            list.join(", ")
        );
        let at = snowmock_core::Timestamp::from_micros(0);
        let rows = engine.query(&sql, vec![], at).unwrap().rows;
        assert_eq!(rows.len(), 2);
    }
}
