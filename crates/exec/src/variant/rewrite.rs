//! Casts from a semi-structured value, comparisons and orders of them, and the
//! uses of one that are refused.
//!
//! The engine sees a `VARIANT` as a struct ([`super`]). Left alone it would
//! cast one to text as a struct (`{variant: …}`), compare and order two by
//! their JSON text, and coerce one to another type where a statement mixes
//! them. None of that is Snowflake's answer, so [`rewrite`] goes over a
//! statement's plan before anything else does:
//!
//! - A cast of a value to `VARCHAR`, a number, `BOOLEAN`, `DATE`, `TIME`, a
//!   timestamp or `BINARY` first reads the value as text with
//!   `snowmock_variant_scalar`: the content of a string, the digits of a
//!   number, `true` or `false`, and NULL for JSON `null`. The cast the
//!   statement wrote then converts that text as it converts any string.
//! - Comparisons ([`super::implicit`]), `BETWEEN`, `IN`, `ORDER BY`,
//!   `PARTITION BY`, `GROUP BY`, `DISTINCT`, `COUNT(DISTINCT …)` and join keys
//!   use the values' keys ([`super::compare`]). A group shows its first value,
//!   as Snowflake's does: `1`, `1.0` and `1e0` are one group.
//! - Every other expression over a semi-structured value fails with
//!   `SNOWMOCK-0001`, unless it is known to give Snowflake's answer: the
//!   functions of this module's siblings, `IS [NOT] NULL`, a `CASE` or
//!   `COALESCE` whose results are of one type, `COUNT`, `MIN`, `MAX`, and the
//!   SELECT list itself. So does a set operation of different types and a
//!   `VALUES` list that builds a value.
//!
//! A statement that names no semi-structured column and calls none of the
//! functions is not looked at.

use crate::comparisons;
use crate::instants::{is_ltz, is_ntz, is_ntz_or_ltz};
use crate::typing::TypeOf as _;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use arrow::datatypes::{DataType, Field};
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{Column, DFSchema, NullEquality, ScalarValue};
use datafusion::error::{DataFusionError, Result};
use datafusion::functions_aggregate::first_last::first_value_udaf;
use datafusion::logical_expr::expr::{
    Between, Cast, InList, InSubquery, NullTreatment, ScalarFunction, SetComparison, Sort,
    WindowFunction,
};
use datafusion::logical_expr::utils::grouping_set_to_exprlist;
use datafusion::logical_expr::{
    Aggregate, BinaryExpr, Distinct, Expr, ExprSchemable, Join, LogicalPlan, LogicalPlanBuilder,
    Operator, Union, WindowFunctionDefinition,
};
use datafusion::prelude::{lit, when};
use snowmock_core::SfError;

use super::Kind;
use super::cells::cells;
use super::compare::{self, count_key_call, key_call};
use super::construct::{self, ARRAY_AGG};
use super::functions::{
    CELL, LTZ, NAMES, SCALAR, is_binary, json_type, ltz_call, scalar_call, set_zone, sized_call,
    to_kind_call, to_variant_call,
};
use super::implicit::{self, As, comparison, read_variant, sides, with_binary};
use super::object_agg::OBJECT_AGG;
use super::{array_union, arrays, as_number, counting, extreme, gives_lists, ip, path, url, xml};
use crate::ltz::{input_schema, map_named};
use crate::timestamp_tz::is_timestamp_tz;
use crate::{block_function, collecting, events, literal, mixed_bytes, sized};

/// Engine functions that hand a value on as it is: the INSERT's wrapper of a
/// cell, and the marks of a length, a scale or nullability on a conditional.
const PASS: [&str; 10] = [
    CELL,
    "snowmock_width",
    "snowmock_nullable",
    // A `DECODE` whose first argument is evaluated once, and what stands for it.
    crate::decode::LET,
    crate::decode::SUBJECT,
    snowmock_sql::UNPIVOT,
    crate::resample::VALUE,
    crate::resample::KEEP,
    // These read the type alone.
    crate::type_of::NAME,
    crate::collation::NAME,
];

/// Functions whose result is one of their arguments.
const MIXED: [&str; 3] = ["coalesce", "nvl", "nvl2"];

/// Whether `name` is one of the functions that know semi-structured values.
fn ours(name: &str) -> bool {
    NAMES.contains(&name)
        || path::NAMES.contains(&name)
        || construct::is_ours(name)
        || arrays::is_ours(name)
        || as_number::is_ours(name)
        || name == url::NAME
        || name == ip::NAME
        || name == xml::NAME
        || name == crate::bitmap_ops::TO_ARRAY
        || gives_lists(name)
        || crate::regexp::gives_array(name)
        || matches!(name, compare::KEY | compare::COUNT_KEY)
        || matches!(name, extreme::GREATEST | extreme::LEAST)
        || implicit::is_marker(name)
        || name == implicit::ORDERED
        || name == crate::percentile_state::ESTIMATE
}

/// Whether `name` is an aggregate that makes an array or an object.
fn collects(name: &str) -> bool {
    let summaries = [
        "approx_top_k",
        "approx_percentile_accumulate",
        "approx_percentile_combine",
    ];
    name == ARRAY_AGG
        || name == OBJECT_AGG
        || name == array_union::NAME
        || summaries.contains(&name)
}

/// Whether `name` is a function that puts its arguments in a value.
fn takes_values(name: &str) -> bool {
    let others = [
        CELL,
        SCALAR,
        LTZ,
        compare::KEY,
        compare::COUNT_KEY,
        extreme::GREATEST,
        extreme::LEAST,
    ];
    let text = crate::regexp::gives_array(name);
    ours(name) && !text && !implicit::is_marker(name) && !others.contains(&name)
}

/// Gives each `TIMESTAMP_LTZ` among `args` the time zone it is printed in. A
/// conditional or a `UNION` of one and a date is a `TIMESTAMP_NTZ` to the engine
/// until [`crate::ltz::rewrite`] has seen it, so those get it too; the function
/// leaves what is a `TIMESTAMP_NTZ` when it runs as it is.
fn instants(args: &mut [Expr], schema: &DFSchema, zone: &str) -> Result<bool> {
    let mut changed = false;
    for arg in args {
        if is_ntz_or_ltz(&arg.type_of(schema)?) {
            *arg = ltz_call(std::mem::take(arg), zone);
            changed = true;
        }
    }
    Ok(changed)
}

/// Whether `name` is a function that can make text of a value, which has a
/// `TIMESTAMP_LTZ` in the time zone of the session.
fn prints(name: &str) -> bool {
    matches!(name, "to_json" | "parse_json" | "to_object" | "to_array")
        || construct::is_ours(name)
        || arrays::is_ours(name)
}

/// Gives each `TIMESTAMP_LTZ` inside the semi-structured values among `args` the
/// time zone it is printed in.
fn shown_in(args: &mut [Expr], schema: &DFSchema, zone: &str) -> Result<bool> {
    let mut changed = false;
    for arg in args {
        if kind(arg, schema)?.is_some() {
            *arg = ltz_call(std::mem::take(arg), zone);
            changed = true;
        }
    }
    Ok(changed)
}

fn refused(what: impl std::fmt::Display) -> DataFusionError {
    DataFusionError::External(Box::new(SfError::not_supported(what)))
}

/// Whether `plan` reads a semi-structured column or calls one of the
/// functions.
fn mentions(plan: &LogicalPlan) -> Result<bool> {
    let mut found = false;
    plan.apply_with_subqueries(|node| {
        found |= node
            .schema()
            .fields()
            .iter()
            .any(|f| Kind::of(f.data_type()).is_some());
        if let LogicalPlan::TableScan(scan) = node {
            found |= scan
                .source
                .schema()
                .fields()
                .iter()
                .any(|f| Kind::of(f.data_type()).is_some());
        }
        node.apply_expressions(|expr| {
            expr.apply(|e| {
                found |= matches!(e, Expr::ScalarFunction(f) if ours(f.func.name()))
                    || matches!(e, Expr::AggregateFunction(f) if collects(f.func.name()))
                    || matches!(e, Expr::WindowFunction(w) if collects(w.fun.name()));
                Ok(TreeNodeRecursion::Continue)
            })
        })?;
        Ok(if found {
            TreeNodeRecursion::Stop
        } else {
            TreeNodeRecursion::Continue
        })
    })?;
    Ok(found)
}

/// The kind of `expr`, if it is semi-structured. Only the expressions that
/// can be are asked for their type.
pub(super) fn kind(expr: &Expr, schema: &DFSchema) -> Result<Option<Kind>> {
    match expr {
        Expr::ScalarFunction(f) if f.func.name() == SCALAR => Ok(None),
        Expr::Column(_)
        | Expr::OuterReferenceColumn(..)
        | Expr::Alias(_)
        | Expr::ScalarFunction(_)
        | Expr::HigherOrderFunction(_)
        | Expr::LambdaVariable(_)
        | Expr::Case(_)
        | Expr::ScalarSubquery(_)
        | Expr::Literal(ScalarValue::Struct(_), _)
        | Expr::AggregateFunction(_)
        | Expr::WindowFunction(_) => Ok(Kind::of(&expr.type_of(schema)?)),
        _ => Ok(None),
    }
}

/// The name `snowmock_variant_scalar` knows a cast's target by.
pub(super) fn target(to: &DataType) -> Option<&'static str> {
    Some(match to {
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => "VARCHAR",
        DataType::Decimal128(..) => "FIXED",
        DataType::Float64 => "REAL",
        DataType::Boolean => "BOOLEAN",
        DataType::Date32 => "DATE",
        DataType::Time64(_) => "TIME",
        to if is_ntz(to) => "TIMESTAMP_NTZ",
        to if is_ltz(to) => "TIMESTAMP_LTZ",
        DataType::Binary | DataType::LargeBinary | DataType::BinaryView => "BINARY",
        _ => return None,
    })
}

/// `001007`: a cast of an `OBJECT` or `ARRAY` to anything but `VARCHAR`. What
/// the brackets show is the engine's text of the expression.
fn no_cast(value: &Expr, target: &str) -> DataFusionError {
    let (ty, function) = match target {
        "FIXED" => ("NUMBER(38,0)", "TO_NUMBER"),
        "REAL" => ("FLOAT", "TO_DOUBLE"),
        "BOOLEAN" => ("BOOLEAN", "TO_BOOLEAN"),
        "BINARY" => ("BINARY(8388608)", "TO_BINARY"),
        "DATE" => ("DATE", "TO_DATE"),
        "TIME" => ("TIME(9)", "TO_TIME"),
        "TIMESTAMP_LTZ" => ("TIMESTAMP_LTZ(9)", "TO_TIMESTAMP_LTZ"),
        "TIMESTAMP_TZ" => ("TIMESTAMP_TZ(9)", "TO_TIMESTAMP_TZ"),
        _ => ("TIMESTAMP_NTZ(9)", "TO_TIMESTAMP_NTZ"),
    };
    DataFusionError::External(Box::new(SfError::new(
        "001007",
        "22023",
        format!(
            "SQL compilation error:\ninvalid type [CAST({} AS {ty})] for parameter '{function}'",
            shown(value)
        ),
    )))
}

/// `value`, of `kind`, read as text for a cast to `target`.
fn as_text(
    value: &mut Expr,
    kind: Kind,
    target: Option<&'static str>,
    to: Option<&DataType>,
) -> Result<()> {
    let Some(target) = target else {
        return Err(refused("a cast of a VARIANT, OBJECT or ARRAY to this type"));
    };
    if kind != Kind::Variant && target != "VARCHAR" {
        return Err(no_cast(value, target));
    }
    let inner = std::mem::replace(value, Expr::Literal(ScalarValue::Null, None));
    *value = read_call(inner, target, to);
    Ok(())
}

/// `value` read as text for a cast to `target`, whose engine type is `to`.
fn read_call(value: Expr, target: &str, to: Option<&DataType>) -> Expr {
    match to {
        Some(&DataType::Decimal128(precision, scale)) => sized_call(value, precision, scale),
        _ => scalar_call(value, target),
    }
}

/// Whether the cast function's `try` argument is set.
fn tries(f: &ScalarFunction) -> bool {
    matches!(
        f.args.get(2),
        Some(Expr::Literal(ScalarValue::Boolean(Some(true)), _))
    )
}

/// `001065`: `TRY_CAST` takes only strings.
fn no_try_cast(kind: Kind, to: &DataType) -> DataFusionError {
    let to = crate::sf_type_of(to).map_or_else(|_| to.to_string(), |t| t.to_string());
    DataFusionError::External(Box::new(SfError::new(
        "001065",
        "22023",
        format!(
            "SQL compilation error:\nFunction TRY_CAST cannot be used with arguments of types {} and {to}",
            kind.sf_type()
        ),
    )))
}

/// The cast function `f` with a semi-structured value under it read as text.
fn unwrap_cast_function(f: &mut ScalarFunction, schema: &DFSchema) -> Result<bool> {
    let target = match f.func.name() {
        "snowmock_cast_varchar" => "VARCHAR",
        "snowmock_cast_binary" => "BINARY",
        "snowmock_to_ltz" => "TIMESTAMP_LTZ",
        "snowmock_timestamp_tz" => "TIMESTAMP_TZ",
        _ => return Ok(false),
    };
    let Some(k) = f.args.first().map_or(Ok(None), |e| kind(e, schema))? else {
        return Ok(false);
    };
    if tries(f) {
        let to = match target {
            "VARCHAR" => DataType::Utf8,
            "BINARY" => DataType::Binary,
            _ => return Err(refused("TRY_CAST of a VARIANT, OBJECT or ARRAY")),
        };
        return Err(no_try_cast(k, &to));
    }
    as_text(&mut f.args[0], k, Some(target), None)?;
    Ok(true)
}

/// `(expr) AND (expr)` or `OR`, which there is at least one of.
fn joined(exprs: impl IntoIterator<Item = Expr>, op: Operator) -> Option<Expr> {
    exprs
        .into_iter()
        .reduce(|a, b| Expr::BinaryExpr(BinaryExpr::new(Box::new(a), op, Box::new(b))))
}

fn negated(expr: Expr, not: bool) -> Expr {
    if not { Expr::Not(Box::new(expr)) } else { expr }
}

/// `x BETWEEN a AND b` over a semi-structured value as two comparisons.
fn between(b: &Between, schema: &DFSchema, zone: &str) -> Result<Option<Expr>> {
    let plain = |op, bound: &Expr| {
        let (mut value, mut bound) = (b.expr.as_ref().clone(), bound.clone());
        comparisons::meet(&mut value, op, &mut bound, schema, zone)?;
        Ok::<_, DataFusionError>(Expr::BinaryExpr(BinaryExpr::new(
            Box::new(value),
            op,
            Box::new(bound),
        )))
    };
    let low = comparison(&b.expr, Operator::GtEq, &b.low, schema)?;
    let high = comparison(&b.expr, Operator::LtEq, &b.high, schema)?;
    if low.is_none() && high.is_none() {
        return Ok(None);
    }
    let low = low.map_or_else(|| plain(Operator::GtEq, &b.low), Ok)?;
    let high = high.map_or_else(|| plain(Operator::LtEq, &b.high), Ok)?;
    Ok(joined([low, high], Operator::And).map(|e| negated(e, b.negated)))
}

/// `x IN (a, b)` over semi-structured values: a list of what the comparisons
/// compare, where they all read `x` alike, and one comparison each otherwise.
fn in_list(list: &InList, schema: &DFSchema) -> Result<Option<Expr>> {
    let mut pairs = Vec::new();
    let mut any = false;
    for item in &list.list {
        match sides(&list.expr, item, schema)? {
            Some(pair) => {
                any = true;
                pairs.push(pair);
            }
            None => pairs.push((list.expr.as_ref().clone(), item.clone())),
        }
    }
    let Some((first, _)) = pairs.first().filter(|_| any) else {
        return Ok(None);
    };
    if pairs.iter().all(|(left, _)| left == first) {
        return Ok(Some(Expr::InList(InList::new(
            Box::new(first.clone()),
            pairs.iter().map(|(_, item)| item.clone()).collect(),
            list.negated,
        ))));
    }
    let equal = pairs.into_iter().map(|(left, right)| {
        Expr::BinaryExpr(BinaryExpr::new(
            Box::new(left),
            Operator::Eq,
            Box::new(right),
        ))
    });
    Ok(joined(equal, Operator::Or).map(|e| negated(e, list.negated)))
}

/// `x IN (SELECT y …)` where one of the two is semi-structured, or
/// `(x, …) IN (SELECT y, … …)` where a pair of parts is.
///
/// The comparison sees each `y` under a name that no column of the outer query
/// has: `a IN (SELECT a …)` is about two columns.
fn in_subquery(e: &InSubquery, schema: &DFSchema, zone: &str) -> Result<Option<Expr>> {
    const INNER: &str = "$in_subquery";
    let inner = e.subquery.subquery.schema();
    let parts: &[Expr] = match e.expr.as_ref() {
        Expr::ScalarFunction(f)
            if f.func.name() == "struct" && f.args.len() == inner.iter().count() =>
        {
            &f.args
        }
        one => std::slice::from_ref(one),
    };
    let mut compared = Vec::with_capacity(parts.len());
    let mut results = Vec::with_capacity(parts.len());
    let mut changed = false;
    for (part, (qualifier, field)) in parts.iter().zip(inner.iter()) {
        let (x, y) = (kind(part, schema)?, Kind::of(field.data_type()));
        if (x.is_some() && is_binary(field.data_type()))
            || (y.is_some() && is_binary(&part.type_of(schema)?))
        {
            return Err(mixed_bytes::unlike_query(
                part,
                schema,
                &e.subquery.subquery,
            )?);
        }
        let named = Field::new(INNER, field.data_type().clone(), true);
        let mut both = schema.clone();
        both.merge(&DFSchema::from_unqualified_fields(
            vec![named].into(),
            HashMap::new(),
        )?);
        let stand_in = Column::new_unqualified(INNER);
        let y_column = Column::from((qualifier, field));
        let Some((x_new, y_new)) = sides(part, &Expr::Column(stand_in.clone()), &both)? else {
            // A semi-structured pair that has no comparison stays refused.
            if x.is_some() || y.is_some() {
                return Ok(None);
            }
            compared.push(part.clone());
            results.push(Expr::Column(y_column));
            continue;
        };
        changed = true;
        let y_new = y_new.transform(|e| {
            Ok(match e {
                Expr::Column(c) if c == stand_in => {
                    Transformed::yes(Expr::Column(y_column.clone()))
                }
                e => Transformed::no(e),
            })
        })?;
        compared.push(x_new);
        results.push(zoned(y_new.data, zone)?.alias(field.name().clone()));
    }
    if !changed {
        return Ok(None);
    }
    let x = match compared.as_slice() {
        [one] => one.clone(),
        _ => datafusion::functions::core::expr_fn::r#struct(compared),
    };
    let plan = LogicalPlanBuilder::from(e.subquery.subquery.as_ref().clone())
        .project(results)?
        .build()?;
    Ok(Some(Expr::InSubquery(InSubquery::new(
        Box::new(x),
        e.subquery.with_plan(Arc::new(plan)),
        e.negated,
    ))))
}

/// `x <op> ANY (SELECT y …)` or `ALL` of two `VARIANT`s, as the same over
/// their keys. Of a `VARIANT` and another type it stays refused.
fn set_comparison(e: &SetComparison, schema: &DFSchema) -> Result<Option<Expr>> {
    let inner = e.subquery.subquery.schema();
    let Some((qualifier, field)) = inner.iter().next() else {
        return Ok(None);
    };
    if kind(&e.expr, schema)? != Some(Kind::Variant)
        || Kind::of(field.data_type()) != Some(Kind::Variant)
    {
        return Ok(None);
    }
    // Of the outer row, these lose the row that an aggregate over no rows
    // gives, and aren't looked after elsewhere (#1424).
    let per_row = |p: &LogicalPlan| {
        matches!(
            p,
            LogicalPlan::Aggregate(_) | LogicalPlan::Limit(_) | LogicalPlan::Window(_)
        )
    };
    if !e.subquery.outer_ref_columns.is_empty() && e.subquery.subquery.exists(|p| Ok(per_row(p)))? {
        return Ok(None);
    }
    let y = Expr::Column(Column::from((qualifier, field)));
    let plan = LogicalPlanBuilder::from(e.subquery.subquery.as_ref().clone())
        // Under a name that no column of the outer query has.
        .project([key_call(y).alias("$set_comparison")])?
        .build()?;
    Ok(Some(Expr::SetComparison(SetComparison::new(
        Box::new(key_call(e.expr.as_ref().clone())),
        e.subquery.with_plan(Arc::new(plan)),
        e.op,
        e.quantifier,
    ))))
}

/// `expr` with the session's time zone in the calls that a comparison put in it.
fn zoned(expr: Expr, zone: &str) -> Result<Expr> {
    let zoned = expr.transform(|mut e| {
        let changed = match &mut e {
            Expr::ScalarFunction(f) => set_zone(f, zone),
            _ => false,
        };
        Ok(Transformed::new_transformed(e, changed))
    })?;
    Ok(zoned.data)
}

/// Replaces each key that is semi-structured with the bytes that order like
/// it.
fn order_keys(keys: &mut [Sort], schema: &DFSchema) -> Result<bool> {
    let mut changed = false;
    for key in keys {
        changed |= keyed(&mut key.expr, schema)?;
    }
    Ok(changed)
}

fn keyed(expr: &mut Expr, schema: &DFSchema) -> Result<bool> {
    if kind(expr, schema)?.is_none() {
        return Ok(false);
    }
    // The alias of a key means nothing.
    let inner = std::mem::take(expr).unalias();
    *expr = key_call(inner);
    Ok(true)
}

/// `COUNT` leaves JSON `null` out, as it does SQL NULL, and `COUNT(DISTINCT …)`
/// counts one value once: it counts the keys, which JSON `null` has none of.
fn counted(args: &mut [Expr], distinct: bool, schema: &DFSchema) -> Result<bool> {
    let mut changed = false;
    for arg in args {
        // Only a `VARIANT` holds JSON `null`.
        let keyed = match kind(arg, schema)? {
            Some(Kind::Variant) => true,
            Some(_) => distinct,
            None => false,
        };
        if keyed {
            *arg = count_key_call(std::mem::take(arg));
            changed = true;
        }
    }
    Ok(changed)
}

/// `002016`: an aggregate that takes a `VARIANT` but not the other two.
fn unsupported(name: &str, kind: Kind) -> DataFusionError {
    DataFusionError::External(Box::new(SfError::new(
        "002016",
        "22000",
        format!(
            "SQL compilation error:\nFunction {} does not support {} argument type",
            name.to_ascii_uppercase(),
            kind.sf_type()
        ),
    )))
}

/// [`resolve`] for a window function. Whether it changed.
fn window(w: &mut WindowFunction, schema: &DFSchema, zone: &str) -> Result<bool> {
    if let (true, [value, _, default]) = (
        matches!(w.fun.name(), "lag" | "lead"),
        w.params.args.as_slice(),
    ) && with_binary(&[value.clone(), default.clone()], schema)
    {
        return Err(mixed_bytes::unlike(value, default, schema)?);
    }
    let mut changed = order_keys(&mut w.params.order_by, schema)?;
    if collects(w.fun.name()) {
        changed |= instants(&mut w.params.args, schema, zone)?;
        changed |= shown_in(&mut w.params.args, schema, zone)?;
    }
    for key in &mut w.params.partition_by {
        changed |= keyed(key, schema)?;
    }
    let of = w
        .params
        .args
        .first()
        .map_or(Ok(None), |e| kind(e, schema))?;
    if let Some(of @ (Kind::Object | Kind::Array)) = of
        && matches!(w.fun.name(), "min" | "max")
    {
        return Err(unsupported(w.fun.name(), of));
    }
    if of == Some(Kind::Variant) && matches!(w.fun.name(), "min" | "max") {
        let max = w.fun.name() == "max";
        w.fun = WindowFunctionDefinition::AggregateUDF(Arc::new(extreme::function(max)));
        changed = true;
    } else if w.fun.name() == "count" {
        changed |= counted(&mut w.params.args, w.params.distinct, schema)?;
    }
    Ok(changed)
}

/// Whether one of `exprs` is an `ARRAY` or an `OBJECT`.
fn any_collection(exprs: &[Expr], schema: &DFSchema) -> Result<bool> {
    for expr in exprs {
        if matches!(kind(expr, schema)?, Some(Kind::Array | Kind::Object)) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// `expr` with what it does to semi-structured values done as Snowflake does.
fn resolve(mut expr: Expr, schema: &DFSchema, zone: &str) -> Result<Transformed<Expr>> {
    let is_like = matches!(expr, Expr::Like(_));
    let new = match &mut expr {
        Expr::Cast(c) => match kind(&c.expr, schema)? {
            Some(k) => {
                let to = c.field.data_type();
                as_text(&mut c.expr, k, target(to), Some(to))?;
                if let Expr::ScalarFunction(f) = c.expr.as_mut() {
                    set_zone(f, zone);
                }
                return Ok(Transformed::yes(expr));
            }
            None => None,
        },
        Expr::TryCast(c) => match kind(&c.expr, schema)? {
            Some(k) => return Err(no_try_cast(k, c.field.data_type())),
            None => None,
        },
        Expr::ScalarFunction(f) if implicit::is_marker(f.func.name()) => {
            implicit::argument(f, schema)
        }
        Expr::ScalarFunction(f) => {
            let mut changed = unwrap_cast_function(f, schema)?;
            if matches!(f.func.name(), "coalesce" | "nvl" | "ifnull") {
                let before = f.args.clone();
                implicit::conditional(&mut f.args.iter_mut().collect::<Vec<_>>(), schema)?;
                changed |= before != f.args;
            }
            if changed {
                for arg in &mut f.args {
                    *arg = zoned(std::mem::take(arg), zone)?;
                }
            }
            changed |= set_zone(f, zone);
            if takes_values(f.func.name()) {
                changed |= instants(&mut f.args, schema, zone)?;
            }
            let of_seq =
                |e: &Expr| matches!(e, Expr::Literal(v, _) if v.try_as_str() == Some(Some("SEQ")));
            if gives_lists(f.func.name()) && f.args.last().is_some_and(of_seq) {
                f.func = Arc::new(counting(f.func.name()));
                changed = true;
            }
            if prints(f.func.name()) {
                changed |= shown_in(&mut f.args, schema, zone)?;
            }
            return Ok(Transformed::new_transformed(expr, changed));
        }
        Expr::BinaryExpr(b) => comparison(&b.left, b.op, &b.right, schema)?,
        Expr::Between(b) => between(b, schema, zone)?,
        Expr::InList(list) => in_list(list, schema)?,
        Expr::InSubquery(e) => in_subquery(e, schema, zone)?,
        Expr::SetComparison(e) => set_comparison(e, schema)?,
        Expr::Like(like) | Expr::SimilarTo(like) => {
            let both = [like.expr.as_ref().clone(), like.pattern.as_ref().clone()];
            // Not `RLIKE`, whose refusal isn't recorded.
            if is_like && any_collection(&both, schema)? || with_binary(&both, schema) {
                return Err(mixed_bytes::no_such_arguments("LIKE", &both, schema)?);
            }
            let mut changed = read_variant(&mut like.expr, As::Text, schema);
            changed |= read_variant(&mut like.pattern, As::Text, schema);
            return Ok(Transformed::new_transformed(zoned(expr, zone)?, changed));
        }
        Expr::AggregateFunction(f) => {
            let mut changed = order_keys(&mut f.params.order_by, schema)?;
            if collects(f.func.name()) {
                changed |= instants(&mut f.params.args, schema, zone)?;
                changed |= shown_in(&mut f.params.args, schema, zone)?;
            }
            let of = f
                .params
                .args
                .first()
                .map_or(Ok(None), |e| kind(e, schema))?;
            if let Some(of) = of
                && implicit::is_extreme(f)
            {
                if of != Kind::Variant {
                    return Err(unsupported(f.func.name(), of));
                }
                f.func = Arc::new(extreme::function(f.func.name() == "max"));
                changed = true;
            }
            if f.func.name() == "count" {
                changed |= counted(&mut f.params.args, f.params.distinct, schema)?;
            }
            return Ok(Transformed::new_transformed(expr, changed));
        }
        Expr::WindowFunction(w) => {
            let changed = window(w, schema, zone)?;
            return Ok(Transformed::new_transformed(expr, changed));
        }
        _ => None,
    };
    Ok(match new {
        Some(new) => Transformed::yes(zoned(new, zone)?),
        None => Transformed::no(expr),
    })
}

/// `aggregate` with each semi-structured key grouped by its bytes, and shown
/// as the first value of the group.
fn grouped(mut aggregate: Aggregate) -> Result<LogicalPlan> {
    // The output has a repeated key once.
    aggregate.group_expr = grouping_set_to_exprlist(&aggregate.group_expr)?
        .into_iter()
        .cloned()
        .collect();
    let input = Arc::clone(aggregate.input.schema());
    let semi = aggregate
        .group_expr
        .iter()
        .map(|e| kind(e, &input).map(|k| k.is_some()))
        .collect::<Result<Vec<_>>>()?;
    if !semi.contains(&true) {
        return Ok(LogicalPlan::Aggregate(aggregate));
    }
    // `GROUPING` of the keys is 0 without grouping sets.
    let is_zero = |call: &Expr| {
        let is_key = |arg: &Expr| {
            let mut keys = aggregate.group_expr.iter();
            keys.any(|key| key.clone().unalias() == arg.clone().unalias())
        };
        matches!(call.clone().unalias(), Expr::AggregateFunction(f)
            if f.func.name() == "grouping" && f.params.args.iter().all(is_key))
    };
    let (zeros, mut calls): (Vec<Expr>, Vec<Expr>) =
        aggregate.aggr_expr.iter().cloned().partition(is_zero);
    // The pass sees only the projection that comes back from here.
    for expr in aggregate.group_expr.iter().chain(&calls) {
        check_expr(expr, &input)?;
    }
    let shown = |i: usize| format!("$variant_group{i}");
    let mut groups = Vec::new();
    for (i, (expr, semi)) in aggregate.group_expr.iter().zip(&semi).enumerate() {
        if *semi {
            let value = expr.clone().unalias();
            groups.push(key_call(value.clone()).alias(format!("$variant_key{i}")));
            calls.push(first_value_udaf().call(vec![value]).alias(shown(i)));
        } else {
            groups.push(expr.clone());
        }
    }
    let outs: Vec<Expr> = aggregate
        .schema
        .iter()
        .enumerate()
        .map(|(i, (qualifier, field))| {
            if semi.get(i) == Some(&true) {
                Expr::Column(Column::new_unqualified(shown(i)))
                    .alias_qualified(qualifier.cloned(), field.name())
            } else if zeros
                .iter()
                .any(|z| z.schema_name().to_string() == *field.name())
            {
                Expr::Cast(Cast::new(Box::new(lit(0)), field.data_type().clone()))
                    .alias_qualified(qualifier.cloned(), field.name())
            } else {
                Expr::Column(Column::from((qualifier, field)))
            }
        })
        .collect();
    let new = Aggregate::try_new(aggregate.input, groups, calls)?;
    LogicalPlanBuilder::from(LogicalPlan::Aggregate(new))
        .project(outs)?
        .build()
}

/// [`grouped`] for `ROLLUP`, `CUBE` and `GROUPING SETS`. A key that a row sums
/// over is NULL there, and so is the value shown.
fn grouped_by_sets(mut aggregate: Aggregate) -> Result<LogicalPlan> {
    let input = Arc::clone(aggregate.input.schema());
    let by: Vec<Expr> = grouping_set_to_exprlist(&aggregate.group_expr)?
        .into_iter()
        .cloned()
        .collect();
    let mut keys = Vec::new();
    for expr in &by {
        keys.push(kind(expr, &input)?.map(|_| key_call(expr.clone().unalias())));
    }
    // A key that this pass has rewritten has its old name as an alias.
    let renamed = by.iter().any(|e| matches!(e, Expr::Alias(_)));
    if keys.iter().all(Option::is_none) && !renamed {
        return Ok(LogicalPlan::Aggregate(aggregate));
    }
    // The pass sees only the projection that comes back from here.
    for expr in &by {
        check_expr(expr, &input)?;
    }
    let as_key = |e: Expr| {
        let plain = e.clone().unalias();
        match by.iter().position(|by| by.clone().unalias() == plain) {
            Some(i) => Transformed::yes(keys[i].clone().unwrap_or_else(|| by[i].clone())),
            None => Transformed::no(e),
        }
    };
    let sets = std::mem::take(&mut aggregate.group_expr)
        .into_iter()
        .map(|set| Ok(set.map_children(|e| Ok(as_key(e)))?.data))
        .collect::<Result<Vec<_>>>()?;
    let mut calls = Vec::new();
    for call in aggregate.aggr_expr {
        // `GROUPING` finds its keys by their expressions.
        let inner = call.clone().unalias();
        if !matches!(&inner, Expr::AggregateFunction(f) if f.func.name() == "grouping") {
            check_expr(&call, &input)?;
            calls.push(call);
            continue;
        }
        let name = call.schema_name().to_string();
        let new = inner.map_children(|e| Ok(as_key(e)))?.data;
        calls.push(new.alias(name));
    }
    let mut outs = Vec::new();
    for (i, (qualifier, field)) in aggregate.schema.iter().enumerate() {
        // The engine's own column, which nothing above reads: `GROUPING` is
        // replaced later, and hides it then.
        if field.name() == Aggregate::INTERNAL_GROUPING_ID {
            continue;
        }
        let Some(Some(key)) = keys.get(i) else {
            outs.push(Expr::Column(Column::from((qualifier, field))));
            continue;
        };
        let shown = format!("$variant_group{i}");
        let value = by[i].clone().unalias();
        calls.push(first_value_udaf().call(vec![value]).alias(&shown));
        let key = Expr::Column(Column::new_unqualified(key.schema_name().to_string()));
        let shown = Expr::Column(Column::new_unqualified(shown));
        outs.push(
            when(key.is_not_null(), shown)
                .end()?
                .alias_qualified(qualifier.cloned(), field.name()),
        );
    }
    let new = Aggregate::try_new(aggregate.input, sets, calls)?;
    LogicalPlanBuilder::from(LogicalPlan::Aggregate(new))
        .project(outs)?
        .build()
}

/// What a set operation makes of a column in which only some branches have a
/// `VARIANT` (recorded 2026-12-25).
#[derive(Debug, Clone, PartialEq)]
enum Mixed {
    /// Nothing to do, or nothing that Snowflake does.
    Same,
    /// The numbers and booleans become `VARIANT`s.
    Variant,
    /// The `VARIANT`s are cast to this type, which the first branch has.
    First(DataType),
}

fn mixed(types: &[DataType]) -> Mixed {
    let is_variant = |t: &DataType| Kind::of(t) == Some(Kind::Variant);
    let Some(first) = types.iter().find(|t| !t.is_null()) else {
        return Mixed::Same;
    };
    if !types.iter().any(is_variant) || types.iter().all(is_variant) {
        return Mixed::Same;
    }
    let is_container = matches!(Kind::of(first), Some(Kind::Object | Kind::Array));
    if first.is_string() || *first == DataType::Boolean || is_time(first) || is_container {
        return Mixed::First(first.clone());
    }
    let joins = |t: &DataType| json_type(t) && !t.is_string();
    if types.iter().all(joins) {
        return Mixed::Variant;
    }
    Mixed::Same
}

fn is_time(t: &DataType) -> bool {
    is_timestamp_tz(t) || matches!(t, DataType::Date32 | DataType::Time64(_)) || is_ntz_or_ltz(t)
}

/// The length of the texts in a column of a set operation, if every branch
/// that has texts says one.
fn text_length(inputs: &[Arc<LogicalPlan>], index: usize) -> Result<Option<usize>> {
    let mut longest = None;
    for input in inputs {
        let (expr, schema) = branch(input, index);
        let (_, field) = expr.to_field(schema)?;
        if !field.data_type().is_string() {
            continue;
        }
        let length = match &expr {
            Expr::Literal(value, _) => literal::length(value),
            _ => field
                .metadata()
                .get(sized::LENGTH)
                .and_then(|n| n.parse().ok()),
        };
        let Some(length) = length else {
            return Ok(None);
        };
        longest = longest.max(Some(length));
    }
    Ok(longest)
}

/// `value`, a `VARIANT`, cast to the engine type `to`; a text of more than
/// `length` characters fails.
fn cast_to(value: Expr, to: &DataType, length: Option<usize>, zone: &str) -> Result<Expr> {
    if let Some(kind) = Kind::of(to) {
        return Ok(to_kind_call(value, kind));
    }
    if is_timestamp_tz(to) {
        return zoned(implicit::read_tz(value), zone);
    }
    let Some(name) = target(to) else {
        return Err(refused("a set operation of a VARIANT and this type"));
    };
    let text = zoned(read_call(value, name, Some(to)), zone)?;
    if to.is_string() {
        let length = length.and_then(|n| i64::try_from(n).ok());
        return Ok(match length {
            Some(n) => Arc::new(sized::varchar_cast()).call(vec![text, lit(n), lit(false)]),
            None => text,
        });
    }
    Ok(Expr::Cast(Cast::new(Box::new(text), to.clone())))
}

/// `union` with each column of one type where a `VARIANT` meets another.
fn united(mut union: Union, zone: &str) -> Result<Transformed<LogicalPlan>> {
    let types = |i: usize| -> Vec<DataType> {
        let fields = union
            .inputs
            .iter()
            .filter_map(|p| p.schema().fields().get(i));
        fields.map(|f| f.data_type().clone()).collect()
    };
    let mixed: Vec<Mixed> = (0..union.schema.fields().len())
        .map(|i| mixed(&types(i)))
        .collect();
    if mixed.iter().all(|m| *m == Mixed::Same) {
        // The engine keeps the types it had for the union when an input, itself
        // a set operation, gets another one.
        let stale = union.inputs.first().is_some_and(|input| {
            let pairs = input.schema().fields().iter().zip(union.schema.fields());
            pairs.into_iter().any(|(new, old)| {
                Kind::of(new.data_type()).is_some() && Kind::of(old.data_type()).is_none()
            })
        });
        return Ok(if stale {
            Transformed::yes(LogicalPlan::Union(Union::try_new_with_loose_types(
                union.inputs,
            )?))
        } else {
            Transformed::no(LogicalPlan::Union(union))
        });
    }
    let lengths = (0..mixed.len())
        .map(|i| text_length(&union.inputs, i))
        .collect::<Result<Vec<_>>>()?;
    for input in &mut union.inputs {
        let exprs: Vec<Expr> = input
            .schema()
            .iter()
            .zip(mixed.iter().zip(&lengths))
            .map(|((qualifier, field), (mixed, length))| {
                let column = Expr::Column(Column::from((qualifier, field)));
                let is_variant = Kind::of(field.data_type()) == Some(Kind::Variant);
                let new = match mixed {
                    Mixed::Variant if !is_variant => to_variant_call(column),
                    Mixed::First(to) if is_variant => cast_to(column, to, *length, zone)?,
                    _ => return Ok(column),
                };
                Ok(new.alias_qualified(qualifier.cloned(), field.name()))
            })
            .collect::<Result<_>>()?;
        let plan = LogicalPlanBuilder::from(input.as_ref().clone())
            .project(exprs)?
            .build()?;
        *input = Arc::new(plan);
    }
    Ok(Transformed::yes(LogicalPlan::Union(
        Union::try_new_with_loose_types(union.inputs)?,
    )))
}

/// An `EXCEPT` or `INTERSECT`, which are joins to the engine, with each pair of
/// columns of one type as [`united`] makes them. `001790` if Snowflake doesn't
/// compare the two.
fn set_join(mut join: Join, schema: &DFSchema, zone: &str) -> Result<Transformed<Join>> {
    let is_variant = |t: &DataType| Kind::of(t) == Some(Kind::Variant);
    let mut wrapped = Vec::new();
    let mut changed = false;
    for (left, right) in &mut join.on {
        let types = [left.type_of(schema)?, right.type_of(schema)?];
        match mixed(&types) {
            Mixed::First(to) if is_variant(&types[1]) => {
                *right = cast_to(std::mem::take(right), &to, None, zone)?;
                changed = true;
            }
            Mixed::Variant if !is_variant(&types[0]) => wrapped.push(left.clone()),
            Mixed::Same
                if types.iter().any(is_variant)
                    && types.iter().any(|t| !t.is_null() && Kind::of(t).is_none()) =>
            {
                return Err(mixed_bytes::unlike_columns(
                    (left, schema),
                    (right, schema),
                )?);
            }
            _ => {}
        }
    }
    // The rows of the first branch are the result, so its numbers become
    // `VARIANT`s there.
    if !wrapped.is_empty() {
        let exprs = join.left.schema().iter().map(|(qualifier, field)| {
            let column = Expr::Column(Column::from((qualifier, field)));
            if wrapped.contains(&column) {
                to_variant_call(column).alias_qualified(qualifier.cloned(), field.name())
            } else {
                column
            }
        });
        let left = LogicalPlanBuilder::from(join.left.as_ref().clone())
            .project(exprs.collect::<Vec<_>>())?
            .build()?;
        join.left = Arc::new(left);
        changed = true;
    }
    Ok(Transformed::new_transformed(join, changed))
}

/// `node` with its keys (of an order, a group, a join) made of bytes where
/// they are semi-structured.
fn with_keys(node: LogicalPlan, schema: &DFSchema, zone: &str) -> Result<Transformed<LogicalPlan>> {
    match node {
        LogicalPlan::Sort(mut sort) => {
            let changed = order_keys(&mut sort.expr, schema)?;
            Ok(Transformed::new_transformed(
                LogicalPlan::Sort(sort),
                changed,
            ))
        }
        LogicalPlan::Aggregate(aggregate)
            if matches!(aggregate.group_expr.as_slice(), [Expr::GroupingSet(_)]) =>
        {
            Ok(Transformed::yes(grouped_by_sets(aggregate)?))
        }
        LogicalPlan::Aggregate(aggregate) => Ok(Transformed::yes(grouped(aggregate)?)),
        LogicalPlan::Distinct(Distinct::All(input)) if has_semi(input.schema()) => {
            let columns: Vec<Expr> = input
                .schema()
                .columns()
                .into_iter()
                .map(Expr::Column)
                .collect();
            let aggregate = Aggregate::try_new(input, columns, vec![])?;
            Ok(Transformed::yes(grouped(aggregate)?))
        }
        LogicalPlan::Union(union) => united(union, zone),
        LogicalPlan::Values(mut values) => {
            no_calls(&values.values)?;
            let changed = cells(&mut values.values, schema)?;
            Ok(Transformed::new_transformed(
                LogicalPlan::Values(values),
                changed,
            ))
        }
        LogicalPlan::Join(join) => {
            let (mut join, mut changed) = (join, false);
            let sides_of_set;
            let mut schema = schema;
            if join.null_equality == NullEquality::NullEqualsNull {
                let set = set_join(join, schema, zone)?;
                (join, changed) = (set.data, set.transformed);
                sides_of_set = join.left.schema().join(join.right.schema())?;
                schema = &sides_of_set;
            }
            for (left, right) in &mut join.on {
                if let Some((l, r)) = sides(left, right, schema)? {
                    (*left, *right) = (zoned(l, zone)?, zoned(r, zone)?);
                    changed = true;
                }
            }
            Ok(Transformed::new_transformed(
                LogicalPlan::Join(join),
                changed,
            ))
        }
        node => Ok(Transformed::no(node)),
    }
}

/// `expr` as Snowflake's messages write it, near enough: a column by its
/// name, a function in upper case with its arguments.
fn shown(expr: &Expr) -> String {
    let list = |args: &[Expr]| args.iter().map(shown).collect::<Vec<_>>().join(", ");
    match expr {
        Expr::Alias(alias) => shown(&alias.expr),
        Expr::Column(c) => match &c.relation {
            Some(table) => format!("{}.{}", table.table(), c.name),
            None => c.name.clone(),
        },
        Expr::Literal(value, _) => match value {
            v if v.is_null() => "NULL".into(),
            v => match v.try_as_str() {
                Some(Some(text)) => format!("'{}'", text.replace('\'', "''")),
                _ => v.to_string().to_uppercase(),
            },
        },
        Expr::ScalarFunction(f) if f.func.name() == CELL => list(&f.args[..1]),
        Expr::ScalarFunction(f) => {
            let name = f.func.name().to_ascii_uppercase();
            match (name.strip_prefix("TO_"), f.args.as_slice()) {
                (Some(ty @ ("VARIANT" | "OBJECT" | "ARRAY")), [value @ Expr::Literal(..)]) => {
                    format!("CAST({} AS {ty})", shown(value))
                }
                _ => format!("{name}({})", list(&f.args)),
            }
        }
        other => described(other),
    }
}

/// `002014`: a `VALUES` list that calls one of the functions.
fn no_calls(rows: &[Vec<Expr>]) -> Result<()> {
    for cell in rows.iter().flatten() {
        let calls =
            cell.exists(|e| Ok(matches!(e, Expr::ScalarFunction(f) if ours(f.func.name()))))?;
        if calls {
            return Err(DataFusionError::External(Box::new(SfError::new(
                "002014",
                "22000",
                format!(
                    "SQL compilation error:\nInvalid expression [{}] in VALUES clause",
                    shown(cell)
                ),
            ))));
        }
    }
    Ok(())
}

/// How a refusal names `expr`.
fn described(expr: &Expr) -> String {
    match expr {
        Expr::ScalarFunction(f) => f.func.name().to_ascii_uppercase(),
        Expr::AggregateFunction(f) => f.func.name().to_ascii_uppercase(),
        Expr::BinaryExpr(b) => format!("the operator {}", b.op),
        other => other.variant_name().to_string(),
    }
}

/// `001038` for a comparison or an `IN` of an `ARRAY` or an `OBJECT` with a value of
/// another type that isn't a `VARIANT`, which Snowflake has none of (recorded
/// 2027-01-01, #1716). All of them fail here too.
fn unlike_containers(expr: &Expr, schema: &DFSchema) -> Result<Option<DataFusionError>> {
    let operands: Vec<&Expr> = match expr {
        Expr::BinaryExpr(b)
            if b.op.supports_propagation() || b.op == Operator::IsNotDistinctFrom =>
        {
            vec![&b.left, &b.right]
        }
        Expr::Negative(inner) => {
            let Some(of @ (Kind::Array | Kind::Object)) = kind(inner, schema)? else {
                return Ok(None);
            };
            let of = format!("{:?}", of.sf_type()).to_uppercase();
            let message = format!(
                "SQL compilation error: error line 0 at position 0\n\
                 Invalid argument types for function 'NEGATE': ({of})"
            );
            let error = SfError::new("001044", "42P13", message);
            return Ok(Some(DataFusionError::External(Box::new(error))));
        }
        Expr::Between(b) => vec![&b.expr, &b.low, &b.high],
        Expr::InList(list) => std::iter::once(list.expr.as_ref())
            .chain(&list.list)
            .collect(),
        _ => return Ok(None),
    };
    let mut first = None;
    for operand in operands {
        let of = kind(operand, schema)?;
        if of == Some(Kind::Variant) || operand.get_type(schema)? == DataType::Null {
            continue;
        }
        let Some((first_kind, first_operand)) = first else {
            first = Some((of, operand));
            continue;
        };
        if of != first_kind {
            let message = format!(
                "SQL compilation error:\nCan not convert parameter '{}' of type [{}] into \
                 expected type [{}]",
                mixed_bytes::written(operand),
                mixed_bytes::type_name(operand, schema)?,
                mixed_bytes::type_name(first_operand, schema)?
            );
            let error = SfError::new("001038", "22023", message);
            return Ok(Some(DataFusionError::External(Box::new(error))));
        }
    }
    Ok(None)
}

/// Fails if `expr`, which is not known to treat a semi-structured value as
/// Snowflake does, has one as an operand.
fn no_operand(expr: &Expr, schema: &DFSchema) -> Result<()> {
    if let Some(error) = unlike_containers(expr, schema)? {
        return Err(error);
    }
    expr.apply_children(|child| {
        if kind(child, schema)?.is_some() {
            return Err(refused(format!(
                "{} over a VARIANT, OBJECT or ARRAY value",
                described(expr)
            )));
        }
        Ok(TreeNodeRecursion::Continue)
    })?;
    Ok(())
}

/// Fails unless the semi-structured values among `types` are of one kind and
/// the others are NULLs: the engine would convert one to the other's type.
fn one_kind(types: impl IntoIterator<Item = DataType>, what: &str) -> Result<()> {
    let types: Vec<DataType> = types.into_iter().collect();
    let mut kinds = types.iter().filter_map(Kind::of);
    let Some(first) = kinds.next() else {
        return Ok(());
    };
    let same = kinds.all(|k| k == first)
        && types
            .iter()
            .all(|t| Kind::of(t).is_some() || *t == DataType::Null);
    if same {
        Ok(())
    } else {
        Err(refused(format!(
            "{what} of a VARIANT, OBJECT or ARRAY and a value of another type"
        )))
    }
}

/// Fails if an expression of `node` uses a semi-structured value in a way
/// that is not known to give Snowflake's answer.
fn check_expr(expr: &Expr, schema: &DFSchema) -> Result<()> {
    expr.apply(|e| {
        match e {
            Expr::Alias(_)
            | Expr::IsNull(_)
            | Expr::IsNotNull(_)
            | Expr::Lambda(_)
            | Expr::LambdaVariable(_) => {}
            // `FILTER`, `TRANSFORM` and `REDUCE` know these values; what is in a
            // lambda's body is looked at as any expression is.
            Expr::HigherOrderFunction(f) => {
                crate::higher_order::check(f.func.name(), &f.args, schema)?;
            }
            Expr::Literal(value, _) if value.is_null() => {}
            // The columns of a FLATTEN or a split each evaluate its input: they
            // must all see the same value.
            Expr::ScalarFunction(f)
                if gives_lists(f.func.name()) && f.args.iter().any(Expr::is_volatile) =>
            {
                return Err(refused(
                    "FLATTEN or SPLIT_TO_TABLE of a value that changes each time it is read",
                ));
            }
            // Its arguments go to a block as a client gets them.
            Expr::ScalarFunction(f) if block_function::is_ours(f.func.name()) => {}
            Expr::ScalarFunction(f) if ours(f.func.name()) || PASS.contains(&f.func.name()) => {}
            Expr::AggregateFunction(f)
                if matches!(
                    f.func.name(),
                    "count" | "min" | "max" | "first_value" | "last_value" | "any_value"
                ) && f.params.order_by.is_empty() => {}
            Expr::WindowFunction(w)
                if matches!(
                    w.fun.name(),
                    "count"
                        | "min"
                        | "max"
                        | "first_value"
                        | "last_value"
                        | "any_value"
                        | "lag"
                        | "lead"
                ) => {}
            // With `IGNORE NULLS`, what Snowflake does with a JSON `null`
            // depends on the frame.
            Expr::WindowFunction(w)
                if w.fun.name() == "nth_value"
                    && w.params.null_treatment != Some(NullTreatment::IgnoreNulls) => {}
            Expr::ScalarFunction(f) if MIXED.contains(&f.func.name()) => {
                let results = usize::from(f.func.name() == "nvl2");
                one_kind(
                    f.args
                        .iter()
                        .skip(results)
                        .map(|a| a.type_of(schema))
                        .collect::<Result<Vec<_>>>()?,
                    "a COALESCE, NVL or NVL2",
                )?;
            }
            Expr::ScalarFunction(f) if f.func.name() == "hash" => {}
            Expr::ScalarFunction(f) if f.func.name() == crate::stat_args::PRESENCE => {}
            Expr::AggregateFunction(f) if collects(f.func.name()) => {}
            Expr::AggregateFunction(f) if crate::summaries::takes_values(f.func.name()) => {}
            Expr::WindowFunction(w) if crate::summaries::takes_values(w.fun.name()) => {}
            Expr::AggregateFunction(f) if collecting::is_ours(f.func.name()) => {}
            Expr::WindowFunction(w) if collects(w.fun.name()) => {}
            Expr::WindowFunction(w)
                if collecting::is_ours(w.fun.name()) || events::is_ours(w.fun.name()) => {}
            Expr::Case(case) => {
                if let Some(operand) = &case.expr
                    && kind(operand, schema)?.is_some()
                {
                    return Err(refused("CASE over a VARIANT, OBJECT or ARRAY value"));
                }
                let results = case
                    .when_then_expr
                    .iter()
                    .map(|(_, then)| then.as_ref())
                    .chain(case.else_expr.as_deref());
                one_kind(
                    results
                        .map(|r| r.type_of(schema))
                        .collect::<Result<Vec<_>>>()?,
                    "a CASE, IFF or DECODE",
                )?;
            }
            // A struct from elsewhere that only looks like one.
            Expr::Cast(_) | Expr::TryCast(_) if Kind::of(&e.type_of(schema)?).is_some() => {
                return Err(refused("a cast to a struct that looks like a VARIANT"));
            }
            Expr::ScalarFunction(_) | Expr::Literal(ScalarValue::Struct(_), _)
                if kind(e, schema)?.is_some() =>
            {
                return Err(refused(format!(
                    "{} as a VARIANT, OBJECT or ARRAY value",
                    described(e)
                )));
            }
            other => no_operand(other, schema)?,
        }
        Ok(TreeNodeRecursion::Continue)
    })?;
    Ok(())
}

fn any_semi(exprs: &[Expr], schema: &DFSchema) -> Result<bool> {
    for expr in exprs {
        let mut found = false;
        expr.apply(|e| {
            // The keys of a ROLLUP, CUBE or GROUPING SETS are inside one.
            found |= !matches!(e, Expr::GroupingSet(_)) && kind(e, schema)?.is_some();
            Ok(if matches!(e, Expr::GroupingSet(_)) {
                TreeNodeRecursion::Continue
            } else {
                TreeNodeRecursion::Jump
            })
        })?;
        if found {
            return Ok(true);
        }
    }
    Ok(false)
}

fn has_semi(schema: &DFSchema) -> bool {
    schema
        .fields()
        .iter()
        .any(|f| Kind::of(f.data_type()).is_some())
}

/// The output column at `index` of a branch of a set operation, as the
/// statement has it, and the schema it is over.
fn branch(input: &LogicalPlan, index: usize) -> (Expr, &DFSchema) {
    match input {
        LogicalPlan::Projection(p) if p.expr.len() > index => {
            (p.expr[index].clone().unalias(), p.input.schema())
        }
        _ => (
            Expr::Column(input.schema().columns()[index].clone()),
            input.schema(),
        ),
    }
}

/// Fails if `node` itself needs to compare, order or convert semi-structured
/// values.
fn check_node(node: &LogicalPlan, schema: &DFSchema) -> Result<()> {
    let over = |what: &str| refused(format!("{what} over a VARIANT, OBJECT or ARRAY value"));
    match node {
        // The keys of a ROLLUP, CUBE or GROUPING SETS.
        LogicalPlan::Aggregate(aggregate) if any_semi(&aggregate.group_expr, schema)? => {
            return Err(over("GROUPING SETS"));
        }
        LogicalPlan::Distinct(_) if has_semi(schema) => return Err(over("DISTINCT ON")),
        LogicalPlan::RecursiveQuery(query) if query.is_distinct && has_semi(schema) => {
            return Err(over("a recursive UNION"));
        }
        // A list of values is taken apart (FLATTEN does); a value is not.
        LogicalPlan::Unnest(unnest)
            if unnest
                .struct_type_columns
                .iter()
                .any(|&i| Kind::of(unnest.input.schema().field(i).data_type()).is_some()) =>
        {
            return Err(over("UNNEST"));
        }
        LogicalPlan::Join(join) => {
            for (left, right) in &join.on {
                if kind(left, schema)?.is_some() || kind(right, schema)?.is_some() {
                    return Err(over("a join"));
                }
            }
        }
        LogicalPlan::Union(union) => {
            for column in 0..union.schema.fields().len() {
                let ty =
                    |input: &Arc<LogicalPlan>| input.schema().field(column).data_type().clone();
                let is_variant = |t: &DataType| Kind::of(t) == Some(Kind::Variant);
                let types: Vec<DataType> = union.inputs.iter().map(ty).collect();
                let variant = types.iter().position(is_variant);
                let scalar = types
                    .iter()
                    .position(|t| !t.is_null() && Kind::of(t).is_none());
                if let (Some(a), Some(b)) = (variant, scalar) {
                    let before = branch(&union.inputs[a.min(b)], column);
                    let later = branch(&union.inputs[a.max(b)], column);
                    return Err(mixed_bytes::unlike_columns(
                        (&before.0, before.1),
                        (&later.0, later.1),
                    )?);
                }
                one_kind(
                    union
                        .inputs
                        .iter()
                        .filter_map(|i| i.schema().fields().get(column))
                        .map(|f| f.data_type().clone()),
                    "a set operation",
                )?;
            }
        }
        _ => {}
    }
    node.apply_expressions(|expr| {
        check_expr(expr, schema)?;
        Ok(TreeNodeRecursion::Continue)
    })?;
    Ok(())
}

/// The refusal for a column that is a number to the engine, which has planned
/// what is done with it, and a `VARIANT` because of a later branch.
fn number_first() -> DataFusionError {
    refused(
        "calculating with a column that starts as a number and is a VARIANT in a later branch \
         of a UNION, EXCEPT or INTERSECT (write the first as x::VARIANT)",
    )
}

/// The columns that a set operation has turned from numbers into
/// `VARIANT`s, also the new names they get above it.
type Retyped = HashSet<Column>;

/// Fails for a cast to a number of a `VARIANT` made from one of the columns. The
/// engine adds such casts to a `COALESCE` or a function of a number, and they
/// would round.
fn no_numbers(node: &LogicalPlan, retyped: &Retyped) -> Result<()> {
    if retyped.is_empty() {
        return Ok(());
    }
    let schema = input_schema(node)?;
    let is_variant = |t: &DataType| Kind::of(t) == Some(Kind::Variant);
    let is_retyped = |e: &Expr| {
        let (schema, column) = match e {
            Expr::Column(column) => (&schema, column.clone()),
            Expr::ScalarSubquery(q) => {
                let schema: &DFSchema = q.subquery.schema();
                let Some(first) = schema.columns().into_iter().next() else {
                    return false;
                };
                (schema, first)
            }
            _ => return false,
        };
        let field = schema.qualified_field_from_column(&column);
        field.is_ok_and(|(qualifier, field)| {
            is_variant(field.data_type()) && retyped.contains(&Column::from((qualifier, field)))
        })
    };
    node.apply_expressions(|expr| {
        expr.apply(|e| match e {
            Expr::Cast(c)
                if c.field.data_type().is_numeric()
                    && c.expr.exists(|e| Ok(is_retyped(e)))?
                    && c.expr.type_of(&schema).as_ref().map_or(true, is_variant) =>
            {
                Err(number_first())
            }
            _ => Ok(TreeNodeRecursion::Continue),
        })
    })
    .map(drop)
}

/// Adds the output columns of `node`, a set operation that was `before`, that
/// have become `VARIANT`s, or the new names of such columns.
fn note_retyped(before: &DFSchema, node: &LogicalPlan, retyped: &mut Retyped) {
    let after = node.schema();
    let changed = before
        .fields()
        .iter()
        .zip(after.iter())
        .filter(|(old, (_, new))| {
            old.data_type().is_numeric() && Kind::of(new.data_type()) == Some(Kind::Variant)
        });
    retyped.extend(changed.map(|(_, new)| Column::from(new)));
}

/// [`rewrite`] for one node, whose inputs are done. `retyped` is what the nodes
/// below it have found.
fn rewrite_node(
    node: LogicalPlan,
    zone: &str,
    retyped: &mut Retyped,
) -> Result<Transformed<LogicalPlan>> {
    no_numbers(&node, retyped)?;
    let before = Arc::clone(node.schema());
    let node = if retyped.is_empty() {
        node
    } else {
        node.recompute_schema()?
    };
    let schema = input_schema(&node)?;
    let node = map_named(node, |e| e.transform_up(|e| resolve(e, &schema, zone)))?
        .transform_data(|node| with_keys(node, &schema, zone))?;
    check_node(&node.data, &input_schema(&node.data)?)?;
    let node = if node.transformed || !retyped.is_empty() {
        node.map_data(LogicalPlan::recompute_schema)?
    } else {
        node
    };
    note_retyped(&before, &node.data, retyped);
    Ok(node)
}

/// `plan` with its casts, comparisons and orders of semi-structured values made
/// as Snowflake makes them, or the error for a use of one that snowmock can't
/// answer yet. `zone` is the session's time zone.
pub(crate) fn rewrite(plan: LogicalPlan, zone: &str) -> Result<LogicalPlan> {
    // Also a subquery without such values can read the row beside it.
    let plan = super::lateral::decorrelate(plan)?;
    if !mentions(&plan)? {
        return Ok(plan);
    }
    // Once a set operation has made a number column a `VARIANT`, the nodes above
    // it have to learn that, though nothing in them changes.
    let mut retyped = Retyped::new();
    let rewritten = plan.transform_up_with_subqueries(|node| {
        let planned_for_a_number = !retyped.is_empty();
        rewrite_node(node, zone, &mut retyped).map_err(|e| {
            // The engine's own errors, or one that names a function of snowmock's.
            let internal =
                !matches!(e, DataFusionError::External(_)) || e.to_string().contains("SNOWMOCK_");
            if planned_for_a_number && internal {
                number_first()
            } else {
                e
            }
        })
    })?;
    Ok(rewritten.data)
}
