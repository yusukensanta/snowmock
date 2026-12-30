//! Compares, orders and groups a `TIMESTAMP_TZ` by its instant, as Snowflake
//! does whatever the offsets are (recorded, #575).
//!
//! The engine holds one as a struct of the instant and the offset
//! ([`crate::timestamp_tz`]), so it would tell two offsets of one instant apart,
//! and doesn't compare a struct with a date or a string at all. [`rewrite`]
//! casts it to a `TIMESTAMP_LTZ`, its instant, wherever a value is only
//! compared: a comparison, a join's keys, `ORDER BY`, `PARTITION BY` and
//! `COUNT(DISTINCT)`. The rules for a `TIMESTAMP_LTZ` then apply
//! ([`crate::date_compare`], [`crate::ltz`]).
//!
//! `GROUP BY` and `DISTINCT` give the value too, so they group by the instant
//! and take the group's value with the smallest offset (recorded 2026-12-26).
//!
//! `GREATEST`, `LEAST`, `MIN` and `MAX` compare the instant and then the offset,
//! which differs only in which of two equal instants comes back.

use crate::typing::{IsBytes as _, TypeOf as _};
use std::sync::Arc;

use arrow::datatypes::DataType;
use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::common::{Column, DFSchema, ScalarValue};
use datafusion::error::Result;
use datafusion::functions_aggregate::expr_fn::min;
use datafusion::logical_expr::expr::{Case, Cast, Like, Sort};
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawBinaryExpr, RawScalarExpr};
use datafusion::logical_expr::sqlparser::ast;
use datafusion::logical_expr::utils::grouping_set_to_exprlist;
use datafusion::logical_expr::{
    Aggregate, Distinct, Expr, ExprSchemable, GroupingSet, LogicalPlan, Operator, Projection,
    ScalarUDF, Subquery, binary_expr, lit,
};

use crate::format_funcs::{self, scale_of};
use crate::instants::{Stamp, is_ntz_or_ltz, is_temporal, ltz_type};
use crate::ltz::{input_schema, keys_as_positions, map_named, positions_as_keys};
use crate::outer_refs;
use crate::timestamp_tz::{self, is_timestamp_tz};
use crate::variant;
use crate::widths::{self, Width};
use crate::{branches, comparisons, concat, iff, mixed_bytes};

fn is_tz(expr: &Expr, schema: &DFSchema) -> bool {
    expr.type_of(schema).is_ok_and(|t| is_timestamp_tz(&t))
}

/// Whether Snowflake compares `expr` with a `TIMESTAMP_TZ` as a time.
fn compares(expr: &Expr, schema: &DFSchema) -> bool {
    expr.type_of(schema).is_ok_and(|t| {
        is_timestamp_tz(&t)
            || is_temporal(&t) && !matches!(t, DataType::Time64(_))
            || t.is_string()
            || t.is_null()
    })
}

/// `expr` as its instant.
fn instant(expr: &mut Expr) {
    *expr = Expr::Cast(Cast::new(Box::new(std::mem::take(expr)), ltz_type()));
}

/// Makes each `TIMESTAMP_TZ` of `values`, compared with each other, its instant.
fn instants(values: &mut [&mut Expr], schema: &DFSchema) -> bool {
    if !values.iter().any(|v| is_tz(v, schema)) || !values.iter().all(|v| compares(v, schema)) {
        return false;
    }
    for value in values {
        if is_tz(value, schema) {
            instant(value);
        }
    }
    true
}

/// Makes a key, which is only compared, its instant.
fn key(expr: &mut Expr, schema: &DFSchema) -> bool {
    let tz = is_tz(expr, schema);
    if tz {
        instant(expr);
    }
    tz
}

fn sort_keys(keys: &mut [Sort], schema: &DFSchema) -> bool {
    keys.iter_mut()
        .fold(false, |changed, k| key(&mut k.expr, schema) | changed)
}

/// `(a, b) IN (SELECT …)`: each pair of a value and the subquery's column.
fn row_subquery(values: &mut [Expr], subquery: &mut Subquery, schema: &DFSchema) -> Result<bool> {
    let plan = Arc::clone(&subquery.subquery);
    let of = plan.schema().as_ref();
    if values.len() != of.fields().len() {
        return Ok(false);
    }
    let mut columns: Vec<Expr> = of
        .iter()
        .map(|(q, f)| Expr::Column(Column::new(q.cloned(), f.name())))
        .collect();
    let mut changed = false;
    for ((value, column), (qualifier, field)) in values.iter_mut().zip(&mut columns).zip(of.iter())
    {
        let either = is_tz(value, schema) || is_tz(column, of);
        if !either || !compares(value, schema) || !compares(column, of) {
            continue;
        }
        key(value, schema);
        if key(column, of) {
            *column = std::mem::take(column).alias_qualified(qualifier.cloned(), field.name());
        }
        changed = true;
    }
    if changed {
        subquery.subquery = Arc::new(LogicalPlan::Projection(Projection::try_new(
            columns,
            Arc::clone(&plan),
        )?));
    }
    Ok(changed)
}

/// The same for the value of an `IN`, `ANY` or `ALL` and the column that its
/// subquery gives.
fn subquery(value: &mut Expr, subquery: &mut Subquery, schema: &DFSchema) -> Result<bool> {
    if let Expr::ScalarFunction(row) = value
        && row.func.name() == "struct"
    {
        return row_subquery(&mut row.args, subquery, schema);
    }
    let plan = Arc::clone(&subquery.subquery);
    let mut columns = plan.schema().iter();
    let (Some((qualifier, field)), None) = (columns.next(), columns.next()) else {
        return Ok(false);
    };
    let mut column = Expr::Column(Column::new(qualifier.cloned(), field.name()));
    let of = plan.schema().as_ref();
    let either = is_tz(value, schema) || is_tz(&column, of);
    if !either || !compares(value, schema) || !compares(&column, of) {
        return Ok(false);
    }
    key(value, schema);
    if key(&mut column, of) {
        let column = column.alias_qualified(qualifier.cloned(), field.name());
        subquery.subquery = Arc::new(LogicalPlan::Projection(Projection::try_new(
            vec![column],
            Arc::clone(&plan),
        )?));
    }
    Ok(true)
}

fn is_comparison(op: Operator) -> bool {
    matches!(
        op,
        Operator::Eq
            | Operator::NotEq
            | Operator::Lt
            | Operator::LtEq
            | Operator::Gt
            | Operator::GtEq
            | Operator::IsDistinctFrom
            | Operator::IsNotDistinctFrom
    )
}

/// `NULLIF` of a `TIMESTAMP_TZ` compares instants and gives the value as it is.
fn nullif(expr: &mut Expr, schema: &DFSchema) -> Result<bool> {
    let Expr::ScalarFunction(f) = expr else {
        return Ok(false);
    };
    let [first, second] = f.args.as_mut_slice() else {
        return Ok(false);
    };
    if !compares(first, schema) || !compares(second, schema) {
        return Ok(false);
    }
    if !is_tz(first, schema) {
        return Ok(key(second, schema));
    }
    let value = std::mem::take(first);
    let null = lit(ScalarValue::try_from(&value.type_of(schema)?)?);
    let (mut left, mut right) = (value.clone(), std::mem::take(second));
    instant(&mut left);
    key(&mut right, schema);
    *expr = Expr::Case(Case::new(
        None,
        vec![(
            Box::new(binary_expr(left, Operator::Eq, right)),
            Box::new(null),
        )],
        Some(Box::new(value)),
    ));
    Ok(true)
}

fn compare(mut expr: Expr, schema: &DFSchema) -> Result<Transformed<Expr>> {
    let changed = match &mut expr {
        Expr::BinaryExpr(b) if is_comparison(b.op) => {
            instants(&mut [b.left.as_mut(), b.right.as_mut()], schema)
        }
        Expr::Between(b) => instants(
            &mut [b.expr.as_mut(), b.low.as_mut(), b.high.as_mut()],
            schema,
        ),
        Expr::InList(list) => {
            let mut values: Vec<&mut Expr> = std::iter::once(list.expr.as_mut())
                .chain(&mut list.list)
                .collect();
            instants(&mut values, schema)
        }
        Expr::Case(case) => match &mut case.expr {
            Some(operand) => {
                let mut values: Vec<&mut Expr> = std::iter::once(operand.as_mut())
                    .chain(
                        case.when_then_expr
                            .iter_mut()
                            .map(|(when, _)| when.as_mut()),
                    )
                    .collect();
                instants(&mut values, schema)
            }
            None => false,
        },
        Expr::Like(like) => {
            if is_like_of_bytes(like, schema)? {
                let both = [&*like.expr, &*like.pattern];
                let types = mixed_bytes::type_names(both, schema)?;
                return Err(mixed_bytes::invalid_arguments("LIKE", &types));
            }
            let value = text(&mut like.expr, schema);
            text(&mut like.pattern, schema) || value
        }
        Expr::InSubquery(s) => subquery(&mut s.expr, &mut s.subquery, schema)?,
        Expr::SetComparison(s) => subquery(&mut s.expr, &mut s.subquery, schema)?,
        Expr::ScalarFunction(f) if f.func.name() == "nullif" => nullif(&mut expr, schema)?,
        Expr::WindowFunction(w) => {
            let params = &mut w.params;
            let mut changed = sort_keys(&mut params.order_by, schema);
            for partition in &mut params.partition_by {
                changed |= key(partition, schema);
            }
            if counts_instants(w.fun.name(), params.distinct) {
                for arg in &mut params.args {
                    changed |= key(arg, schema);
                }
            }
            changed
        }
        Expr::AggregateFunction(a) => {
            let params = &mut a.params;
            let mut changed = sort_keys(&mut params.order_by, schema);
            if counts_instants(a.func.name(), params.distinct) {
                for arg in &mut params.args {
                    changed |= key(arg, schema);
                }
            }
            // The engine would group a lone `DISTINCT` by the value, offset and
            // all, and hand the aggregate what is left.
            if params.distinct
                && a.func.name() == variant::ARRAY_AGG
                && params.args.iter().any(|arg| is_tz(arg, schema))
            {
                params.distinct = false;
                a.func = Arc::new(variant::array_agg_distinct());
                changed = true;
            }
            changed
        }
        _ => false,
    };
    Ok(Transformed::new_transformed(expr, changed))
}

/// Whether the aggregate `name` counts the instants among its arguments, not the
/// values with their offsets.
fn counts_instants(name: &str, distinct: bool) -> bool {
    (distinct && name == "count") || name == "approx_count_distinct"
}

/// `key`, one of an aggregate's keys or its `ROLLUP`, `CUBE` or `GROUPING
/// SETS`, with each of `from` in it replaced by its `to`.
fn replaced(key: &Expr, from: &[Expr], to: &[Expr]) -> Expr {
    let one = |e: &Expr| {
        let at = from.iter().position(|f| f == e);
        at.map_or_else(|| e.clone(), |at| to[at].clone())
    };
    let all = |keys: &[Expr]| keys.iter().map(one).collect::<Vec<_>>();
    match key {
        Expr::GroupingSet(set) => Expr::GroupingSet(match set {
            GroupingSet::Rollup(keys) => GroupingSet::Rollup(all(keys)),
            GroupingSet::Cube(keys) => GroupingSet::Cube(all(keys)),
            GroupingSet::GroupingSets(sets) => {
                GroupingSet::GroupingSets(sets.iter().map(|keys| all(keys)).collect())
            }
        }),
        key => one(key),
    }
}

/// `aggregate` with its `TIMESTAMP_TZ` keys grouped by their instants, under the
/// same column names.
fn grouped(aggregate: Aggregate) -> Result<Transformed<LogicalPlan>> {
    let schema = Arc::clone(aggregate.input.schema());
    // Each key once, in the order of the output columns.
    let keys: Vec<Expr> = grouping_set_to_exprlist(&aggregate.group_expr)?
        .into_iter()
        .cloned()
        .collect();
    let taken: Vec<usize> = (0..keys.len())
        .filter(|at| is_tz(&keys[*at], &schema))
        .collect();
    if taken.is_empty() {
        return Ok(Transformed::no(LogicalPlan::Aggregate(aggregate)));
    }
    let mut instant_keys = keys.clone();
    let mut shown = Vec::new();
    for &at in &taken {
        let least = min(keys[at].clone());
        shown.push(least.alias(format!("snowmock_tz_shown_{at}")));
        instant(&mut instant_keys[at]);
        let name = format!("snowmock_tz_key_{at}");
        instant_keys[at] = std::mem::take(&mut instant_keys[at]).alias(name);
    }
    let group_expr = aggregate
        .group_expr
        .iter()
        .map(|key| replaced(key, &keys, &instant_keys))
        .collect();
    let names: Vec<_> = aggregate
        .schema
        .iter()
        .map(|(q, f)| (q.cloned(), f.name().clone()))
        .collect();
    let mut aggr_expr = aggregate.aggr_expr.clone();
    aggr_expr.extend(shown);
    let inner = Aggregate::try_new(Arc::clone(&aggregate.input), group_expr, aggr_expr)?;
    let inner_columns: Vec<_> = inner
        .schema
        .iter()
        .map(|(q, f)| Expr::Column(Column::new(q.cloned(), f.name())))
        .collect();
    let sets = aggregate
        .group_expr
        .iter()
        .any(|key| matches!(key, Expr::GroupingSet(_)));
    let null = lit(ScalarValue::try_from(&crate::timestamp_tz::struct_type())?);
    let tag = Arc::new(widths::tag_function());
    let mut columns = Vec::with_capacity(names.len());
    for (i, (qualifier, name)) in names.iter().enumerate() {
        // The engine's own column, which nothing above reads.
        if name == Aggregate::INTERNAL_GROUPING_ID {
            continue;
        }
        let mut from = inner_columns[i].clone();
        if let Some(n) = taken.iter().position(|at| *at == i) {
            let first = inner_columns[names.len() + n].clone();
            // A subtotal's row has no value of the key.
            from = if sets {
                let case = Expr::Case(Case::new(
                    None,
                    vec![(Box::new(from.is_null()), Box::new(null.clone()))],
                    Some(Box::new(first)),
                ));
                // The `NULL` has no scale, and a `CASE` hands none on.
                format_funcs::tag(&tag, case, Some(Width::of_expr(&keys[i], &schema)?))
            } else {
                first
            };
        }
        columns.push(from.alias_qualified(qualifier.clone(), name));
    }
    let projection = Projection::try_new(columns, Arc::new(LogicalPlan::Aggregate(inner)))?;
    Ok(Transformed::yes(LogicalPlan::Projection(projection)))
}

fn node(node: LogicalPlan) -> Result<Transformed<LogicalPlan>> {
    let schema = input_schema(&node)?;
    let mut node = map_named(node, |e| e.transform_up(|e| compare(e, &schema)))?;
    match &mut node.data {
        // A join's keys are pairs of expressions, compared with each other.
        LogicalPlan::Join(join) => {
            for (left, right) in &mut join.on {
                node.transformed |= instants(&mut [left, right], &schema);
            }
        }
        LogicalPlan::Sort(sort) => node.transformed |= sort_keys(&mut sort.expr, &schema),
        _ => {}
    }
    let changed = node.transformed;
    let node = match node.data {
        LogicalPlan::Aggregate(aggregate) => grouped(aggregate)?,
        // `DISTINCT` is a `GROUP BY` of every column.
        LogicalPlan::Distinct(Distinct::All(input))
            if input
                .schema()
                .fields()
                .iter()
                .any(|f| is_timestamp_tz(f.data_type())) =>
        {
            let columns = input
                .schema()
                .iter()
                .map(|(q, f)| Expr::Column(Column::new(q.cloned(), f.name())))
                .collect();
            grouped(Aggregate::try_new(input, columns, vec![])?)?
        }
        other => Transformed::no(other),
    };
    let changed = changed || node.transformed;
    node.data
        .recompute_schema()
        .map(|data| Transformed::new_transformed(data, changed))
}

/// Makes a comparison its instants while the statement is planned: the type
/// of a column of a `SELECT` is worked out then, before [`rewrite`].
///
/// Conditionals, `GREATEST` and `LEAST` of a `TIMESTAMP_TZ` and a date, another
/// timestamp or a string are a `TIMESTAMP_TZ` (recorded 2026-12-26). The engine finds
/// no common type for them, so this casts the other values, as `::TIMESTAMP_TZ` does.
#[derive(Debug)]
pub(crate) struct Planner {
    cast: Arc<ScalarUDF>,
    width: Arc<ScalarUDF>,
    time_zone: String,
}

impl Planner {
    pub(crate) fn new(time_zone: &str) -> Self {
        Self {
            cast: Arc::new(timestamp_tz::function(time_zone)),
            width: Arc::new(widths::tag_function()),
            time_zone: time_zone.to_string(),
        }
    }

    /// `NULLIF` of a `TIMESTAMP_TZ` and another type compares instants and gives
    /// the first argument with its own type (recorded 2026-12-27, #918). `None`
    /// for other arguments; the engine compares two of one type itself.
    fn nullif(&self, args: &[Expr], schema: &DFSchema) -> Result<Option<Expr>> {
        let [first, second] = args else {
            return Ok(None);
        };
        let tz = (is_tz(first, schema), is_tz(second, schema));
        if tz.0 == tz.1 {
            return Ok(None);
        }
        let (first_type, second_type) = (first.type_of(schema)?, second.type_of(schema)?);
        // A `VARIANT` is read as the other type ([`crate::variant`]).
        let structured = |t: &DataType| matches!(t, DataType::Struct(_)) && !is_timestamp_tz(t);
        if first_type.is_null()
            || second_type.is_null()
            || structured(&first_type)
            || structured(&second_type)
        {
            return Ok(None);
        }
        if !compares(first, schema) || !compares(second, schema) {
            return if tz.0 {
                Err(mixed_bytes::unlike(first, second, schema)?)
            } else {
                Ok(None)
            };
        }
        // Compared as `=` compares them, which reads a `DATE` of any year.
        let (mut left, mut right) = (first.clone(), second.clone());
        instants(&mut [&mut left, &mut right], schema);
        comparisons::meet(&mut left, Operator::Eq, &mut right, schema, &self.time_zone)?;
        let equal = binary_expr(left, Operator::Eq, right);
        let null = lit(ScalarValue::try_from(&first_type)?);
        let case = Expr::Case(Case::new(
            None,
            vec![(Box::new(equal), Box::new(null))],
            Some(Box::new(first.clone())),
        ));
        Ok(Some(match Width::of_expr(first, schema)? {
            width @ (Width::Time(_) | Width::Ltz(_) | Width::Ntz(_) | Width::Mixed(_)) => {
                format_funcs::tag(&self.width, case, Some(width))
            }
            _ => case,
        }))
    }

    /// Casts `values`, of which a call returns one, to `TIMESTAMP_TZ` if one of them is
    /// that. The result has the largest scale of the timestamps. Any other type than
    /// those of the module's comparisons is left for the engine to refuse.
    fn cast_all(&self, values: &mut [&mut Expr], schema: &DFSchema) -> Result<()> {
        if !values.iter().any(|v| is_tz(v, schema)) || !values.iter().all(|v| compares(v, schema)) {
            return Ok(());
        }
        let mut scales = Vec::with_capacity(values.len());
        for value in values.iter() {
            let (_, field) = value.to_field(schema)?;
            let timestamp = is_timestamp_tz(field.data_type()) || is_ntz_or_ltz(field.data_type());
            scales.push(timestamp.then(|| scale_of(&field)));
        }
        let largest = scales.iter().copied().flatten().max().unwrap_or(9);
        for (value, scale) in values.iter_mut().zip(scales) {
            if is_tz(value, schema) || value.type_of(schema)?.is_null() {
                continue;
            }
            let scale = i64::from(scale.unwrap_or(largest));
            let other = std::mem::take(*value);
            **value = self.cast.call(vec![other, lit(scale), lit(false)]);
        }
        Ok(())
    }
}

/// The functions of text that read a timestamp as its text (recorded 2026-12-27, #918).
/// For a `TIMESTAMP_NTZ` and `TIMESTAMP_LTZ` there are others ([`crate::stamp_guard`]).
const TEXT_FUNCTIONS: [&str; 6] = [
    "upper",
    "lower",
    "concat",
    "concat_ws",
    "left",
    "character_length",
];

/// `expr` as the text that a cast to `VARCHAR` makes of it, if it is a timestamp.
/// Whether it is one.
fn text(expr: &mut Expr, schema: &DFSchema) -> bool {
    let stamp = |ty: DataType| Stamp::of(&ty).is_some();
    let is_one = expr.type_of(schema).is_ok_and(stamp);
    if is_one {
        *expr = Expr::Cast(Cast::new(Box::new(std::mem::take(expr)), DataType::Utf8));
    }
    is_one
}

impl ExprPlanner for Planner {
    fn plan_scalar(
        &self,
        mut expr: RawScalarExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawScalarExpr>> {
        if expr.func.name() == "nullif"
            && let Some(planned) = self.nullif(&expr.args, schema)?
        {
            return Ok(PlannerResult::Planned(planned));
        }
        if TEXT_FUNCTIONS.contains(&expr.func.name()) {
            for arg in &mut expr.args {
                text(arg, schema);
            }
            return Ok(PlannerResult::Original(expr));
        }
        let mut values: Vec<&mut Expr> = match (expr.func.name(), expr.args.as_mut_slice()) {
            (branches::CASE, [Expr::Case(case), ..]) => {
                let thens = case
                    .when_then_expr
                    .iter_mut()
                    .map(|(_, then)| then.as_mut());
                thens.chain(case.else_expr.as_deref_mut()).collect()
            }
            ("coalesce" | "nvl" | "greatest" | "least", args)
            | (iff::NAME | "nvl2", [_, args @ ..]) => args.iter_mut().collect(),
            _ => return Ok(PlannerResult::Original(expr)),
        };
        self.cast_all(&mut values, schema)?;
        Ok(PlannerResult::Original(expr))
    }

    fn plan_binary_op(
        &self,
        mut expr: RawBinaryExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawBinaryExpr>> {
        if expr.op == ast::BinaryOperator::StringConcat {
            // A chain is a string already, and asking for its type takes longer
            // the longer it is (#342).
            let bytes = |e: &Expr| e.type_of(schema).is_ok_and(|t| t.is_bytes());
            if bytes(&expr.right) {
                return Ok(PlannerResult::Original(expr));
            }
            if !concat::is_chain(&expr.left) {
                if bytes(&expr.left) {
                    return Ok(PlannerResult::Original(expr));
                }
                text(&mut expr.left, schema);
            }
            text(&mut expr.right, schema);
            return Ok(PlannerResult::Original(expr));
        }
        let op = match expr.op {
            ast::BinaryOperator::Eq => Operator::Eq,
            ast::BinaryOperator::NotEq => Operator::NotEq,
            ast::BinaryOperator::Lt => Operator::Lt,
            ast::BinaryOperator::LtEq => Operator::LtEq,
            ast::BinaryOperator::Gt => Operator::Gt,
            ast::BinaryOperator::GtEq => Operator::GtEq,
            // `EQUAL_NULL`, which `snowmock-sql` writes so.
            ast::BinaryOperator::Spaceship => Operator::IsNotDistinctFrom,
            _ => return Ok(PlannerResult::Original(expr)),
        };
        if !instants(&mut [&mut expr.left, &mut expr.right], schema) {
            return Ok(PlannerResult::Original(expr));
        }
        let (left, right) = (&mut expr.left, &mut expr.right);
        comparisons::meet(left, op, right, schema, &self.time_zone)?;
        Ok(PlannerResult::Planned(binary_expr(
            expr.left, op, expr.right,
        )))
    }
}

/// Whether a timestamp and a `BINARY` are beside a `LIKE`.
fn is_like_of_bytes(like: &Like, schema: &DFSchema) -> Result<bool> {
    let types = [like.expr.type_of(schema)?, like.pattern.type_of(schema)?];
    let stamp = types.iter().any(|ty| Stamp::of(ty).is_some());
    Ok(stamp && types.iter().any(DataType::is_bytes))
}

fn is_like(expr: &Expr, schema: &DFSchema) -> bool {
    let Expr::Like(like) = expr else {
        return false;
    };
    [&like.expr, &like.pattern].iter().any(|value| {
        let ty = value.type_of(schema);
        ty.is_ok_and(|ty| is_ntz_or_ltz(&ty))
    })
}

/// Whether any column or expression of `plan` is a `TIMESTAMP_TZ`, or there is a `LIKE` of
/// another timestamp, which is of its text too.
fn applies(plan: &LogicalPlan) -> Result<bool> {
    let mut found = false;
    plan.apply_with_subqueries(|node| {
        found |= node
            .schema()
            .fields()
            .iter()
            .any(|f| is_timestamp_tz(f.data_type()));
        let schema = input_schema(node)?;
        node.apply_expressions(|expr| {
            expr.apply(|e| {
                found |= is_tz(e, &schema) || is_like(e, &schema);
                Ok(datafusion::common::tree_node::TreeNodeRecursion::Continue)
            })
        })?;
        Ok(if found {
            datafusion::common::tree_node::TreeNodeRecursion::Stop
        } else {
            datafusion::common::tree_node::TreeNodeRecursion::Continue
        })
    })?;
    Ok(found)
}

/// `plan` with each `TIMESTAMP_TZ` compared by its instant.
pub(crate) fn rewrite(plan: LogicalPlan) -> Result<LogicalPlan> {
    if !applies(&plan)? {
        return Ok(plan);
    }
    // `GROUPING` has to find its key again after both are rewritten.
    let Some(marked) = keys_as_positions(plan.clone())? else {
        return Ok(plan);
    };
    let rewritten = outer_refs::transform_up(marked, node)?;
    if !rewritten.transformed {
        return Ok(plan);
    }
    let rewritten = rewritten
        .data
        .transform_up_with_subqueries(positions_as_keys)?;
    // The walk worked the schemas out again, so give the columns their widths.
    crate::plan_widths::widest(rewritten.data)
}
