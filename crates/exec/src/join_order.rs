//! Inner joins in the engine's order, or in another one where that loses a condition.
//!
//! The engine's `eliminate_cross_join` takes a tree of inner joins apart into its
//! inputs and its pairs of keys (the `=` of each `ON`, and those of the `WHERE`
//! above), and joins the inputs again: always the first one left that has a key, or
//! else the first one left. Up to version 56.0.0 it went wrong twice (#361):
//!
//! - It dropped a pair of an `ON` that no step can use. In `a JOIN (c JOIN m ON …)
//!   ON a.id = c.id + m.id` it joins `a` with `c` first, and then no single input
//!   has all of `c.id + m.id`: the statement returned every combination of rows.
//! - It gave all joins of the new tree the top join's treatment of NULLs, so with
//!   both `=` and `IS NOT DISTINCT FROM` in one tree, either could
//!   be evaluated as the other.
//!
//! Version 56.1.0 has both mended (<https://github.com/apache/datafusion/pull/27066>):
//! it tests such a pair in a filter above the tree. It still joins `a` with every row of
//! `c` first.
//!
//! [`OrderJoins`] takes the rule's place. Each pair keeps its own treatment of NULLs.
//! Apart from that, a tree whose pairs all fit the engine's order gets the joins that the
//! engine gives it, unless it is small and has a key that can fail (see below). Its filters
//! are written as before 56.1.0: two where the engine has one, the conditions of the joins
//! in another order, and a pair that treats NULLs otherwise than the keys of its step in
//! the join's filter, where the engine has it above the tree. A tree
//! that loses one gets the order with the fewest cross joins and then the fewest pairs left
//! over, for which a filter above the tree is added. In it a key that can fail (`guard.rs`)
//! comes after those that can't, since these may exclude the rows on which it fails.
//!
//! With as many cross joins in both, the engine's order stays if the catalog's row counts
//! and ranges of whole numbers say that it has far fewer rows between the joins (#374). The
//! new one can start with a key of few values: `b` and `a` by their five regions, where
//! the engine has ten rows of `s` first. Nor is the engine's always the better one.
//!
//! Both orders are stable: joined one by one, the inputs come out in the same order
//! when the rule sees the tree again.
//!
//! A small tree with a key that can fail, such as a text converted to a number, also gets
//! another order if that computes each such key after all the joins that come before it in
//! the engine's order, and one after more ([`fails_on_fewer_rows`], #366). The other side
//! of such a key's join must be a table that surely has rows ([`filled`]): with an empty one
//! the engine may compute no key at all. Small means that
//! the tables are known and can't give many rows in any order ([`are_small`]).
//!
//! The engine's `extract_equijoin_predicate` has the second fault too: it makes a
//! key of an `=` in a join whose other keys take NULLs as equal. [`ExtractKeys`]
//! leaves such a condition in the join's filter.
//!
//! The engine has a fix for that after version 56.1.0
//! (<https://github.com/apache/datafusion/pull/27222>). When it is released,
//! [`ExtractKeys`] can go.

use crate::typing::TypeOf as _;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::mem;
use std::ptr;
use std::sync::Arc;

use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{Column, DFSchema, NullEquality};
use datafusion::datasource::DefaultTableSource;
use datafusion::error::Result;
use datafusion::logical_expr::utils::{can_hash, conjunction, split_conjunction};
use datafusion::logical_expr::{
    BinaryExpr, Expr, Filter, Join, JoinConstraint, JoinType, LogicalPlan, Operator, Projection,
    binary_expr, build_join_schema,
};
use datafusion::optimizer::optimizer::ApplyOrder;
use datafusion::optimizer::{OptimizerConfig, OptimizerRule};

use crate::guard::never_fails;
use crate::table::SnowTable;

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
    let of_joins = keys.list.len();
    if let Some(condition) = condition {
        keys.add_from(condition);
    }
    let mut pairs = Vec::with_capacity(keys.list.len());
    for key in &keys.list {
        if can_hash(&key.0.type_of(top.schema())?) {
            pairs.push(Pair::new(key, &inputs, top.schema()));
        }
    }
    let mut filters: Vec<Expr> = joins
        .iter()
        .filter_map(|join| join.filter.clone())
        .collect();
    // The engine had the last one second up to 56.1.0. It stays so: the order of the
    // conditions can decide which of them fails first.
    if let Some(others @ [_, ..]) = filters.get_mut(1..) {
        others.rotate_right(1);
    }

    // The conditions of the joins that nothing tests in an order.
    let lost = |used: &Pairs, filters: &[Expr]| -> Vec<Expr> {
        let tested = |pair: Expr| {
            let mut all = filters.iter().chain(condition).flat_map(split_conjunction);
            all.any(|other| *other == pair)
        };
        let keys = keys.list.iter().take(of_joins);
        let unused = keys.filter(|(l, r, nulls)| !used.has(l, r, *nulls));
        unused
            .filter(|(l, r, nulls)| !tested(equal(l, r, *nulls)) && !tested(equal(r, l, *nulls)))
            .map(|(l, r, nulls)| equal(l, r, *nulls))
            .collect()
    };
    let fails = |e: &Expr| !never_fails(e, top.schema());
    let mut steps = order_from(0, inputs.len(), &pairs, false);
    let mut used = used_in(&steps);
    if !lost(&used, &filters).is_empty() {
        let orders = (0..inputs.len()).map(|start| order_from(start, inputs.len(), &pairs, true));
        // The first of the best.
        let best = orders.min_by_key(|steps| cost(steps)).unwrap_or_default();
        // The engine's order loses a condition, but a filter can test that. With as many
        // cross joins it can still be the one with far fewer rows between the joins. It
        // has no regard for conditions that can fail, so there must be none.
        let is_smaller = cost(&best).0 == cost(&steps).0
            && matches!(
                (rows_between(&steps, &inputs, true), rows_between(&best, &inputs, false)),
                (Some(engine), Some(best)) if engine * FEWER < best
            )
            && !pairs.iter().any(Pair::can_fail)
            && !filters.iter().chain(condition).any(fails);
        if !is_smaller {
            steps = best;
        }
    } else if pairs.iter().any(Pair::can_fail)
        && are_small(&inputs)
        // It could be a key when the rule sees the new order.
        && !filters.iter().any(fails)
    {
        let conditions: Vec<&Expr> = filters.iter().chain(condition).collect();
        let filled = filled(&inputs, &pairs, &conditions);
        let orders = (0..inputs.len()).map(|start| order_from(start, inputs.len(), &pairs, true));
        let better = orders.filter(|order| {
            cost(order).0 <= cost(&steps).0 && fails_on_fewer_rows(order, &steps, &filled)
        });
        if let Some(best) = better.min_by_key(|order| cost(order)) {
            steps = best;
        }
    }
    used = used_in(&steps);
    let lost = lost(&used, &filters);
    filters.extend(lost);

    let mut steps = steps.into_iter();
    let Some((first, _)) = steps.next() else {
        return Ok(None);
    };
    let mut joined = order_joins(inputs[first].clone())?.data;
    for (at, keys) in steps {
        let input = order_joins(inputs[at].clone())?.data;
        joined = join(joined, input, at, &keys)?;
    }
    if *top.schema() != *joined.schema() {
        let schema = Arc::clone(top.schema());
        joined = LogicalPlan::Projection(Projection::new_from_schema(Arc::new(joined), schema));
    }
    let condition = condition.and_then(|condition| without_keys(condition.clone(), &used));
    for filter in conjunction(filters).into_iter().chain(condition) {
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

type Key = (Expr, Expr, NullEquality);

/// Pairs of join keys, in the order they were added.
#[derive(Default)]
struct Pairs {
    list: Vec<Key>,
    /// The places in the list by [`hash`]: a statement can have thousands of pairs.
    places: HashMap<u64, Vec<usize>>,
}

/// The same for a pair either way round.
fn hash(left: &Expr, right: &Expr) -> u64 {
    let of = |expr: &Expr| {
        let mut hasher = DefaultHasher::new();
        expr.hash(&mut hasher);
        hasher.finish()
    };
    of(left).wrapping_add(of(right))
}

impl Pairs {
    /// Whether the pair is there, either way round.
    fn has(&self, left: &Expr, right: &Expr, nulls: NullEquality) -> bool {
        let places = self.places.get(&hash(left, right));
        places.into_iter().flatten().any(|at| {
            let (l, r, n) = &self.list[*at];
            *n == nulls && ((l == left && r == right) || (l == right && r == left))
        })
    }

    fn add(&mut self, left: &Expr, right: &Expr, nulls: NullEquality) {
        if !self.has(left, right, nulls) {
            let places = self.places.entry(hash(left, right)).or_default();
            places.push(self.list.len());
            self.list.push((left.clone(), right.clone(), nulls));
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
                for (l, r, nulls) in &first.list {
                    if second.has(l, r, *nulls) {
                        self.add(l, r, *nulls);
                    }
                }
            }
            _ => {}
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
            if b.op == Operator::Eq
                && used.has(&b.left, &b.right, NullEquality::NullEqualsNothing) =>
        {
            None
        }
        other => Some(other),
    }
}

/// The condition that the keys `left` and `right` test.
fn equal(left: &Expr, right: &Expr, nulls: NullEquality) -> Expr {
    let op = match nulls {
        NullEquality::NullEqualsNothing => Operator::Eq,
        NullEquality::NullEqualsNull => Operator::IsNotDistinctFrom,
    };
    binary_expr(left.clone(), op, right.clone())
}

/// A pair of keys and the inputs that each side reads.
struct Pair<'a> {
    key: &'a Key,
    left: BTreeSet<usize>,
    right: BTreeSet<usize>,
    /// Whether the left and the right key can fail.
    fails: [bool; 2],
}

impl<'a> Pair<'a> {
    fn new(key: &'a Key, inputs: &[&LogicalPlan], schema: &DFSchema) -> Self {
        let reads = |expr: &Expr| {
            let input = |c| inputs.iter().position(|i| i.schema().has_column(c));
            expr.column_refs().into_iter().filter_map(input).collect()
        };
        let (left, right): (BTreeSet<_>, BTreeSet<_>) = (reads(&key.0), reads(&key.1));
        // Otherwise it is no key of a join.
        let is_key = !left.is_empty() && !right.is_empty();
        let fails =
            |key: &Expr| is_key && !matches!(key, Expr::Column(_)) && !never_fails(key, schema);
        Self {
            key,
            fails: [fails(&key.0), fails(&key.1)],
            left,
            right,
        }
    }

    fn can_fail(&self) -> bool {
        self.fails.contains(&true)
    }

    /// The further input that this is a key for in a join with those in `joined`.
    fn joins(&self, joined: &BTreeSet<usize>) -> Option<usize> {
        let sides = [(&self.left, &self.right), (&self.right, &self.left)];
        sides.into_iter().find_map(|(known, new)| {
            let input = *new.first()?;
            let is_key = new.len() == 1 && !known.is_empty() && known.is_subset(joined);
            (is_key && !joined.contains(&input)).then_some(input)
        })
    }
}

/// The next input to join and its keys.
type Step<'a> = (usize, Vec<&'a Pair<'a>>);

/// The inputs from `start` on: always the first one that has a key, or else the next one
/// after `start`. With `safe_first` one whose keys can fail comes after those whose keys can't.
fn order_from<'a>(
    start: usize,
    count: usize,
    pairs: &'a [Pair],
    safe_first: bool,
) -> Vec<Step<'a>> {
    let mut joined = BTreeSet::from([start]);
    let mut steps = vec![(start, Vec::new())];
    while let Some(first) = (start..count)
        .chain(0..start)
        .find(|input| !joined.contains(input))
    {
        let mut keys: BTreeMap<usize, Vec<&Pair>> = BTreeMap::new();
        for pair in pairs {
            if let Some(input) = pair.joins(&joined) {
                keys.entry(input).or_default().push(pair);
            }
        }
        let next = keys
            .into_iter()
            .min_by_key(|(_, keys)| safe_first && keys.iter().any(|pair| pair.can_fail()));
        let step = next.unwrap_or((first, Vec::new()));
        joined.insert(step.0);
        steps.push(step);
    }
    steps
}

/// The number of cross joins, and less for more pairs that are keys.
fn cost(steps: &[Step]) -> (usize, Reverse<usize>) {
    let keys = steps.iter().map(|(_, keys)| keys.len());
    let cross = keys.clone().filter(|&keys| keys == 0).count();
    (cross, Reverse(keys.sum()))
}

/// The most rows that the joins of a tree may give for it to get another order because of
/// a key that can fail.
const SMALL: u64 = 1_000_000;

/// The most inputs of such a tree: the search for an order tries each one as the first.
const FEW: usize = 20;

/// Whether the inputs are few and known to have so few rows that they can be joined in any
/// order, whatever values their keys have.
fn are_small(inputs: &[&LogicalPlan]) -> bool {
    let mut rows = 1_u64;
    inputs.len() <= FEW
        && inputs.iter().all(|input| {
            let Some((table, _)) = table_of(input, None) else {
                return false;
            };
            rows = rows.saturating_mul(table.rows().max(1));
            rows <= SMALL
        })
}

/// The inputs that surely have rows for a key that can fail: tables with rows, which no
/// filter reads, neither below the joins nor in `conditions`, which hold above them. Any
/// other kind of key could bring a filter from another input.
fn filled(inputs: &[&LogicalPlan], pairs: &[Pair], conditions: &[&Expr]) -> BTreeSet<usize> {
    let is_filtered = |at: usize, input: &LogicalPlan| {
        let mut conditions = conditions.iter().copied().flat_map(split_conjunction);
        let of_input = |c: &Column| input.schema().has_column(c);
        let mut pairs = pairs.iter();
        conditions.any(|condition| condition.column_refs().into_iter().all(of_input))
            || pairs.any(|p| !p.can_fail() && (p.left.contains(&at) || p.right.contains(&at)))
    };
    let has_rows = |input: &LogicalPlan| {
        let mut plan = input;
        loop {
            plan = match plan {
                LogicalPlan::SubqueryAlias(alias) => &alias.input,
                LogicalPlan::Projection(projection) => &projection.input,
                LogicalPlan::TableScan(scan) => {
                    break scan.filters.is_empty()
                        && scan.fetch.is_none()
                        && table_of(plan, None).is_some_and(|(table, _)| table.rows() > 0);
                }
                _ => break false,
            }
        }
    };
    let inputs = inputs.iter().enumerate();
    inputs
        .filter(|(at, input)| has_rows(input) && !is_filtered(*at, input))
        .map(|(at, _)| at)
        .collect()
}

/// Whether `order` computes each key that can fail after all the joins that come before it
/// in `than`, and one after more of them: each join can exclude the rows on which it fails.
/// A key may only move if its other side is one of the `filled` inputs, since the engine
/// needn't compute it when that side is empty.
fn fails_on_fewer_rows(order: &[Step], than: &[Step], filled: &BTreeSet<usize>) -> bool {
    let than = computed(than);
    let mut now = computed(order);
    let mut is_better = false;
    for (key, before) in &than {
        // A pair that is no key any more is tested above the joins.
        let Some(after) = now.remove(key) else {
            is_better = true;
            continue;
        };
        if after.joined == before.joined && after.other == before.other {
            continue;
        }
        let is_filled = before.other.len() == 1 && before.other.is_subset(filled);
        if !is_filled || !before.joined.is_subset(&after.joined) {
            return false;
        }
        is_better |= after.joined.len() > before.joined.len();
    }
    // What is left was tested above the joins.
    is_better && now.is_empty()
}

/// Where a key is computed.
struct Computed {
    /// The inputs that are joined by then: those before the join, or only the next one.
    joined: BTreeSet<usize>,
    /// The inputs on the other side of the join.
    other: BTreeSet<usize>,
}

/// The keys that can fail, each as its pair and side.
fn computed(steps: &[Step]) -> HashMap<(*const Key, usize), Computed> {
    let mut joined = BTreeSet::new();
    let mut computed = HashMap::new();
    for (at, pairs) in steps {
        for pair in pairs {
            for (side, reads) in [&pair.left, &pair.right].into_iter().enumerate() {
                if pair.fails[side] {
                    let (mut joined, mut other) = (joined.clone(), BTreeSet::from([*at]));
                    if reads.contains(at) {
                        mem::swap(&mut joined, &mut other);
                    }
                    let place = (ptr::from_ref(pair.key), side);
                    computed.insert(place, Computed { joined, other });
                }
            }
        }
        joined.insert(*at);
    }
    computed
}

/// How many times fewer rows the engine's order must have to stay. The estimates are
/// rough: a range says how many values a key has at most, not how many it has.
const FEWER: f64 = 10.0;

/// About how many rows the joins but the last one give together, if the tables are known.
/// The last one gives the same in every order. Conditions of the inputs don't count.
/// A key whose number of values isn't known counts as unique, which makes the result too
/// small if it isn't. With `all_known` there is no result then.
#[allow(clippy::cast_precision_loss)] // an estimate
fn rows_between(steps: &[Step], inputs: &[&LogicalPlan], all_known: bool) -> Option<f64> {
    let mut steps = steps.iter();
    let rows = |at: usize| Some(table_of(inputs[at], None)?.0.rows() as f64);
    let mut joined = rows(steps.next()?.0)?;
    let mut all = 0.0;
    let between = steps.len().saturating_sub(1);
    for (at, pairs) in steps.take(between) {
        joined *= rows(*at)?;
        for pair in pairs {
            // Each value of the side with more of them meets as many rows of the other.
            let sides = [(&pair.key.0, &pair.left), (&pair.key.1, &pair.right)];
            let values = sides.map(|(key, reads)| values_of(key, reads, inputs, all_known));
            joined /= values[0]?.max(values[1]?).max(1.0);
        }
        all += joined;
    }
    Some(all)
}

/// The most values that `key` can have, which reads these inputs: as many as rows if
/// nothing else is known, or `None` with `known`.
#[allow(clippy::cast_precision_loss)] // an estimate
fn values_of(
    key: &Expr,
    reads: &BTreeSet<usize>,
    inputs: &[&LogicalPlan],
    known: bool,
) -> Option<f64> {
    let mut rows = 1.0_f64;
    for at in reads {
        rows = rows.max(table_of(inputs[*at], None)?.0.rows() as f64);
    }
    let mut key = key;
    while let Expr::Cast(cast) = key {
        key = &cast.expr;
    }
    let (Expr::Column(column), Some(at)) = (key, reads.first()) else {
        return (!known).then_some(rows);
    };
    let most = table_of(inputs[*at], Some(column))
        .and_then(|(table, name)| table.most_values(name.as_deref()?));
    match most {
        Some(most) => Some(rows.min(most as f64)),
        None => (!known).then_some(rows),
    }
}

/// The table whose rows `plan` gives, all or some of them, with the name that `column` of
/// `plan` has there. `None` if it isn't one table.
fn table_of<'a>(
    mut plan: &'a LogicalPlan,
    column: Option<&Column>,
) -> Option<(&'a SnowTable, Option<String>)> {
    // The place of the column in the schema of `plan`.
    let mut at = column.and_then(|column| plan.schema().maybe_index_of_column(column));
    loop {
        plan = match plan {
            LogicalPlan::SubqueryAlias(alias) => &alias.input,
            LogicalPlan::Filter(filter) => &filter.input,
            LogicalPlan::Projection(projection) => {
                at = at.and_then(|at| match projection.expr.get(at)?.clone().unalias() {
                    Expr::Column(column) => {
                        projection.input.schema().maybe_index_of_column(&column)
                    }
                    _ => None,
                });
                &projection.input
            }
            LogicalPlan::TableScan(scan) => {
                let source = scan.source.downcast_ref::<DefaultTableSource>()?;
                let table = source.table_provider.downcast_ref::<SnowTable>()?;
                let name = at.map(|at| scan.projected_schema.field(at).name().clone());
                return Some((table, name));
            }
            _ => return None,
        };
    }
}

fn used_in(steps: &[Step]) -> Pairs {
    let mut used = Pairs::default();
    for pair in steps.iter().flat_map(|(_, keys)| keys) {
        let (left, right, nulls) = pair.key;
        used.add(left, right, *nulls);
    }
    used
}

/// Joins `left` with the input `at`, for which `pairs` are the keys.
fn join(left: LogicalPlan, right: LogicalPlan, at: usize, pairs: &[&Pair]) -> Result<LogicalPlan> {
    let (mut on, mut null_safe) = (Vec::new(), Vec::new());
    for pair in pairs {
        let (mut l, mut r, nulls) = pair.key.clone();
        if pair.left.contains(&at) {
            mem::swap(&mut l, &mut r);
        }
        match nulls {
            NullEquality::NullEqualsNothing => on.push((l, r)),
            NullEquality::NullEqualsNull => null_safe.push((l, r)),
        }
    }
    // A join has one treatment of NULLs for all its keys.
    let mut null_equality = NullEquality::NullEqualsNothing;
    let mut filter = None;
    if on.is_empty() && !null_safe.is_empty() {
        null_equality = NullEquality::NullEqualsNull;
        on = null_safe;
    } else {
        let null_safe = null_safe.iter();
        filter = conjunction(null_safe.map(|(l, r)| equal(l, r, NullEquality::NullEqualsNull)));
    }
    let schema = build_join_schema(left.schema(), right.schema(), &JoinType::Inner)?;
    let join = LogicalPlan::Join(Join {
        left: Arc::new(left),
        right: Arc::new(right),
        on,
        filter,
        join_type: JoinType::Inner,
        join_constraint: JoinConstraint::On,
        schema: Arc::new(schema),
        null_equality,
        null_aware: false,
        null_aware_value_keys: 0,
    });
    // A key can have a subquery.
    Ok(join.map_uncorrelated_subqueries(order_joins)?.data)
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

    use std::sync::Mutex;

    use datafusion::execution::session_state::SessionStateBuilder;
    use datafusion::logical_expr::utils::find_valid_equijoin_key_pair;
    use datafusion::optimizer::OptimizerContext;
    use datafusion::optimizer::eliminate_cross_join::EliminateCrossJoin;
    use datafusion::prelude::SessionContext;
    use snowmock_core::{Timestamp, Value};
    use snowmock_storage::PartitionStore;

    use super::*;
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

    /// Where the engine's order loses a pair, a key that can fail comes after those that
    /// can't. In the other statements the order written does that already.
    #[test]
    fn keys_that_can_fail_come_last() {
        const TABLES: &str = "with \
            m as (select * from (values (1, 1), (2, 2), (3, 3), (4, null)) m(id, x)), \
            y as (select * from (values (1, 'x', 1), (2, '1', 5), (3, 'x', 9), (4, '2', 6), \
                (null, null, null)) y(id, s, k)), \
            z as (select * from (values (1, 1), (2, 2), (3, 3), (4, null)) z(id, x)), \
            d as (select * from (values (2), (4)) d(id)), \
            p as (select * from (values (3)) p(lo))";
        const CHAIN: &str = "y join z on y.id = z.id join m on m.id = coalesce(y.s::int, z.x)";
        for from in [
            "m join (y join z on y.id = z.id) on m.id = coalesce(y.s::int, z.x) \
             join d on d.id = y.id",
            "m join (y join z on y.id = z.id join d on d.id = y.id) \
             on m.id = coalesce(y.s::int, z.x)",
            "m join (d join (y join z on y.id = z.id) on d.id = y.id) \
             on m.id = coalesce(y.s::int, z.x) and m.id > 0",
            &format!("d, {CHAIN} where d.id = y.id"),
            &format!("d join ({CHAIN}) on d.id = y.id"),
            &format!("p, {CHAIN} where y.k >= p.lo and y.k < 9"),
            "p, y join m on m.id = y.s::int where y.k >= p.lo and y.k < 9",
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

    /// Puts both rules in the place of the engine's, and compares them on each plan that
    /// the optimizer gives to it.
    #[derive(Debug, Default)]
    struct Compare {
        engine: EliminateCrossJoin,
        /// The number of plans that are the engine's, and of those it loses a pair of.
        seen: Mutex<(usize, usize)>,
    }

    impl OptimizerRule for Compare {
        fn name(&self) -> &'static str {
            "eliminate_cross_join"
        }

        fn rewrite(
            &self,
            plan: LogicalPlan,
            config: &dyn OptimizerConfig,
        ) -> Result<Transformed<LogicalPlan>> {
            let engine = self.engine.rewrite(plan.clone(), config)?.data;
            let ours = OrderJoins.rewrite(plan.clone(), config)?;
            assert!(pairs(&plan, true).is_subset(&conditions(&ours.data, true)));
            // The order stays, unless a filter that is now above the joins has a key.
            let again = OrderJoins.rewrite(ours.data.clone(), config)?.data;
            if pairs(&again, false) == pairs(&ours.data, false) {
                assert_eq!(tables(&again), tables(&ours.data), "{plan}");
            }
            let mut seen = self.seen.lock().unwrap();
            if loses(&plan, &engine) {
                seen.1 += 1;
            } else if has_null_safe(&plan) {
                // The engine tests a pair of the other kind above the tree, and we in
                // the join's filter. The joins, their keys and the conditions are the same.
                let (ours, engine) = (normal(&ours.data), normal(&engine));
                assert_eq!(tables(&ours), tables(&engine), "{plan}");
                assert_eq!(pairs(&ours, true), pairs(&engine, true), "{plan}");
                assert_eq!(every(&ours), every(&engine), "{plan}");
            } else {
                assert_eq!(normal(&ours.data), normal(&engine), "{plan}");
                seen.0 += 1;
            }
            Ok(ours)
        }
    }

    fn joins_in(plan: &LogicalPlan) -> Vec<Join> {
        let mut joins = Vec::new();
        plan.apply_with_subqueries(|node| {
            if let LogicalPlan::Join(join) = node {
                joins.push(join.clone());
            }
            Ok(TreeNodeRecursion::Continue)
        })
        .unwrap();
        joins
    }

    fn has_null_safe(plan: &LogicalPlan) -> bool {
        let mut joins = joins_in(plan).into_iter();
        joins.any(|join| join.null_equality == NullEquality::NullEqualsNull)
    }

    /// A pair as text, the same both ways round.
    fn text(left: &Expr, right: &Expr, null_safe: Option<bool>) -> String {
        let mut sides = [left.to_string(), right.to_string()];
        sides.sort();
        format!("{sides:?} {null_safe:?}")
    }

    /// The keys of all joins, with their treatment of NULLs if `nulls`.
    fn pairs(plan: &LogicalPlan, nulls: bool) -> BTreeSet<String> {
        let keys = joins_in(plan).into_iter().flat_map(|join| {
            let null_safe = nulls.then_some(join.null_equality == NullEquality::NullEqualsNull);
            let text = move |(l, r): (Expr, Expr)| text(&l, &r, null_safe);
            join.on.into_iter().map(text)
        });
        keys.collect()
    }

    /// The pairs that the keys of joins and all filters test.
    fn conditions(plan: &LogicalPlan, nulls: bool) -> BTreeSet<String> {
        let mut found = pairs(plan, nulls);
        plan.apply_with_subqueries(|node| {
            let filter = match node {
                LogicalPlan::Join(join) => join.filter.as_ref(),
                LogicalPlan::Filter(filter) => Some(&filter.predicate),
                _ => None,
            };
            for condition in filter.into_iter().flat_map(split_conjunction) {
                if let Expr::BinaryExpr(b) = condition
                    && matches!(b.op, Operator::Eq | Operator::IsNotDistinctFrom)
                {
                    let null_safe = nulls.then_some(b.op == Operator::IsNotDistinctFrom);
                    found.insert(text(&b.left, &b.right, null_safe));
                }
            }
            Ok(TreeNodeRecursion::Continue)
        })
        .unwrap();
        found
    }

    /// `plan` with what differs between the filters of the engine and of [`OrderJoins`]
    /// taken out: the engine writes one filter for two, orders its conditions another way
    /// ([`the_conditions_of_the_joins_keep_their_order`] holds ours), and drops those
    /// that a key below already tests.
    fn normal(plan: &LogicalPlan) -> LogicalPlan {
        let normal = plan.clone().transform_up_with_subqueries(|node| {
            let LogicalPlan::Filter(filter) = node else {
                return Ok(Transformed::no(node));
            };
            let mut input = filter.input;
            let mut all = Vec::new();
            if let LogicalPlan::Filter(below) = input.as_ref() {
                all.extend(split_conjunction(&below.predicate).into_iter().cloned());
                input = Arc::clone(&below.input);
            }
            all.extend(split_conjunction(&filter.predicate).into_iter().cloned());
            let keys = inner_keys(&input);
            all.retain(|condition| {
                !matches!(condition, Expr::BinaryExpr(b)
                if matches!(b.op, Operator::Eq | Operator::IsNotDistinctFrom)
                    && keys.contains(&text(
                        &b.left,
                        &b.right,
                        Some(b.op == Operator::IsNotDistinctFrom),
                    )))
            });
            // The engine can have a condition twice, as an `ON` pair and in the `WHERE`,
            // either way round.
            let mut all: Vec<Expr> = all.into_iter().map(one_way_round).collect();
            all.sort_by_cached_key(ToString::to_string);
            all.dedup();
            Ok(Transformed::yes(match conjunction(all) {
                Some(all) => LogicalPlan::Filter(Filter::try_new(all, input)?),
                None => Arc::unwrap_or_clone(input),
            }))
        });
        normal.unwrap().data
    }

    /// `condition` with the sides of an `=` in the order of their text.
    fn one_way_round(condition: Expr) -> Expr {
        match condition {
            Expr::BinaryExpr(mut b)
                if matches!(b.op, Operator::Eq | Operator::IsNotDistinctFrom)
                    && b.left.to_string() > b.right.to_string() =>
            {
                mem::swap(&mut b.left, &mut b.right);
                Expr::BinaryExpr(b)
            }
            other => other,
        }
    }

    /// The keys of the tree of inner joins at the top of `plan`.
    fn inner_keys(plan: &LogicalPlan) -> BTreeSet<String> {
        match plan {
            LogicalPlan::Projection(projection) => inner_keys(&projection.input),
            LogicalPlan::Join(join) if join.join_type == JoinType::Inner => {
                let null_safe = join.null_equality == NullEquality::NullEqualsNull;
                let own = join.on.iter();
                let mut keys: BTreeSet<_> = own.map(|(l, r)| text(l, r, Some(null_safe))).collect();
                keys.extend(inner_keys(&join.left));
                keys.extend(inner_keys(&join.right));
                keys
            }
            _ => BTreeSet::new(),
        }
    }

    /// Whether `new`, the engine's plan, has a join order that can't use a pair of `plan`:
    /// no join has one side of it on the left and the other on the right, and `plan` has
    /// no filter for it. Up to 56.0.0 the engine dropped such a pair.
    fn loses(plan: &LogicalPlan, new: &LogicalPlan) -> bool {
        let filtered = filtered(plan);
        let engine = joins_in(new);
        joins_in(plan).iter().any(|join| {
            let null_safe = join.null_equality == NullEquality::NullEqualsNull;
            join.on.iter().any(|(l, r)| {
                let fits = engine.iter().any(|j| {
                    let (left, right) = (j.left.schema(), j.right.schema());
                    find_valid_equijoin_key_pair(l, r, left, right)
                        .unwrap()
                        .is_some()
                });
                !fits && !filtered.contains(&text(l, r, Some(null_safe)))
            })
        })
    }

    /// The conditions of all filters, of joins and above them.
    fn all_filtered(plan: &LogicalPlan) -> Vec<Expr> {
        let mut found = Vec::new();
        plan.apply_with_subqueries(|node| {
            let filter = match node {
                LogicalPlan::Join(join) => join.filter.as_ref(),
                LogicalPlan::Filter(filter) => Some(&filter.predicate),
                _ => None,
            };
            let conditions = filter.into_iter().flat_map(split_conjunction);
            found.extend(conditions.cloned());
            Ok(TreeNodeRecursion::Continue)
        })
        .unwrap();
        found
    }

    /// The pairs that filters test.
    fn filtered(plan: &LogicalPlan) -> BTreeSet<String> {
        let conditions = all_filtered(plan).into_iter();
        conditions
            .filter_map(|condition| match condition {
                Expr::BinaryExpr(b)
                    if matches!(b.op, Operator::Eq | Operator::IsNotDistinctFrom) =>
                {
                    let null_safe = b.op == Operator::IsNotDistinctFrom;
                    Some(text(&b.left, &b.right, Some(null_safe)))
                }
                _ => None,
            })
            .collect()
    }

    /// Every key and every condition of `plan`, wherever it is tested.
    fn every(plan: &LogicalPlan) -> BTreeSet<String> {
        let mut found = conditions(plan, true);
        let others = all_filtered(plan).into_iter().filter(|condition| {
            !matches!(condition, Expr::BinaryExpr(b)
                if matches!(b.op, Operator::Eq | Operator::IsNotDistinctFrom))
        });
        found.extend(others.map(|condition| condition.to_string()));
        found
    }

    /// The tables of `plan`, left to right.
    fn tables(plan: &LogicalPlan) -> Vec<String> {
        let mut tables = Vec::new();
        plan.apply_with_subqueries(|node| {
            if let LogicalPlan::TableScan(_) = node {
                tables.push(node.display().to_string());
            }
            Ok(TreeNodeRecursion::Continue)
        })
        .unwrap();
        tables
    }

    /// The `WHERE` has a filter of its own above the conditions of the joins. Of these the
    /// last `ON` comes first, then the first, then those between: the order of the engine
    /// before DataFusion 56.1.0. It stays, as the order can decide which condition fails
    /// first.
    #[tokio::test]
    async fn the_conditions_of_the_joins_keep_their_order() {
        let query = "select 1 from a join b on a.id < b.id join c on b.id < c.id \
             join a d on c.id < d.id join b e on d.id < e.id where a.x < e.x";
        let plan = empty_context().sql(&with_tables(query)).await.unwrap();
        let ordered = OrderJoins
            .rewrite(plan.logical_plan().clone(), &OptimizerContext::new())
            .unwrap();
        let ordered = ordered.data.display_indent().to_string();
        let lines = ordered.lines().map(str::trim);
        let filters: Vec<&str> = lines.filter(|line| line.starts_with("Filter:")).collect();
        assert_eq!(
            filters,
            [
                "Filter: a.x < e.x",
                "Filter: d.id < e.id AND a.id < b.id AND c.id < d.id AND b.id < c.id",
            ],
            "{ordered}"
        );
    }

    /// Random joins of `t0` to `t5`.
    struct Random(u64);

    impl Random {
        fn below(&mut self, end: usize) -> usize {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            usize::try_from(self.0 >> 33).unwrap() % end
        }

        fn side(&mut self, tables: &[usize]) -> String {
            let mut column = || {
                let table = tables[self.below(tables.len())];
                format!("t{table}.{}", ["id", "x", "y", "s::int"][self.below(4)])
            };
            let (first, second) = (column(), column());
            match self.below(6) {
                0 => format!("coalesce({first}, {second})"),
                1 => format!("{first} + {second}"),
                2 => format!("{first} + 1"),
                _ => first,
            }
        }

        fn condition(&mut self, left: &[usize], right: &[usize], null_safe: bool) -> String {
            let (l, r) = (self.side(left), self.side(right));
            let op = if null_safe && self.below(3) == 0 {
                "is not distinct from"
            } else {
                "="
            };
            match self.below(14) {
                0 => format!("{l} < {r}"),
                1 => format!("{l} = 1"),
                2 => format!("({l} = {r} and {l} > 0 or {r} = {l} and {r} < 9)"),
                3 => format!("{l} {op} {r} and {r} = {l}"),
                _ => format!("{l} {op} {r}"),
            }
        }

        fn joins(&mut self, tables: &[usize], null_safe: bool) -> String {
            if let [table] = tables {
                return format!("t{table}");
            }
            let (left, right) = tables.split_at(1 + self.below(tables.len() - 1));
            let (l, r) = (self.joins(left, null_safe), self.joins(right, null_safe));
            let on = self.condition(left, right, null_safe);
            match self.below(10) {
                0 | 1 => format!("({l} cross join {r})"),
                2 => format!("({l} left join {r} on {on})"),
                3 => {
                    let more = self.condition(left, right, null_safe);
                    format!("({l} join {r} on {on} and {more})")
                }
                _ => format!("({l} join {r} on {on})"),
            }
        }

        fn query(&mut self, null_safe: bool) -> String {
            let mut tables: Vec<usize> = (0..6).collect();
            for at in 0..tables.len() {
                let other = self.below(tables.len());
                tables.swap(at, other);
            }
            tables.truncate(2 + self.below(5));
            let (left, right) = tables.split_at(1 + self.below(tables.len() - 1));
            let (l, r) = (self.joins(left, null_safe), self.joins(right, null_safe));
            let from = if self.below(4) == 0 {
                let on = self.side(right);
                format!(
                    "(select * from t6 where id > 1) o join ({l} join {r} on {on} > 0) on o.id = {on}"
                )
            } else {
                format!("{l}, {r}")
            };
            let (own, any, other) = (self.side(left), self.side(&tables), self.side(right));
            let first = self.condition(left, right, null_safe);
            let second = self.condition(&tables, &tables, null_safe);
            match self.below(5) {
                3 => format!(
                    "select {own} from {l} join {r} on {own} = {other} where {own} = {other} and {second}"
                ),
                4 => format!(
                    "select {own} from {l} join {r} on {own} = {other} where {other} = {own}"
                ),
                0 => format!("select {own} from {from} where {first} and {second}"),
                1 => format!("select {own} as a, {any} as b from {from} where {first}"),
                _ => format!("select count(*) from {from} where {second}"),
            }
        }
    }

    /// A plan has the engine's joins unless the engine's order can't use a pair of it, and
    /// no pair is lost.
    #[tokio::test]
    async fn joins_have_the_order_of_the_engine_where_it_loses_nothing() {
        let compare = Arc::new(Compare::default());
        let mut state = empty_context().state();
        let rules = state.optimizer().rules.iter().map(Arc::clone);
        let rules = rules.map(|rule| match rule.name() {
            "eliminate_cross_join" => Arc::clone(&compare) as Arc<_>,
            _ => rule,
        });
        state = SessionStateBuilder::new_from_existing(state.clone())
            .with_optimizer_rules(rules.collect())
            .build();
        let context = SessionContext::new_with_state(state);
        for table in 0..7 {
            let columns = "id bigint, x bigint, y bigint, s varchar";
            let create = format!("create table t{table} ({columns})");
            context.sql(&create).await.unwrap().collect().await.unwrap();
        }
        let mut random = Random(361);
        for at in 0..1500 {
            let query = random.query(at % 3 == 0);
            let frame = context.sql(&query).await;
            let plan = frame.unwrap_or_else(|e| panic!("{query}: {e}"));
            plan.into_optimized_plan()
                .unwrap_or_else(|e| panic!("{query}: {e}"));
        }
        let (same, lost) = *compare.seen.lock().unwrap();
        assert!(same > 1000 && lost > 50, "{same} {lost}");
        eprintln!("COUNTS {same} {lost}");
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
                    "Inner Join: a.id = o.id",
                    "Inner Join: b.x = c.x = a.id = Int64(1)",
                    "Inner Join: b.id = c.id",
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
                    "Inner Join: c.id = b.id",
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
    async fn the_new_order_uses_as_many_keys_as_it_can() {
        let cases = [
            // Not the key of `a` and `b` alone, which could match far more rows.
            (
                "select 1 from a join (b join c on b.id = c.id) on a.x = b.x and a.id = b.id / c.x",
                vec![
                    "Inner Join: b.x = a.x, snowmock_divide(b.id, c.x, Int64(38), Int64(6)) = CAST(a.id AS Decimal128(38, 6))",
                    "Inner Join: c.id = b.id",
                ],
            ),
            (
                "select 1 from a join (b join c on b.id = c.id join b o on o.id = c.x) \
                 on a.id = 6 / b.x and a.x = o.id + c.id",
                vec![
                    "Inner Join: CAST(snowmock_divide(Int64(6), b.x, Int64(7), Int64(6)) AS Decimal128(26, 6)) = CAST(a.id AS Decimal128(26, 6)), snowmock_add(o.id, c.id, Int64(38), Int64(0)) = CAST(a.x AS Decimal128(38, 0))",
                    "Inner Join: c.x = o.id",
                    "Inner Join: b.id = c.id",
                ],
            ),
            // One cross join, not two.
            (
                "select 1 from a join (b cross join c) on a.id = b.id + c.id",
                vec![
                    "Inner Join: snowmock_add(b.id, c.id, Int64(38), Int64(0)) = CAST(a.id AS Decimal128(38, 0))",
                    "Cross Join:",
                ],
            ),
            // None, though another order would use more keys.
            (
                "select 1 from b join (a join c on a.id = c.x) on b.id = a.id + c.id \
                 where b.x + a.x = c.id and b.id + a.id = c.x and b.x + a.id = c.id",
                vec![
                    "Inner Join: snowmock_add(a.id, c.id, Int64(38), Int64(0)) = CAST(b.id AS Decimal128(38, 0)) Filter: snowmock_add(b.x, a.x, Int64(38), Int64(0)) = CAST(c.id AS Decimal128(38, 0)) AND snowmock_add(b.id, a.id, Int64(38), Int64(0)) = CAST(c.x AS Decimal128(38, 0)) AND snowmock_add(b.x, a.id, Int64(38), Int64(0)) = CAST(c.id AS Decimal128(38, 0))",
                    "Inner Join: a.id = c.x",
                ],
            ),
            // No order has a key for the last one.
            (
                "select 1 from (a join b on a.id = b.id) join (a o join c on o.id = c.id) \
                 on a.x + b.x = o.x + c.x",
                vec![
                    "Inner Join: o.id = c.id Filter: snowmock_add(a.x, b.x, Int64(38), Int64(0)) = snowmock_add(o.x, c.x, Int64(38), Int64(0))",
                    "Cross Join:",
                    "Inner Join: a.id = b.id",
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
