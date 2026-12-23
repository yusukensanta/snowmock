//! Inner joins in an order in which each has a key, with no condition lost.
//!
//! The engine's `eliminate_cross_join` takes a tree of inner joins apart into its
//! inputs and its pairs of keys (the `=` of each `ON`, and those of the `WHERE`
//! above), and joins the inputs again one by one, each with the pairs that have one
//! side in it and the other in those before it. In version 56 it goes wrong twice
//! (#361):
//!
//! - It drops a pair of an `ON` that no step can use. In `a JOIN (c JOIN m ON …)
//!   ON a.id = c.id + m.id` it joins `a` with `c` first, and then no single input
//!   has all of `c.id + m.id`: the statement returned every combination of rows.
//! - It gives all joins of the new tree the top join's treatment of NULLs, so with
//!   both `=` and `IS NOT DISTINCT FROM` in one tree, either could
//!   be evaluated as the other.
//!
//! [`OrderJoins`] takes the rule's place. Its order is the same, but each pair keeps
//! its own treatment of NULLs, and two kinds of join stay as written, as one input of
//! the tree around them:
//!
//! - One with a key that reads several tables and can fail (`guard.rs`), such as
//!   `a.id = COALESCE(c.s::INT, m.x)`. In another order the key could read rows that
//!   the join of `c` and `m` excludes. This follows from the join alone, so it holds
//!   in every pass of the optimizer. A key over one table gets no such care: it is
//!   read before that table is joined, also on rows that a join excludes.
//! - One with a pair that the new order can't use, unless only the new order does
//!   without a cross join. Then the pair becomes a filter above the tree.
//!
//! The engine's `extract_equijoin_predicate` has the second fault too: it makes a
//! key of an `=` in a join whose other keys take NULLs as equal. [`ExtractKeys`]
//! leaves such a condition in the join's filter.
//!
//! The engine has fixes for all three after version 56
//! (<https://github.com/apache/datafusion/pull/27066>,
//! <https://github.com/apache/datafusion/pull/27222>). When they are released,
//! [`ExtractKeys`] can go. [`OrderJoins`] can't without a loss: the engine then still
//! joins `a` with every row of `c` and tests the pair at the end, also when the pair
//! can fail on a row that the join of `c` and `m` excludes.

use std::sync::Arc;
use std::{mem, ptr};

use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{DFSchema, DFSchemaRef, NullEquality};
use datafusion::error::Result;
use datafusion::logical_expr::utils::{conjunction, find_valid_equijoin_key_pair};
use datafusion::logical_expr::{
    BinaryExpr, Expr, Filter, Join, JoinConstraint, JoinType, LogicalPlan, Operator, Projection,
    binary_expr, build_join_schema,
};
use datafusion::optimizer::optimizer::ApplyOrder;
use datafusion::optimizer::{OptimizerConfig, OptimizerRule};

use crate::guard::never_fails;

/// `rules` with this module's in place of the engine's.
pub(crate) fn optimizer_rules(
    mut rules: Vec<Arc<dyn OptimizerRule + Send + Sync>>,
) -> Vec<Arc<dyn OptimizerRule + Send + Sync>> {
    for rule in &mut rules {
        match rule.name() {
            "eliminate_cross_join" => *rule = Arc::new(OrderJoins),
            "extract_equijoin_predicate" => *rule = Arc::new(ExtractKeys(Arc::clone(rule))),
            _ => {}
        }
    }
    rules
}

/// The engine's rule, except on a join whose keys take NULLs as equal.
#[derive(Debug)]
struct ExtractKeys(Arc<dyn OptimizerRule + Send + Sync>);

impl OptimizerRule for ExtractKeys {
    fn name(&self) -> &str {
        self.0.name()
    }

    fn apply_order(&self) -> Option<ApplyOrder> {
        self.0.apply_order()
    }

    fn rewrite(
        &self,
        plan: LogicalPlan,
        config: &dyn OptimizerConfig,
    ) -> Result<Transformed<LogicalPlan>> {
        match &plan {
            LogicalPlan::Join(join) if join.null_equality == NullEquality::NullEqualsNull => {
                Ok(Transformed::no(plan))
            }
            _ => self.0.rewrite(plan, config),
        }
    }
}

/// See the module's documentation.
#[derive(Debug)]
struct OrderJoins;

impl OptimizerRule for OrderJoins {
    fn name(&self) -> &'static str {
        "eliminate_cross_join"
    }

    // Without an `apply_order` the engine calls the rule once, on the whole plan.
    fn rewrite(
        &self,
        plan: LogicalPlan,
        _config: &dyn OptimizerConfig,
    ) -> Result<Transformed<LogicalPlan>> {
        order_joins(plan)
    }
}

// It calls itself for each level of a plan, so it keeps little on the stack.
fn order_joins(plan: LogicalPlan) -> Result<Transformed<LogicalPlan>> {
    if !has_join(&plan)? {
        return Ok(Transformed::no(plan));
    }
    if let Some(ordered) = order_tree(&plan)? {
        return Ok(Transformed::yes(ordered));
    }
    let plan = plan
        .map_uncorrelated_subqueries(order_joins)?
        .transform_sibling(|plan| plan.map_children(order_joins))?;
    if plan.transformed {
        plan.map_data(LogicalPlan::recompute_schema)
    } else {
        Ok(plan)
    }
}

/// `plan` with the tree of inner joins at its top, if it has one, in a new order.
fn order_tree(plan: &LogicalPlan) -> Result<Option<LogicalPlan>> {
    let (top, condition) = match plan {
        LogicalPlan::Filter(filter) => (filter.input.as_ref(), Some(&filter.predicate)),
        top => (top, None),
    };
    let Some(order) = Order::of(top, condition)? else {
        return Ok(None);
    };
    let mut inputs: Vec<_> = order.inputs.iter().map(|&input| input.clone()).collect();
    for input in &mut inputs {
        *input = order_joins(mem::take(input))?.data;
    }
    order.join(inputs, condition, plan.schema()).map(Some)
}

/// Whether `plan` or a subquery in it has a join.
fn has_join(plan: &LogicalPlan) -> Result<bool> {
    let mut found = false;
    plan.apply_with_subqueries(|node| {
        found = matches!(node, LogicalPlan::Join(_));
        Ok(if found {
            TreeNodeRecursion::Stop
        } else {
            TreeNodeRecursion::Continue
        })
    })?;
    Ok(found)
}

/// Pairs of join keys, in the order they were added.
#[derive(Default)]
struct Pairs(Vec<(Expr, Expr, NullEquality)>);

impl Pairs {
    /// Whether the pair is there, either way round.
    fn has(&self, left: &Expr, right: &Expr, nulls: NullEquality) -> bool {
        self.0.iter().any(|(l, r, n)| {
            *n == nulls && ((l == left && r == right) || (l == right && r == left))
        })
    }

    fn add(&mut self, left: &Expr, right: &Expr, nulls: NullEquality) {
        if !self.has(left, right, nulls) {
            self.0.push((left.clone(), right.clone(), nulls));
        }
    }

    /// Adds the `=` that must hold for `condition` to.
    fn add_from(&mut self, condition: &Expr) {
        let Expr::BinaryExpr(BinaryExpr { left, op, right }) = condition else {
            return;
        };
        match op {
            Operator::Eq => self.add(left, right, NullEquality::NullEqualsNothing),
            Operator::And => {
                self.add_from(left);
                self.add_from(right);
            }
            Operator::Or => {
                let (mut first, mut second) = (Self::default(), Self::default());
                first.add_from(left);
                second.add_from(right);
                for (l, r, nulls) in &first.0 {
                    if second.has(l, r, *nulls) {
                        self.add(l, r, *nulls);
                    }
                }
            }
            _ => {}
        }
    }

    /// The pairs with one side in `left` and the other in `right`, in that order.
    fn between(&self, left: &DFSchema, right: &DFSchema) -> Result<Self> {
        let mut between = Self::default();
        for (l, r, nulls) in &self.0 {
            if let Some((l, r)) = find_valid_equijoin_key_pair(l, r, left, right)? {
                between.0.push((l, r, *nulls));
            }
        }
        Ok(between)
    }
}

/// What is left of `condition` where the pairs `used` hold. `None` if it is true.
fn without_keys(condition: Expr, used: &Pairs) -> Option<Expr> {
    match condition {
        Expr::BinaryExpr(BinaryExpr { left, op, right })
            if matches!(op, Operator::And | Operator::Or) =>
        {
            match (without_keys(*left, used), without_keys(*right, used)) {
                (Some(left), Some(right)) => Some(binary_expr(left, op, right)),
                (left, right) if op == Operator::And => left.or(right),
                _ => None,
            }
        }
        Expr::BinaryExpr(b)
            if b.op == Operator::Eq
                && used.has(&b.left, &b.right, NullEquality::NullEqualsNothing) =>
        {
            None
        }
        other => Some(other),
    }
}

/// The condition that the keys `left` and `right` test.
fn equal(left: Expr, right: Expr, nulls: NullEquality) -> Expr {
    let op = match nulls {
        NullEquality::NullEqualsNothing => Operator::Eq,
        NullEquality::NullEqualsNull => Operator::IsNotDistinctFrom,
    };
    binary_expr(left, op, right)
}

/// An order for the inputs of a tree of inner joins.
struct Order<'a> {
    inputs: Vec<&'a LogicalPlan>,
    /// How each input but the first is joined with those before it.
    steps: Vec<Step>,
    /// The pairs that the steps test.
    used: Pairs,
    /// The conditions of the joins that the steps don't test.
    filters: Vec<Expr>,
}

struct Step {
    on: Vec<(Expr, Expr)>,
    nulls: NullEquality,
    filter: Option<Expr>,
    schema: DFSchemaRef,
}

impl<'a> Order<'a> {
    /// The order for the tree `top` under the filter `condition`. `None` if `top`
    /// isn't an inner join or has to stay as written.
    fn of(top: &'a LogicalPlan, condition: Option<&Expr>) -> Result<Option<Self>> {
        let mut as_written = Vec::new();
        loop {
            let (mut joins, mut inputs) = (Vec::new(), Vec::new());
            take_apart(top, &as_written, &mut joins, &mut inputs);
            if joins.is_empty() {
                return Ok(None);
            }
            let mut pairs = Pairs::default();
            for join in &joins {
                for (left, right) in &join.on {
                    pairs.add(left, right, join.null_equality);
                }
            }
            if let Some(condition) = condition {
                pairs.add_from(condition);
            }
            let mut order = Self::with(&pairs, inputs)?;
            let before = as_written.len();
            for &join in &joins {
                let nulls = join.null_equality;
                let has_all = join.on.iter().all(|(l, r)| order.used.has(l, r, nulls));
                if !has_all && (order.has_cross_join() || !crosses(join, &as_written, &pairs)?) {
                    as_written.push(join);
                }
            }
            if as_written.len() == before {
                // Those of a join below come first, as written.
                for join in joins.iter().rev() {
                    let nulls = join.null_equality;
                    let unused = join.on.iter().filter(|(l, r)| !order.used.has(l, r, nulls));
                    let unused = unused.map(|(l, r)| equal(l.clone(), r.clone(), nulls));
                    order.filters.extend(unused.chain(join.filter.clone()));
                }
                return Ok(Some(order));
            }
        }
    }

    /// Joins the first of `inputs` with the next that has a pair with those before
    /// it, or else with the next one, until none is left.
    fn with(pairs: &Pairs, mut inputs: Vec<&'a LogicalPlan>) -> Result<Self> {
        let first = inputs.remove(0);
        let mut schema = Arc::clone(first.schema());
        let mut order = Self {
            inputs: vec![first],
            steps: Vec::with_capacity(inputs.len()),
            used: Pairs::default(),
            filters: Vec::new(),
        };
        while !inputs.is_empty() {
            let mut next = (0, Pairs::default());
            for (at, input) in inputs.iter().enumerate() {
                let between = pairs.between(&schema, input.schema())?;
                if !between.0.is_empty() {
                    next = (at, between);
                    break;
                }
            }
            let (at, between) = next;
            let input = inputs.remove(at);
            for (left, right, nulls) in &between.0 {
                order.used.add(left, right, *nulls);
            }
            // A join has one treatment of NULLs for all its keys.
            let (mut on, null_safe): (Vec<_>, Vec<_>) = between
                .0
                .into_iter()
                .partition(|(_, _, nulls)| *nulls == NullEquality::NullEqualsNothing);
            let mut nulls = NullEquality::NullEqualsNothing;
            let mut filter = None;
            if on.is_empty() && !null_safe.is_empty() {
                nulls = NullEquality::NullEqualsNull;
                on = null_safe;
            } else {
                filter = conjunction(null_safe.into_iter().map(|(l, r, n)| equal(l, r, n)));
            }
            let joined = build_join_schema(&schema, input.schema(), &JoinType::Inner)?;
            schema = Arc::new(joined);
            order.inputs.push(input);
            order.steps.push(Step {
                on: on.into_iter().map(|(l, r, _)| (l, r)).collect(),
                nulls,
                filter,
                schema: Arc::clone(&schema),
            });
        }
        Ok(order)
    }

    /// Whether a step pairs every row with every row.
    fn has_cross_join(&self) -> bool {
        self.steps.iter().any(|step| step.on.is_empty())
    }

    /// The tree of `inputs`, which are this order's, under the filter `condition`.
    fn join(
        self,
        inputs: Vec<LogicalPlan>,
        condition: Option<&Expr>,
        schema: &DFSchemaRef,
    ) -> Result<LogicalPlan> {
        let mut inputs = inputs.into_iter();
        let mut joined = inputs.next().unwrap_or_default();
        for (step, input) in self.steps.into_iter().zip(inputs) {
            let join = LogicalPlan::Join(Join {
                left: Arc::new(joined),
                right: Arc::new(input),
                on: step.on,
                filter: step.filter,
                join_type: JoinType::Inner,
                join_constraint: JoinConstraint::On,
                schema: step.schema,
                null_equality: step.nulls,
                null_aware: false,
                null_aware_value_keys: 0,
            });
            // A key can have a subquery.
            joined = join.map_uncorrelated_subqueries(order_joins)?.data;
        }
        if *schema != *joined.schema() {
            let schema = Arc::clone(schema);
            joined = LogicalPlan::Projection(Projection::new_from_schema(Arc::new(joined), schema));
        }
        // The `WHERE` comes last.
        let condition = condition.and_then(|c| without_keys(c.clone(), &self.used));
        for filter in [conjunction(self.filters), condition].into_iter().flatten() {
            joined = LogicalPlan::Filter(Filter::try_new(filter, Arc::new(joined))?);
        }
        Ok(joined)
    }
}

/// Whether a side of `join`, joined on its own by `pairs`, has a cross join.
fn crosses(join: &Join, as_written: &[&Join], pairs: &Pairs) -> Result<bool> {
    for side in [&join.left, &join.right] {
        let mut inputs = Vec::new();
        take_apart(side, as_written, &mut Vec::new(), &mut inputs);
        if Order::with(pairs, inputs)?.has_cross_join() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether `join` has a key that can fail and reads several tables, by the names of
/// its columns. Those stay the same when a later pass finds a projection between the
/// join and the tables.
fn stays_as_written(join: &Join) -> bool {
    let several = |key: &Expr| {
        let mut tables = key.column_refs().into_iter().map(|c| &c.relation);
        let first = tables.next();
        tables.any(|table| Some(table) != first)
    };
    let mut keys = join.on.iter().flat_map(|(left, right)| [left, right]);
    keys.any(|key| several(key) && !never_fails(key, &join.schema))
}

/// Collects the inner joins at the top of `plan` and the inputs below them, left to
/// right. A join that stays as written, or is in `as_written`, counts as an input.
fn take_apart<'a>(
    plan: &'a LogicalPlan,
    as_written: &[&'a Join],
    joins: &mut Vec<&'a Join>,
    inputs: &mut Vec<&'a LogicalPlan>,
) {
    match plan {
        LogicalPlan::Join(join)
            if join.join_type == JoinType::Inner
                && !as_written.iter().any(|kept| ptr::eq(*kept, join))
                && !stays_as_written(join) =>
        {
            joins.push(join);
            take_apart(&join.left, as_written, joins, inputs);
            take_apart(&join.right, as_written, joins, inputs);
        }
        _ => inputs.push(plan),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use snowmock_core::{Timestamp, Value};
    use snowmock_storage::PartitionStore;

    use crate::{Engine, tests::empty_context};

    const T0: Timestamp = Timestamp::from_micros(1_715_000_000_000_000);

    const TABLES: &str = "with \
        a as (select * from (values (1, 1), (2, 2), (3, null)) a(id, x)), \
        b as (select * from (values (1, 1), (2, null), (3, 3)) b(id, x)), \
        c as (select * from (values (1, 2), (2, null), (3, 1)) c(id, x))";

    fn with_tables(query: &str) -> String {
        match query.strip_prefix("with ") {
            Some(rest) => format!("{TABLES}, {rest}"),
            None => format!("{TABLES} {query}"),
        }
    }

    /// Each query returns the rows, which are PostgreSQL's, in any order.
    fn check(cases: &[(&str, &[&str])]) {
        for (query, expected) in cases {
            let engine = Engine::new(PartitionStore::in_memory());
            let result = engine.query(&with_tables(query), vec![], T0);
            let result = result.unwrap_or_else(|e| panic!("{query}: {e:?}"));
            let text = |value: &Value| match value {
                Value::Number { unscaled, .. } => unscaled.to_string(),
                Value::Null => "null".to_string(),
                other => format!("{other:?}"),
            };
            let row = |row: &Vec<Value>| row.iter().map(text).collect::<Vec<_>>().join(" ");
            let mut rows: Vec<String> = result.rows.iter().map(row).collect();
            rows.sort_unstable();
            assert_eq!(rows, *expected, "{query}");
        }
    }

    /// Statements whose `ON` pair no step of the new order can test (#361).
    #[test]
    fn a_condition_over_several_inputs_holds() {
        check(&[
            (
                "select a.id, b.id, c.id from a join (b join c on b.id = c.id) on a.id = b.id + c.id - c.id",
                &["1 1 1", "2 2 2", "3 3 3"],
            ),
            (
                "select a.id, b.id, c.id from a join (b join c on b.id = c.id) on a.id = coalesce(b.x, c.id)",
                &["1 1 1", "2 2 2", "3 3 3"],
            ),
            (
                "select a.id, b.id, c.id from a cross join b join c on c.id = a.id + b.id - a.id where a.id = 1",
                &["1 1 1", "1 2 2", "1 3 3"],
            ),
            (
                "select a.id, b.id, c.id from a cross join b join c on c.id = a.id and c.id = a.id + b.id - 1",
                &["1 1 1", "2 1 2", "3 1 3"],
            ),
            (
                "select a.id, b.id, c.id from a, b join c on b.id = c.id join (select * from a) d on d.id = b.x + c.id - b.id where a.id = d.id",
                &["1 1 1", "3 3 3"],
            ),
            (
                "select a.id, b.id, c.id from a join (b join c on b.x is not distinct from c.x) on a.x is not distinct from b.x + c.x",
                &["2 1 3", "3 2 2"],
            ),
            (
                "select a.id, b.id, c.id from a join (b join c on b.id = c.id) on a.id = b.id + c.id - c.id where a.id = b.id + c.id - c.id",
                &["1 1 1", "2 2 2", "3 3 3"],
            ),
            (
                "select a.id, b.id, c.id from a join (b join c on b.id = c.id) on a.id = b.id + c.id - c.id or (a.id = b.id + c.id - c.id and a.x = 1)",
                &["1 1 1", "2 2 2", "3 3 3"],
            ),
            (
                "select a.id, b.id, c.id from a join (b join c on b.id = c.id) on a.id = b.id + c.id - c.id and a.x < 2",
                &["1 1 1"],
            ),
        ]);
    }

    /// The same tree under each kind of node.
    #[test]
    fn a_condition_holds_under_other_nodes() {
        check(&[
            (
                "select o.id, b.id from a o left join (a join (b join c on b.id = c.id) on a.id = b.id + c.id - c.id) on o.x = c.x",
                &["1 3", "2 1", "3 null"],
            ),
            (
                "select o.id, b.id from (a join (b join c on b.id = c.id) on a.id = b.id + c.id - c.id) right join a o on o.x = c.x",
                &["1 3", "2 1", "3 null"],
            ),
            (
                "select a.id, c.id from a full join (b join (a o join c on o.id = c.id) on b.id = o.id + c.id - c.id) on a.x = c.x",
                &["1 3", "2 1", "3 null", "null 2"],
            ),
            (
                "select id from a where id in (select b.id from b join (a o join c on o.id = c.id) on b.id = o.id + c.id - c.id where c.x = 2)",
                &["1"],
            ),
            (
                "select id from a where not exists (select 1 from b join (a o join c on o.id = c.id) on b.id = o.id + c.id - c.id where c.x = a.x)",
                &["3"],
            ),
            (
                "with q as (select b.id, c.x from b join (a o join c on o.id = c.id) on b.id = o.id + c.id - c.id) select q.id, a.id from q join a on a.x = q.x",
                &["1 2", "3 1"],
            ),
            (
                "select count(*) from a join (b join c on b.id = c.id) on a.id = b.id + c.id - c.id",
                &["3"],
            ),
            (
                "select b.id from a join (b join c on b.id = c.id) on a.id = b.id + c.id - c.id union all select id from a where id = 1",
                &["1", "1", "2", "3"],
            ),
            (
                "select b.id from a join (b join c on b.id = c.id) on a.id = b.id + c.id - c.id intersect select id from a where id < 3",
                &["1", "2"],
            ),
        ]);
    }

    /// `=` never matches two NULLs, and `IS NOT DISTINCT FROM` always does.
    #[test]
    fn each_condition_treats_nulls_its_own_way() {
        check(&[
            (
                "select a.id, b.id, c.id from a join b on a.x = b.x join c on b.id is not distinct from c.x",
                &["1 1 3"],
            ),
            (
                "select a.id, b.id, c.id from a join b on a.x is not distinct from b.x join c on c.x = b.x",
                &["1 1 3"],
            ),
            (
                "select a.id, b.id, c.id from a join b on a.x is not distinct from b.x join c on c.id = b.id",
                &["1 1 1", "3 2 2"],
            ),
            (
                "select a.id, b.id, c.id from a, b join c on b.x is not distinct from c.x where a.id = b.id",
                &["1 1 3", "2 2 2"],
            ),
            (
                "select a.id, b.id from a join b on a.id is not distinct from b.id where a.x = b.x",
                &["1 1"],
            ),
            (
                "select a.id, b.id from a join b on a.x is not distinct from b.x where a.id = b.id",
                &["1 1"],
            ),
            (
                "select a.id, b.id from a join b on a.x = b.x and a.x is not distinct from b.x",
                &["1 1"],
            ),
            (
                "select a.id, b.id from a join b on a.x is not distinct from b.x where a.x = b.x",
                &["1 1"],
            ),
            (
                "select a.id, b.id, c.id from a cross join b join c on a.x is not distinct from c.x and b.x is not distinct from c.x",
                &["1 1 3", "3 2 2"],
            ),
            (
                "select a.id, b.id, c.id from a cross join b join c on a.x is not distinct from c.x and b.x is not distinct from c.x where a.x = b.x",
                &["1 1 3"],
            ),
            (
                "select a.id, b.id, c.id from a cross join b join c on a.x is not distinct from c.x where a.x = b.x",
                &["1 1 3"],
            ),
            (
                "select a.id, b.id from a left join b on a.x is not distinct from b.x where a.x = b.x",
                &["1 1"],
            ),
        ]);
    }

    /// A pair in both sides of an `OR` is a key. What is left of the `OR` still holds.
    #[test]
    fn keys_from_an_or_change_no_rows() {
        check(&[
            (
                "select a.id, b.id, c.id from a, b, c where (a.id = b.id and c.id = 1) or (a.id = b.id and c.x = 2)",
                &["1 1 1", "2 2 1", "3 3 1"],
            ),
            (
                "select a.id, b.id, c.id from a, b, c where a.id = c.id and (a.id = b.id or (a.id = b.id and c.x = 1))",
                &["1 1 1", "2 2 2", "3 3 3"],
            ),
            (
                "select a.id, b.id, c.id from a, b, c where (a.id = b.id and b.id = c.id) or (a.id = b.id and a.x = c.x)",
                &["1 1 1", "1 1 3", "2 2 1", "2 2 2", "3 3 3"],
            ),
            (
                "select a.id, b.id, c.id from a, b, c where (a.x = b.x and b.id = c.id) or (a.x is not distinct from b.x and c.id = 2)",
                &["1 1 1", "1 1 2", "3 2 2"],
            ),
            (
                "select a.id, b.id, c.id from a, b join c on b.id = c.id where a.id = b.id + c.id - c.id and (a.id = b.id + c.id - c.id or a.x = 1)",
                &["1 1 1", "2 2 2", "3 3 3"],
            ),
        ]);
    }

    /// A condition that can fail comes after those of the joins below its own, which
    /// may exclude the row it fails on.
    #[test]
    fn the_conditions_of_a_join_come_after_those_below_it() {
        let y = "y as (select * from (values (1, '2024-05-01', '2024-01-01'), \
            (2, '2024-05-02', '2024-01-01'), (3, 'abc', '2025-01-01')) y(id, s, t))";
        let query = "select a.id, y.id from a \
            join (y join b on y.id = b.id and y.t::date <= '2024-02-01'::date + b.x) \
            on a.id = b.id and y.s::date > '2024-02-01'::date + b.id + a.id";
        check(&[(&format!("with {y} {query}"), &["1 1"])]);
    }

    /// The `WHERE` comes after the conditions of the joins.
    #[test]
    fn the_where_comes_after_the_conditions_of_the_joins() {
        let y = "y as (select * from (values (1, '2024-05-01', '2024-01-01'), \
            (2, '2024-05-02', '2024-01-01'), (3, 'abc', '2025-01-01')) y(id, s, t))";
        let query = "select y.id from y \
            join b on y.id = b.id and y.t::date <= '2024-02-01'::date + b.id \
            where y.s::date > '2024-02-01'::date + b.id";
        check(&[(&format!("with {y} {query}"), &["1", "2"])]);
    }

    /// A key over two tables that can fail reads the rows that all joins below its
    /// own keep, whatever is selected.
    #[test]
    fn a_key_over_several_tables_reads_the_rows_of_its_side() {
        const FROM: &str = "from a1 join (b1 join c1 on b1.id = c1.id join d1 on d1.bid = b1.id) \
            on a1.id = coalesce(b1.s::int, c1.x)";
        for (columns, expected) in [
            ("a1.id, b1.id, d1.bid, d1.k, d1.s::int", "1 2 2 5 3"),
            ("a1.id, b1.id, d1.k", "1 2 5"),
            ("a1.id, b1.id", "1 2"),
            ("d1.k", "5"),
            ("count(*)", "1"),
        ] {
            let query = format!(
                "with a1 as (select * from (values (1, 1)) a1(id, x)), \
                 b1 as (select * from (values (1, 'x'), (2, '1'), (3, null)) b1(id, s)), \
                 c1 as (select * from (values (1, 1), (2, 2)) c1(id, x)), \
                 d1 as (select * from (values (2, 5, '3')) d1(bid, k, s)) \
                 select {columns} {FROM}"
            );
            check(&[(&query, &[expected])]);
        }
    }

    /// The new order of the inputs changes no column.
    #[test]
    fn the_columns_keep_their_order() {
        check(&[
            (
                "select * from a cross join b join c on a.id = c.id and b.id = c.x",
                &["1 1 2 null 1 2", "3 null 1 1 3 1"],
            ),
            (
                "select * from a cross join b join c on a.id = c.id and b.id = c.x \
                 union all select * from a cross join b join c on a.id = c.id and a.id = 1 and b.id = 3",
                &["1 1 2 null 1 2", "1 1 3 3 1 2", "3 null 1 1 3 1"],
            ),
            // An inner join only once the engine has dropped the projection above.
            (
                "select * from a cross join b left join c on a.id = c.id and b.id = c.x where c.x > 0",
                &["1 1 2 null 1 2", "3 null 1 1 3 1"],
            ),
        ]);
    }

    /// The joins and filters of the optimized plan of `query`, top first.
    async fn joins(query: &str) -> Vec<String> {
        let plan = empty_context().sql(&with_tables(query)).await.unwrap();
        let plan = plan
            .into_optimized_plan()
            .unwrap()
            .display_indent()
            .to_string();
        let lines = plan.lines().map(str::trim);
        let lines = lines.filter(|line| line.contains("Join") || line.starts_with("Filter"));
        lines.map(str::to_string).collect()
    }

    #[tokio::test]
    async fn every_join_has_a_key_where_one_can() {
        for (query, expected) in [
            // The inputs in another order than written.
            (
                "select 1 from a, b, c where a.id = c.id and b.id = c.x",
                vec!["Inner Join: c.x = b.id", "Inner Join: a.id = c.id"],
            ),
            (
                "select 1 from a cross join b join c on a.id = c.id and b.id = c.x",
                vec!["Inner Join: c.x = b.id", "Inner Join: a.id = c.id"],
            ),
            // Joined as written, where a side has columns of two inputs.
            (
                "select 1 from a join (b join c on b.id = c.id) on (a.id = 1) = (b.x = c.x)",
                vec![
                    "Inner Join: a.id = Int64(1) = b.x = c.x",
                    "Inner Join: b.id = c.id",
                ],
            ),
            (
                "select 1 from a o, a join (b join c on b.id = c.id) on (a.id = 1) = (b.x = c.x) \
                 where o.id = a.id",
                vec![
                    "Inner Join: o.id = a.id",
                    "Inner Join: a.id = Int64(1) = b.x = c.x",
                    "Inner Join: b.id = c.id",
                ],
            ),
            // One table's key can fail in any order.
            (
                "select 1 from a cross join b join c on a.id = 6 / c.id and b.id = c.x",
                vec![
                    "Inner Join: c.x = b.id",
                    "Inner Join: CAST(a.id AS Decimal128(26, 6)) = CAST(snowmock_divide(Int64(6), c.id, Int64(7), Int64(6)) AS Decimal128(26, 6))",
                ],
            ),
            // The `WHERE` doesn't test the key again, nor does the engine derive a key
            // for the other join from it.
            (
                "select 1 from a join b on a.x = b.x join c on a.id = c.id where b.id = c.id + 1",
                vec![
                    "Inner Join: a.id = c.id, CAST(b.id AS Decimal128(38, 0)) = snowmock_add(c.id, Int64(1), Int64(38), Int64(0))",
                    "Inner Join: a.x = b.x",
                ],
            ),
            // A filter instead, where the inputs as written have a cross join.
            (
                "select 1 from a cross join b join c \
                 on a.id = c.id and b.id = c.x and c.id + c.x = a.id + b.id",
                vec![
                    "Inner Join: c.x = b.id Filter: snowmock_add(a.id, b.id, Int64(38), Int64(0)) = snowmock_add(c.id, c.x, Int64(38), Int64(0))",
                    "Inner Join: a.id = c.id",
                ],
            ),
            // The one of a `WHERE` counts too.
            (
                "select 1 from a join (b cross join c) on a.id = b.id + c.id where b.id = c.x",
                vec![
                    "Inner Join: CAST(a.id AS Decimal128(38, 0)) = snowmock_add(b.id, c.id, Int64(38), Int64(0))",
                    "Inner Join: b.id = c.x",
                ],
            ),
            // They have none here, so it isn't one.
            (
                "select 1 from a join (b join c on b.id = c.id) on a.x = b.x and a.id = b.id + c.id",
                vec![
                    "Inner Join: a.x = b.x, CAST(a.id AS Decimal128(38, 0)) = snowmock_add(b.id, c.id, Int64(38), Int64(0))",
                    "Inner Join: b.id = c.id",
                ],
            ),
            // In the subqueries of a key and of another node.
            (
                "select 1 from a join b on a.id = b.id + (select max(a.id) \
                 from a cross join b join c on a.id = c.id and b.id = c.x)",
                vec![
                    "Inner Join: CAST(a.id AS Decimal128(38, 0)) = snowmock_add(b.id, (<subquery>), Int64(38), Int64(0))",
                    "LeftSemi Join: c.x = b.id",
                    "Inner Join: a.id = c.id",
                ],
            ),
            (
                "select (select max(a.id) from a cross join b join c on a.id = c.id and b.id = c.x)",
                vec!["LeftSemi Join: c.x = b.id", "Inner Join: a.id = c.id"],
            ),
            // NULL-safe keys, alone and beside an `=`.
            (
                "select 1 from a cross join b join c \
                 on a.x is not distinct from c.x and b.x is not distinct from c.id",
                vec!["Inner Join: c.id = b.x", "Inner Join: a.x = c.x"],
            ),
            (
                "select 1 from a, b join c on b.x is not distinct from c.x where a.id = c.id",
                vec!["Inner Join: c.x = b.x", "Inner Join: a.id = c.id"],
            ),
            (
                "select 1 from a join b on a.x is not distinct from b.x where a.id = b.id",
                vec!["Inner Join: a.id = b.id Filter: a.x IS NOT DISTINCT FROM b.x"],
            ),
            // The engine makes an inner join of it once the keys are found.
            (
                "select 1 from a left join b on a.x is not distinct from b.x where a.id = b.id",
                vec!["Inner Join: a.x = b.x Filter: b.id = a.id"],
            ),
        ] {
            assert_eq!(joins(query).await, expected, "{query}");
        }
    }
}
