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
//! [`OrderJoins`] takes the rule's place. Each pair keeps its own treatment of NULLs,
//! and one that no join could use is tested in a filter above the tree. The order is
//! the engine's, the first of the inputs left that has a key, with these exceptions:
//!
//! - A key that can fail (`guard.rs`), such as `a.id = COALESCE(c.s::INT, m.x)`, comes
//!   after those that can't: they may exclude the rows on which it fails. It is still
//!   used as a key, since a filter above a cross join would test every combination.
//!   See [`Order::next`].
//! - An `IS NOT DISTINCT FROM` in the `WHERE` is a pair too, if it can't fail.
//! - When a pair needs several inputs on one side, the join can start from these. See
//!   [`Order::other_start`].
//!
//! Only the tree itself is reordered. Whatever ends it (an outer join, a `WITH`, a
//! subquery) is one input, and a key that can fail is used before a join above that
//! excludes its rows.
//!
//! The engine's `extract_equijoin_predicate` has the second fault too: it makes a
//! key of an `=` in a join whose other keys take NULLs as equal. [`ExtractKeys`]
//! leaves such a condition in the join's filter.
//!
//! The engine has fixes for all three after version 56
//! (<https://github.com/apache/datafusion/pull/27066>,
//! <https://github.com/apache/datafusion/pull/27222>). When they are released,
//! [`ExtractKeys`] can go. [`OrderJoins`] can't without a loss: the engine then still
//! joins `a` with every row of `c` and tests the pair at the end, and it takes no care
//! of keys that can fail.

use std::collections::BTreeSet;
use std::mem;
use std::sync::Arc;

use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{DFSchema, NullEquality};
use datafusion::error::Result;
use datafusion::logical_expr::utils::{conjunction, split_conjunction, split_conjunction_owned};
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
    let (mut joins, mut inputs) = (Vec::new(), Vec::new());
    take_apart(top, &mut joins, &mut inputs);
    if joins.is_empty() {
        return Ok(None);
    }
    let mut keys = Pairs::default();
    for join in &joins {
        for (left, right) in &join.on {
            keys.add(left, right, join.null_equality);
        }
    }
    let of_joins = keys.0.len();
    if let Some(condition) = condition {
        keys.add_from(condition, top.schema());
    }
    // The conditions of a join below come first, as written.
    let filters = joins.iter().rev().filter_map(|join| join.filter.as_ref());
    let order = Order::new(
        &keys,
        of_joins,
        filters.chain(condition),
        &inputs,
        top.schema(),
    )?;
    let (mut joined, used) = order.join()?;
    if *top.schema() != *joined.schema() {
        let schema = Arc::clone(top.schema());
        joined = LogicalPlan::Projection(Projection::new_from_schema(Arc::new(joined), schema));
    }

    let mut filters = Vec::new();
    for join in joins.iter().rev() {
        let nulls = join.null_equality;
        let unused = join.on.iter().filter(|(l, r)| !used.has(l, r, nulls));
        filters.extend(unused.map(|(l, r)| equal(l.clone(), r.clone(), nulls)));
        filters.extend(
            join.filter
                .iter()
                .cloned()
                .flat_map(split_conjunction_owned),
        );
    }
    let condition = condition.and_then(|c| without_keys(c.clone(), &used));
    filters.extend(condition.into_iter().flat_map(split_conjunction_owned));
    if let Some(filter) = conjunction(filters) {
        joined = LogicalPlan::Filter(Filter::try_new(filter, Arc::new(joined))?);
    }
    Ok(Some(joined))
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

    /// Adds the `=` that must hold for `condition` to, and the `IS NOT DISTINCT FROM`
    /// that can't fail. The engine tests the latter in a filter above the joins, so one
    /// that can fail may rely on them.
    fn add_from(&mut self, condition: &Expr, schema: &DFSchema) {
        let Expr::BinaryExpr(BinaryExpr { left, op, right }) = condition else {
            return;
        };
        match op {
            Operator::And => {
                self.add_from(left, schema);
                self.add_from(right, schema);
            }
            Operator::Or => {
                let (mut first, mut second) = (Self::default(), Self::default());
                first.add_from(left, schema);
                second.add_from(right, schema);
                for (l, r, nulls) in &first.0 {
                    if second.has(l, r, *nulls) {
                        self.add(l, r, *nulls);
                    }
                }
            }
            _ => {
                if let Some(nulls) = null_treatment(*op)
                    && (*op == Operator::Eq || never_fails(condition, schema))
                {
                    self.add(left, right, nulls);
                }
            }
        }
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
            if null_treatment(b.op).is_some_and(|nulls| used.has(&b.left, &b.right, nulls)) =>
        {
            None
        }
        other => Some(other),
    }
}

/// How keys have to treat NULLs to test a condition with `op`, if they can.
fn null_treatment(op: Operator) -> Option<NullEquality> {
    match op {
        Operator::Eq => Some(NullEquality::NullEqualsNothing),
        Operator::IsNotDistinctFrom => Some(NullEquality::NullEqualsNull),
        _ => None,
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

/// A pair of keys and the inputs that each side reads.
struct Pair {
    left: (Expr, BTreeSet<usize>),
    right: (Expr, BTreeSet<usize>),
    nulls: NullEquality,
    can_fail: bool,
    /// Whether it is from an `ON`, not only from the `WHERE`.
    of_join: bool,
}

impl Pair {
    fn inputs(&self) -> BTreeSet<usize> {
        self.left.1.union(&self.right.1).copied().collect()
    }

    /// The inputs of one side and of the other, both ways round.
    fn sides(&self) -> [(&BTreeSet<usize>, &BTreeSet<usize>); 2] {
        [(&self.left.1, &self.right.1), (&self.right.1, &self.left.1)]
    }
}

/// Some inputs, joined.
struct Part {
    inputs: BTreeSet<usize>,
    plan: LogicalPlan,
}

impl Part {
    fn is_read(&self, by: &BTreeSet<usize>) -> bool {
        !self.inputs.is_disjoint(by)
    }
}

/// The inputs of a tree of inner joins and what is known about their order.
struct Order {
    pairs: Vec<Pair>,
    /// The inputs that each condition reads, those of `pairs` included. Without the
    /// ones that can fail.
    conditions: Vec<BTreeSet<usize>>,
    /// What isn't joined yet.
    rest: Vec<Part>,
    used: Pairs,
}

impl Order {
    /// The first `of_joins` of `keys` are from an `ON`. `schema` has the columns of
    /// all `inputs`.
    fn new<'a>(
        keys: &Pairs,
        of_joins: usize,
        conditions: impl Iterator<Item = &'a Expr>,
        inputs: &[&LogicalPlan],
        schema: &DFSchema,
    ) -> Result<Self> {
        let reads = |expr: &Expr| -> BTreeSet<usize> {
            let input = |c| inputs.iter().position(|i| i.schema().has_column(c));
            expr.column_refs().into_iter().filter_map(input).collect()
        };
        let can_fail = |expr: &Expr| !matches!(expr, Expr::Column(_)) && !never_fails(expr, schema);
        let pair = |(at, (left, right, nulls)): (usize, &(Expr, Expr, NullEquality))| Pair {
            left: (left.clone(), reads(left)),
            right: (right.clone(), reads(right)),
            nulls: *nulls,
            can_fail: can_fail(left) || can_fail(right),
            of_join: at < of_joins,
        };
        let pairs: Vec<Pair> = keys.0.iter().enumerate().map(pair).collect();
        // They matter only beside a key that can fail.
        let conditions = conditions
            .filter(|_| pairs.iter().any(|pair| pair.can_fail))
            .flat_map(split_conjunction)
            .filter(|c| !can_fail(c))
            .map(reads)
            .chain(pairs.iter().filter(|pair| !pair.can_fail).map(Pair::inputs))
            .collect();
        let mut rest = Vec::with_capacity(inputs.len());
        for (at, &input) in inputs.iter().enumerate() {
            rest.push(Part {
                inputs: BTreeSet::from([at]),
                plan: order_joins(input.clone())?.data,
            });
        }
        Ok(Self {
            pairs,
            conditions,
            rest,
            used: Pairs::default(),
        })
    }

    /// Joins all inputs. Also returns the pairs that the joins test.
    fn join(mut self) -> Result<(LogicalPlan, Pairs)> {
        let mut joined = self.rest.remove(0);
        let mut turned = false;
        while !self.rest.is_empty() {
            let next = self.next(&joined);
            if !turned && let Some(start) = self.other_start(&joined, next) {
                let start = self.rest.remove(start);
                self.rest.push(mem::replace(&mut joined, start));
                turned = true;
                continue;
            }
            let part = self.rest.remove(next.unwrap_or(0));
            joined = self.join_with(joined, part)?;
            turned = false;
        }
        Ok((joined.plan, self.used))
    }

    /// The pairs that are keys of a join of `joined` with `part`.
    fn keys(&self, joined: &Part, part: &Part) -> impl Iterator<Item = (&Pair, bool)> {
        let is_key = |(l, r): (&BTreeSet<usize>, &BTreeSet<usize>)| {
            let some = !l.is_empty() && !r.is_empty();
            some && l.is_subset(&joined.inputs) && r.is_subset(&part.inputs)
        };
        let key = move |pair| Pair::sides(pair).into_iter().position(is_key);
        self.pairs
            .iter()
            .filter_map(move |pair| Some((pair, key(pair)? == 1)))
    }

    /// The first part with a key. If that key can fail, these come before it:
    ///
    /// - a later part whose keys can't, unless a pair leads from it to the first other
    ///   than by `joined`. That pair would then be missing in the join, which could
    ///   match far more rows;
    /// - an earlier part that can't get a key any more, but that a condition that can't
    ///   fail reads, as in `FROM p, b JOIN a ON a.id = b.s::INT WHERE b.day >= p.lo`.
    fn next(&self, joined: &Part) -> Option<usize> {
        let mut waiting: Vec<usize> = Vec::new();
        let mut groups = Vec::new();
        for (at, part) in self.rest.iter().enumerate() {
            let mut keys = self.keys(joined, part).peekable();
            if keys.peek().is_none() {
                continue;
            }
            if keys.any(|(pair, _)| pair.can_fail) {
                if waiting.is_empty() {
                    groups = self.groups(joined);
                }
                waiting.push(at);
            } else if waiting.iter().all(|&w| groups.get(w) != groups.get(at)) {
                return Some(at);
            }
        }
        let first = waiting.first().copied()?;
        let before = |&at: &usize| !self.may_get_key(joined, at) && self.is_compared(joined, at);
        Some((0..first).find(before).unwrap_or(first))
    }

    /// Whether a condition that can't fail is ready once `joined` is joined with the
    /// part `at` of the rest.
    fn is_compared(&self, joined: &Part, at: usize) -> bool {
        self.rest.get(at).is_some_and(|part| {
            let compares = |c: &BTreeSet<usize>| joined.is_read(c) && part.is_read(c);
            let ready = |c: &BTreeSet<usize>| {
                c.iter()
                    .all(|input| joined.inputs.contains(input) || part.inputs.contains(input))
            };
            self.conditions.iter().any(|c| compares(c) && ready(c))
        })
    }

    /// For each part of the rest the first one that pairs lead to without `joined`.
    fn groups(&self, joined: &Part) -> Vec<usize> {
        let mut groups: Vec<usize> = (0..self.rest.len()).collect();
        for pair in &self.pairs {
            if joined.is_read(&pair.left.1) || joined.is_read(&pair.right.1) {
                continue;
            }
            let parts = self.rest.iter().zip(&groups);
            let read = parts.filter(|(p, _)| p.is_read(&pair.left.1) || p.is_read(&pair.right.1));
            let read: BTreeSet<usize> = read.map(|(_, &group)| group).collect();
            if let Some(&first) = read.first() {
                for group in groups.iter_mut().filter(|group| read.contains(group)) {
                    *group = first;
                }
            }
        }
        groups
    }

    /// Where to start instead, so that a pair of `joined` with several other parts
    /// is a key: these have to be joined with each other first. This is so if no
    /// part has a key (`next`), or if the pair of an `ON` would be left over, and the
    /// other parts have keys between them. A pair that can fail is rather left over
    /// than used together with a key that may exclude its rows.
    fn other_start(&self, joined: &Part, next: Option<usize>) -> Option<usize> {
        let mut groups = None;
        for pair in &self.pairs {
            for (left, right) in pair.sides() {
                if left.is_empty() || !left.is_subset(&joined.inputs) || joined.is_read(right) {
                    continue;
                }
                let parts = self.rest.iter().enumerate();
                let mut parts = parts
                    .filter(|(_, part)| part.is_read(right))
                    .map(|(at, _)| at);
                let Some(first) = parts.next() else { continue };
                let Some(next) = next else {
                    return Some(first);
                };
                let others: Vec<usize> = parts.collect();
                if !pair.of_join || others.is_empty() || !(first == next || others.contains(&next))
                {
                    continue;
                }
                let mut parts = others.iter().chain([&first]);
                if pair.can_fail && parts.any(|&at| self.is_excluded(joined, at, left)) {
                    continue;
                }
                let groups = groups.get_or_insert_with(|| self.groups(joined));
                if others.iter().all(|&at| groups.get(at) == groups.get(first)) {
                    return Some(next);
                }
            }
        }
        None
    }

    /// Whether `joined` has a key that can't fail for the part `at` of the rest, from
    /// other inputs than `left`.
    fn is_excluded(&self, joined: &Part, at: usize, left: &BTreeSet<usize>) -> bool {
        self.rest.get(at).is_some_and(|part| {
            self.keys(joined, part).any(|(pair, swapped)| {
                let key = if swapped { &pair.right } else { &pair.left };
                !pair.can_fail && key.1.is_disjoint(left)
            })
        })
    }

    /// Whether a pair reads the part `at` of the rest, which has no key yet, and a
    /// further one.
    fn may_get_key(&self, joined: &Part, at: usize) -> bool {
        self.rest.get(at).is_some_and(|part| {
            let known = |i: &usize| joined.inputs.contains(i) || part.inputs.contains(i);
            let mut pairs = self.pairs.iter().map(Pair::inputs);
            pairs.any(|inputs| part.is_read(&inputs) && !inputs.iter().all(known))
        })
    }

    fn join_with(&mut self, joined: Part, part: Part) -> Result<Part> {
        let (mut on, mut null_safe) = (Vec::new(), Vec::new());
        let mut used = Vec::new();
        for (pair, swapped) in self.keys(&joined, &part) {
            let (mut left, mut right) = (pair.left.0.clone(), pair.right.0.clone());
            used.push((left.clone(), right.clone(), pair.nulls));
            if swapped {
                mem::swap(&mut left, &mut right);
            }
            match pair.nulls {
                NullEquality::NullEqualsNothing => on.push((left, right)),
                NullEquality::NullEqualsNull => null_safe.push((left, right)),
            }
        }
        self.used.0.extend(used);
        // A join has one treatment of NULLs for all its keys.
        let mut null_equality = NullEquality::NullEqualsNothing;
        let mut filter = None;
        if on.is_empty() && !null_safe.is_empty() {
            null_equality = NullEquality::NullEqualsNull;
            on = null_safe;
        } else {
            let null_safe = null_safe.into_iter();
            filter = conjunction(null_safe.map(|(l, r)| equal(l, r, NullEquality::NullEqualsNull)));
        }
        let schema = build_join_schema(joined.plan.schema(), part.plan.schema(), &JoinType::Inner)?;
        let join = LogicalPlan::Join(Join {
            left: Arc::new(joined.plan),
            right: Arc::new(part.plan),
            on,
            filter,
            join_type: JoinType::Inner,
            join_constraint: JoinConstraint::On,
            schema: Arc::new(schema),
            null_equality,
            null_aware: false,
            null_aware_value_keys: 0,
        });
        Ok(Part {
            inputs: joined.inputs.union(&part.inputs).copied().collect(),
            // A key can have a subquery.
            plan: join.map_uncorrelated_subqueries(order_joins)?.data,
        })
    }
}

/// Collects the inner joins at the top of `plan` and the inputs below them, left to
/// right.
fn take_apart<'a>(
    plan: &'a LogicalPlan,
    joins: &mut Vec<&'a Join>,
    inputs: &mut Vec<&'a LogicalPlan>,
) {
    match plan {
        LogicalPlan::Join(join) if join.join_type == JoinType::Inner => {
            joins.push(join);
            take_apart(&join.left, joins, inputs);
            take_apart(&join.right, joins, inputs);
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

    /// A key that can fail is read after every condition that can't, in any order of
    /// the tables.
    #[test]
    fn keys_that_can_fail_come_last() {
        const TABLES: &str = "with \
            m as (select * from (values (1, 1), (2, 2), (3, 3), (4, null)) m(id, x)), \
            y as (select * from (values (1, 'x', 1), (2, '1', 5), (3, 'x', 9), (4, '2', 6), \
                (null, null, null)) y(id, s, k)), \
            z as (select * from (values (1, 1), (2, 2), (3, 3), (4, null)) z(id, x)), \
            d as (select * from (values (2), (4)) d(id)), \
            p as (select * from (values (3)) p(lo)), \
            q as (select * from (values (8)) q(hi))";
        const CHAIN: &str = "y join z on y.id = z.id join m on m.id = coalesce(y.s::int, z.x)";
        for from in [
            // Another table has a key.
            format!("d, {CHAIN} where d.id = y.id"),
            format!("d join ({CHAIN}) on d.id = y.id"),
            format!("{CHAIN} join d on d.id = y.id"),
            format!("{CHAIN} join z e on e.id = y.id join d on d.id = e.id"),
            "m join (y join z on y.id = z.id) on m.id = coalesce(y.s::int, z.x) \
             join d on d.id = y.id"
                .to_string(),
            "y join m on m.id = y.s::int join d on d.id = y.id".to_string(),
            // It has none, but another condition.
            format!("p, {CHAIN} where y.k >= p.lo and y.k < 9"),
            format!("p, q, {CHAIN} where y.k >= p.lo and y.k <= q.hi"),
            "p, y join m on m.id = y.s::int where y.k >= p.lo and y.k < 9".to_string(),
            "m, y, z, p where y.id = z.id and m.id = coalesce(y.s::int, z.x) \
             and y.k >= p.lo and y.k < 9"
                .to_string(),
            "q, m, y, z, p where y.id = z.id and m.id = coalesce(y.s::int, z.x) \
             and y.k >= p.lo and y.k <= q.hi"
                .to_string(),
            "q, m, p, y, z where y.id = z.id and m.id = coalesce(y.s::int, z.x) \
             and y.k >= p.lo and y.k <= q.hi"
                .to_string(),
            // It has an `=`, but none that can be a key.
            "m, y, z, (select * from (values (3), (2)) e(k)) e where y.id = z.id \
             and m.id = coalesce(y.s::int, z.x) and e.k + z.id = y.k"
                .to_string(),
            "y join z on y.id = z.id join (select * from (values (3), (2)) e(k)) e \
             on e.k + z.id = y.k join m on m.id = coalesce(y.s::int, z.x)"
                .to_string(),
            // A NULL-safe key is one, also in the `WHERE`.
            "(select k - 3 as k, id from y where id in (2, 4)) e, y cross join z cross join m \
             where e.id is not distinct from y.id and e.k = coalesce(y.s::int, z.x) + 1 \
             and y.id = z.id and m.id = 1"
                .to_string(),
            // Unless it can fail: then it stays in the filter.
            "m, y join d on d.id = y.id where m.id is not distinct from y.s::int".to_string(),
            // The key is left over for a filter.
            "m join (y join z on y.id = z.id \
             join (select * from (values (2, 1), (4, 2)) e(id, m)) e on e.id = y.id) \
             on m.id = coalesce(y.s::int, z.x) where e.m = m.id"
                .to_string(),
            "m join y on m.x = y.k - 4 or y.k = 6 join z on z.id = y.id \
             where y.k >= 3 and y.k < 9 and m.id = coalesce(y.s::int, z.x)"
                .to_string(),
        ] {
            check(&[(&format!("{TABLES} select y.id from {from}"), &["2", "4"])]);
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

    async fn have_joins<const N: usize>(cases: [(&str, Vec<&str>); N]) {
        for (query, expected) in cases {
            assert_eq!(joins(query).await, expected, "{query}");
        }
    }

    #[tokio::test]
    async fn every_join_has_a_key_where_one_can() {
        let cases = [
            // The inputs in another order than written.
            (
                "select 1 from a, b, c where a.id = c.id and b.id = c.x",
                vec!["Inner Join: c.x = b.id", "Inner Join: a.id = c.id"],
            ),
            (
                "select 1 from a cross join b join c on a.id = c.id and b.id = c.x",
                vec!["Inner Join: c.x = b.id", "Inner Join: a.id = c.id"],
            ),
            // The inputs of a side with columns of two come first.
            (
                "select 1 from a join (b join c on b.id = c.id) on (a.id = 1) = (b.x = c.x)",
                vec![
                    "Inner Join: b.x = c.x = a.id = Int64(1)",
                    "Inner Join: b.id = c.id",
                ],
            ),
            (
                "select 1 from a o, a join (b join c on b.id = c.id) on (a.id = 1) = (b.x = c.x) \
                 where o.id = a.id",
                vec![
                    "Inner Join: b.x = c.x = a.id = Int64(1)",
                    "Inner Join: b.id = c.id",
                    "Inner Join: o.id = a.id",
                ],
            ),
            // A key that can fail is one too.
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
            // A filter instead, where those have no key of their own.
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
                    "Inner Join: snowmock_add(b.id, c.id, Int64(38), Int64(0)) = CAST(a.id AS Decimal128(38, 0))",
                    "Inner Join: b.id = c.x",
                ],
            ),
            // Before another key of the first input, which would leave this one over.
            (
                "select 1 from a join (b join c on b.id = c.id) on a.x = b.x and a.id = b.id + c.id",
                vec![
                    "Inner Join: b.x = a.x, snowmock_add(b.id, c.id, Int64(38), Int64(0)) = CAST(a.id AS Decimal128(38, 0))",
                    "Inner Join: b.id = c.id",
                ],
            ),
            // Not from the `WHERE`: the filter tests it.
            (
                "select 1 from a join b on a.x = b.x join c on b.id = c.id \
                 where a.id = b.id + c.id",
                vec![
                    "Inner Join: b.id = c.id Filter: CAST(a.id AS Decimal128(38, 0)) = snowmock_add(b.id, c.id, Int64(38), Int64(0))",
                    "Inner Join: a.x = b.x",
                ],
            ),
            // Nor where the others have no key between them.
            (
                "select 1 from a join (b cross join c) \
                 on a.id = b.id and a.x = c.id and a.id + a.x = b.id + c.id",
                vec![
                    "Inner Join: a.x = c.id Filter: snowmock_add(a.id, a.x, Int64(38), Int64(0)) = snowmock_add(b.id, c.id, Int64(38), Int64(0))",
                    "Inner Join: a.id = b.id",
                ],
            ),
            // But if nothing else has a key, they come first.
            (
                "select 1 from a join (b join c on b.id < c.id) on a.id = b.id + c.id",
                vec![
                    "Inner Join: snowmock_add(b.id, c.id, Int64(38), Int64(0)) = CAST(a.id AS Decimal128(38, 0))",
                    "Inner Join:  Filter: b.id < c.id",
                ],
            ),
        ];
        have_joins(cases).await;
    }

    #[tokio::test]
    async fn a_key_that_can_fail_is_no_filter() {
        let cases = [
            // `c` waits for `b`, whose key can fail: its own key alone matches more.
            (
                "select 1 from a join b on b.id = 6 / a.id join c on c.x = a.x and c.id = b.x",
                vec![
                    "Inner Join: a.x = c.x, b.x = c.id",
                    "Inner Join: CAST(snowmock_divide(Int64(6), a.id, Int64(7), Int64(6)) AS Decimal128(26, 6)) = CAST(b.id AS Decimal128(26, 6))",
                ],
            ),
            // Another key of `a` alone matches more too.
            (
                "select 1 from a join (b join c on b.id = c.id) on a.x = b.x and a.id = b.id / c.x",
                vec![
                    "Inner Join: b.x = a.x, snowmock_divide(b.id, c.x, Int64(38), Int64(6)) = CAST(a.id AS Decimal128(38, 6))",
                    "Inner Join: b.id = c.id",
                ],
            ),
            // A key of another table doesn't change that if it can fail itself, or if
            // the one over two can't.
            (
                "select 1 from a o join a on o.id = a.id join (b join c on b.id = c.id) \
                 on o.x = 6 / b.x and a.id = b.id / c.x",
                vec![
                    "Inner Join: CAST(snowmock_divide(Int64(6), b.x, Int64(7), Int64(6)) AS Decimal128(26, 6)) = CAST(o.x AS Decimal128(26, 6)), snowmock_divide(b.id, c.x, Int64(38), Int64(6)) = CAST(a.id AS Decimal128(38, 6))",
                    "Inner Join: b.id = c.id",
                    "Inner Join: o.id = a.id",
                ],
            ),
            (
                "select 1 from a o join a on o.id = a.id join (b join c on b.id = c.id) \
                 on o.x = b.x and a.id = b.id + c.x",
                vec![
                    "Inner Join: b.x = o.x, snowmock_add(b.id, c.x, Int64(38), Int64(0)) = CAST(a.id AS Decimal128(38, 0))",
                    "Inner Join: b.id = c.id",
                    "Inner Join: o.id = a.id",
                ],
            ),
            // Before a key that can fail only what a condition that can't compares, and
            // no input that gets a key later.
            (
                "select 1 from a cross join c join b on b.id = 6 / a.id",
                vec![
                    "Cross Join:",
                    "Inner Join: CAST(snowmock_divide(Int64(6), a.id, Int64(7), Int64(6)) AS Decimal128(26, 6)) = CAST(b.id AS Decimal128(26, 6))",
                ],
            ),
            (
                "select 1 from a join c on 6 / a.id < c.id join b on b.id = 6 / a.id",
                vec![
                    "Inner Join:  Filter: CAST(snowmock_divide(Int64(6), a.id, Int64(7), Int64(6)) AS Decimal128(26, 6)) < CAST(c.id AS Decimal128(26, 6))",
                    "Inner Join: CAST(snowmock_divide(Int64(6), a.id, Int64(7), Int64(6)) AS Decimal128(26, 6)) = CAST(b.id AS Decimal128(26, 6))",
                ],
            ),
            (
                "select 1 from a join c on a.x < c.x join b on b.id = 6 / a.id and b.x = c.id",
                vec![
                    "Inner Join: b.x = c.id Filter: a.x < c.x",
                    "Inner Join: CAST(snowmock_divide(Int64(6), a.id, Int64(7), Int64(6)) AS Decimal128(26, 6)) = CAST(b.id AS Decimal128(26, 6))",
                ],
            ),
        ];
        have_joins(cases).await;
    }

    #[tokio::test]
    async fn other_joins_than_those_at_the_top_have_keys() {
        let cases = [
            // In an input of the tree.
            (
                "select 1 from a join (b left join (a o cross join b p join c on o.id = c.id \
                 and p.id = c.x) on b.id = c.id) on a.id = b.id and c.id is null",
                vec![
                    "Inner Join: a.id = b.id",
                    "Filter: c.id IS NULL",
                    "Left Join: b.id = c.id",
                    "Inner Join: c.x = p.id",
                    "Inner Join: o.id = c.id",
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
        ];
        have_joins(cases).await;
    }

    #[tokio::test]
    async fn null_safe_conditions_are_keys_too() {
        let cases = [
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
        ];
        have_joins(cases).await;
    }
}
