//! The number columns of set operations, typed as Snowflake does.
//!
//! A column of numbers and texts is typed by planning the statement again
//! ([`crate::set_cells`]). Where that can't be done, the casts and the
//! rewrites of this module type it after planning.
//!
//! The engine gives a `UNION` column the type that holds every branch's
//! type, working from the engine's types: an integer is a 64-bit integer, so
//! `select 1 union all select 1.5` is `DECIMAL(21,1)`. Snowflake works from
//! the branches' `NUMBER(p,s)`, where an integer literal has as many digits as
//! it is written with, and gives the column the most digits before the point
//! and the largest scale of them (`NUMBER(2,1)`), at most 38 digits with the
//! scale kept (recorded in #165, the same rule as for `IFF`, #150).
//! `INTERSECT` and `EXCEPT`, which the engine plans as semi and anti joins that
//! keep the left side's types, are typed the same way.
//!
//! [`union`] and [`join`] find each branch's own type, before the engine casts
//! the branches to a common one, and cast every branch of a number column to
//! the result type. A column with a branch that isn't a number, a string or an
//! untyped `NULL` keeps the engine's type.
//!
//! A string beside a number is converted to a number, as on Snowflake
//! (recorded 2026-12-26, #231): it counts as `NUMBER(18,5)`, a string literal
//! as the digits of its value, and it is cast to the column's type, which fails
//! with `100038` for text that isn't a number. Beside a `FLOAT` the column is
//! `FLOAT`. [`flatten`] makes one union of a chain first, so that a string is
//! cast once, to the type that all branches give.
//!
//! The query around such a column was planned for a string. [`as_texts`] gives
//! that string back, now the number's text (`'1.00000'`), to everything but the
//! uses that work on a number as well. Arithmetic was planned for the number
//! that a string reads as, so it is planned again for the column's own (#1058).
//!
//! That is the type the statement was planned with. The engine works it out
//! again from the branches when it runs the plan, and a branch that is a set
//! operation itself may have another type by then: beside a `FLOAT`, an integer
//! makes a `FLOAT` but the `NUMBER` it becomes here a `DECIMAL(30,15)`. [`union`]
//! settles such a column, so that nothing above it was typed for another one.

use crate::typing::TypeOf as _;
use std::collections::BTreeMap;
use std::sync::Arc;

use arrow::array::{AsArray, Decimal128Array};
use arrow::datatypes::{DataType, Float64Type};
use datafusion::common::metadata::FieldMetadata;
use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::common::{Column, DFSchema, internal_err};
use datafusion::error::Result;
use datafusion::logical_expr::expr::ScalarFunction;
use datafusion::logical_expr::{
    ColumnarValue, Distinct, Expr, ExprSchemable, Join, Limit, LogicalPlan, Operator, Projection,
    ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, Sort, Union, Values, Volatility, cast,
};
use snowmock_core::SfError;

use crate::arith::{self, Fixed, MAX_PRECISION, Operand, operand, string_literal};
use crate::arith_chains;
use crate::iff;
use crate::iff::sf;
use crate::ltz::{self, input_schema, map_named};
use crate::set_cells;

/// `union` with each number column cast to the type Snowflake gives it, and
/// its other columns' types settled.
pub(crate) fn union(union: Union) -> Result<Union> {
    let inputs: Vec<&LogicalPlan> = union.inputs.iter().map(AsRef::as_ref).collect();
    let mut targets = targets(&inputs)?;
    let now = Union::try_new_with_loose_types(union.inputs.clone())?;
    let mut settled = true;
    let columns = union.schema.fields().iter().zip(now.schema.fields());
    for (target, (planned, now)) in targets.iter_mut().zip(columns) {
        let (planned, now) = (planned.data_type(), now.data_type());
        if target.is_none() && planned != now {
            settled = false;
            if planned.is_floating() {
                *target = Some(Target {
                    to: planned.clone(),
                    texts: false,
                });
            }
        }
    }
    // A `FLOAT` beside a decimal becomes the engine's decimal, which the query
    // above was planned for.
    for (i, (target, field)) in targets.iter_mut().zip(now.schema.fields()).enumerate() {
        let float = |p: &Arc<LogicalPlan>| p.schema().field(i).data_type().is_floating();
        if target.is_none()
            && matches!(field.data_type(), DataType::Decimal128(..))
            && union.inputs.iter().any(float)
        {
            *target = Some(Target {
                to: field.data_type().clone(),
                texts: false,
            });
        }
    }
    if targets.iter().all(Option::is_none) {
        return Ok(if settled { union } else { now });
    }
    let inputs = union
        .inputs
        .into_iter()
        .map(|input| cast_columns(input, &targets))
        .collect::<Result<Vec<_>>>()?;
    Union::try_new_with_loose_types(inputs)
}

/// `join`, an `INTERSECT` or `EXCEPT`, with each number column of both sides
/// cast to the type Snowflake gives it.
pub(crate) fn join(join: Join) -> Result<Join> {
    let targets = targets(&[&join.left, &join.right])?;
    if targets.iter().all(Option::is_none) {
        return Ok(join);
    }
    let left = cast_columns(join.left, &targets)?;
    let right = cast_columns(join.right, &targets)?;
    let schema = LogicalPlan::Join(Join {
        left,
        right,
        ..join
    })
    .recompute_schema()?;
    match schema {
        LogicalPlan::Join(join) => Ok(join),
        other => internal_err!("a join stays a join, got {}", other.display()),
    }
}

/// The mark of a column that was planned as a string and is now a number.
const WAS_TEXT: &str = "snowmock.was_text";

/// The mark of arithmetic that was planned again, as is what it is computed
/// with.
const RETYPED: &str = "snowmock.retyped";

/// What a column of the branches is cast to.
#[derive(Clone)]
struct Target {
    to: DataType,
    /// Whether a branch has a string there.
    texts: bool,
}

/// The number columns of `branches`: the place, the type, and whether a branch
/// has a text there.
pub(crate) fn number_columns(branches: &[&LogicalPlan]) -> Result<Vec<(usize, DataType, bool)>> {
    let targets = targets(branches)?.into_iter().enumerate();
    Ok(targets
        .filter_map(|(i, target)| target.map(|t| (i, t.to, t.texts)))
        .collect())
}

/// The type each column of the branches is cast to, `None` for a column that
/// keeps the engine's type.
fn targets(branches: &[&LogicalPlan]) -> Result<Vec<Option<Target>>> {
    let columns = branches.first().map_or(0, |p| p.schema().fields().len());
    (0..columns).map(|i| target(branches, i)).collect()
}

/// What one branch of a set operation has in a column.
#[derive(Clone, Copy)]
enum Branch<'a> {
    /// An untyped `NULL`, or a `NULL` cast to a string.
    Null,
    Number(Fixed),
    Float,
    /// A string literal.
    Literal(&'a str),
    /// Any other string.
    Text,
    Other,
}

/// The number type of a string that isn't a literal.
const TEXT_TYPE: Fixed = (18, 5);
/// Its scale, as the engine has it.
const TEXT_SCALE: i8 = 5;

fn target(branches: &[&LogicalPlan], i: usize) -> Result<Option<Target>> {
    let mut number: Option<Fixed> = None;
    let mut texts: Option<Fixed> = None;
    let mut float = false;
    let add = |to: &mut Option<Fixed>, f: Fixed| {
        *to = Some(to.map_or(f, |t| iff::common(t, f)));
    };
    for plan in branches {
        let (expr, schema) = original(plan, i);
        match branch(&expr, schema) {
            Branch::Null => {}
            Branch::Number(f) => add(&mut number, f),
            Branch::Float => float = true,
            Branch::Literal(text) => add(&mut texts, literal_type(text)?),
            Branch::Text => add(&mut texts, TEXT_TYPE),
            Branch::Other => return Ok(None),
        }
    }
    if float {
        // Numbers beside a `FLOAT` are left to the engine and [`union`].
        return Ok(texts.map(|_| Target {
            to: DataType::Float64,
            texts: true,
        }));
    }
    let Some(mut found) = number else {
        return Ok(None);
    };
    let has_texts = texts.is_some();
    if let Some(texts) = texts {
        found = iff::common(found, texts);
    }
    let (p, s) = found;
    Ok(Some(Target {
        to: DataType::Decimal128(p, i8::try_from(s).unwrap_or(0)),
        texts: has_texts,
    }))
}

fn branch<'a>(expr: &'a Expr, schema: &DFSchema) -> Branch<'a> {
    let null = |e: &Expr| matches!(e, Expr::Literal(value, _) if value.is_null());
    if null(expr) || matches!(expr, Expr::Cast(c) if null(&c.expr)) {
        return match expr.type_of(schema) {
            Ok(ty) if ty == DataType::Null || ty.is_string() => Branch::Null,
            _ => match operand(expr, schema) {
                Some(Operand::Number(f)) => Branch::Number(f),
                _ => Branch::Other,
            },
        };
    }
    if let Some(text) = string_literal(expr) {
        return Branch::Literal(text);
    }
    match operand(expr, schema) {
        Some(Operand::Null) => Branch::Null,
        Some(Operand::Number(f)) => Branch::Number(f),
        None => match expr.type_of(schema) {
            Ok(ty) if ty.is_string() => Branch::Text,
            Ok(ty) if ty.is_floating() => Branch::Float,
            _ => Branch::Other,
        },
    }
}

/// The number type of a string literal beside a number: the digits of its value
/// (`'2.50'` is `NUMBER(2,1)`, `'1e3'` `NUMBER(4,0)`), and `NUMBER(18,5)` for
/// one with blanks around it or that isn't a number, which then fails.
fn literal_type(text: &str) -> Result<Fixed> {
    if text.trim() != text {
        return Ok(TEXT_TYPE);
    }
    let (mantissa, exponent) = text.split_once(['e', 'E']).unwrap_or((text, "0"));
    let plain = mantissa.strip_prefix(['+', '-']).unwrap_or(mantissa);
    let (whole, fraction) = plain.split_once('.').unwrap_or((plain, ""));
    let digits = whole.bytes().chain(fraction.bytes());
    let Ok(exponent) = exponent.parse::<i64>() else {
        return Ok(TEXT_TYPE);
    };
    if (whole.is_empty() && fraction.is_empty()) || !digits.clone().all(|b| b.is_ascii_digit()) {
        return Ok(TEXT_TYPE);
    }
    let significant: Vec<u8> = digits.skip_while(|b| *b == b'0').collect();
    let zeros = significant.iter().rev().take_while(|b| **b == b'0').count();
    if significant.is_empty() {
        return Ok((1, 0));
    }
    let length = |n: usize| i64::try_from(n).unwrap_or(i64::MAX / 4);
    // The places after the point of the last digit that isn't 0.
    let places = length(fraction.len())
        .saturating_sub(length(zeros))
        .saturating_sub(exponent);
    let scale = places.max(0);
    let count = length(significant.len() - zeros)
        .saturating_add(scale.saturating_sub(places))
        .max(scale);
    match (u8::try_from(count), u8::try_from(scale)) {
        (Ok(p), Ok(s)) if p <= MAX_PRECISION => Ok((p, s)),
        _ => Err(sf(SfError::new(
            "001814",
            "22000",
            format!(
                "SQL compilation error: Invalid intermediate datatype: NUMBER({},{scale}).",
                count.saturating_add(1)
            ),
        ))),
    }
}

/// The expression column `i` of `plan` has as its own query wrote it, which an
/// integer literal's digits and a cast still show, before the engine casts it.
fn original(plan: &LogicalPlan, i: usize) -> (Expr, &DFSchema) {
    // The nodes a set operation's branch may have above its `SELECT` list
    // (`DISTINCT`, `ORDER BY`, `LIMIT`) keep the columns as they are.
    match plan {
        LogicalPlan::Distinct(Distinct::All(input)) => return original(input, i),
        LogicalPlan::Sort(Sort { input, .. }) | LogicalPlan::Limit(Limit { input, .. }) => {
            return original(input, i);
        }
        _ => {}
    }
    if let LogicalPlan::Projection(p) = plan
        && let Some(expr) = p.expr.get(i)
    {
        let expr = match expr {
            Expr::Alias(alias) => alias.expr.as_ref(),
            other => other,
        };
        // What the marks are around says what type the column has: one in
        // parentheses has a mark for each set operation around it.
        let mut expr = expr;
        while let Some((value, _)) = set_cells::marked(expr) {
            expr = value;
        }
        return (expr.clone(), p.input.schema());
    }
    let (qualifier, field) = plan.schema().qualified_field(i);
    let column = Expr::Column(Column::new(qualifier.cloned(), field.name()));
    (column, plan.schema())
}

/// `plan` with each chain of unions that mixes strings with numbers in a column
/// as one union. A `UNION` under a `UNION` removes duplicates once, at the end,
/// so its `DISTINCT` doesn't divide the chain.
pub(crate) fn flatten(plan: LogicalPlan) -> Result<LogicalPlan> {
    plan.transform_up_with_subqueries(|node| match node {
        LogicalPlan::Union(union) => Ok(match one_union(&union, false)? {
            Some(one) => Transformed::yes(one),
            None => Transformed::no(LogicalPlan::Union(union)),
        }),
        LogicalPlan::Distinct(Distinct::All(input)) => {
            let one = match input.as_ref() {
                LogicalPlan::Union(union) => one_union(union, true)?,
                _ => None,
            };
            Ok(match one {
                Some(one) => Transformed::yes(LogicalPlan::Distinct(Distinct::All(Arc::new(one)))),
                None => Transformed::no(LogicalPlan::Distinct(Distinct::All(input))),
            })
        }
        other => Ok(Transformed::no(other)),
    })
    .map(|t| t.data)
}

/// `union` and the unions that are its branches as one, if a column of theirs
/// mixes strings with numbers. `distinct` if duplicates are removed above it.
fn one_union(union: &Union, distinct: bool) -> Result<Option<LogicalPlan>> {
    let mut leaves = Vec::new();
    let mut nested = false;
    for input in &union.inputs {
        let inner = match input.as_ref() {
            LogicalPlan::Union(inner) => Some(inner),
            LogicalPlan::Distinct(Distinct::All(under)) if distinct => match under.as_ref() {
                LogicalPlan::Union(inner) => Some(inner),
                _ => None,
            },
            _ => None,
        };
        match inner {
            Some(inner) => {
                nested = true;
                leaves.extend(inner.inputs.iter().cloned());
            }
            None => leaves.push(Arc::clone(input)),
        }
    }
    if !nested || !mixed(&leaves) {
        return Ok(None);
    }
    Union::try_new_with_loose_types(leaves).map(|u| Some(LogicalPlan::Union(u)))
}

fn was_text() -> FieldMetadata {
    FieldMetadata::from(BTreeMap::from([(WAS_TEXT.to_string(), String::new())]))
}

/// Whether `expr` has the number of a column that was planned as a string.
fn retyped(expr: &Expr, schema: &DFSchema) -> bool {
    match expr {
        Expr::Case(case) => {
            let thens = case.when_then_expr.iter().map(|(_, then)| then);
            thens
                .chain(&case.else_expr)
                .any(|then| retyped(then, schema))
        }
        // They give one of their arguments.
        Expr::ScalarFunction(f) if gives_an_argument(f.name()) => {
            f.args.iter().any(|a| retyped(a, schema))
        }
        _ => expr
            .to_field(schema)
            .is_ok_and(|(_, f)| f.metadata().contains_key(WAS_TEXT) && !f.data_type().is_string()),
    }
}

fn gives_an_argument(name: &str) -> bool {
    matches!(
        name,
        "coalesce" | "nvl" | "nvl2" | "nullif" | "greatest" | "least" | "snowmock_width"
    ) || name == "snowmock_nullable"
}

/// Whether `expr` is a number that no column of [`WAS_TEXT`] gave.
fn other_number(expr: &Expr, schema: &DFSchema) -> bool {
    !retyped(expr, schema) && expr.type_of(schema).is_ok_and(|t| t.is_numeric())
}

fn read_as_text(exprs: &mut [Expr], schema: &DFSchema) -> bool {
    let mut changed = false;
    for expr in exprs {
        if retyped(expr, schema) {
            *expr = cast(std::mem::take(expr), DataType::Utf8);
            changed = true;
        }
    }
    changed
}

/// Whether an aggregate or window function takes the number.
fn takes_numbers(function: &str) -> bool {
    matches!(
        function,
        "count" | "sum" | "avg" | "min" | "max" | "median" | "grouping" | "lag" | "lead"
    ) || matches!(function, "first_value" | "last_value" | "nth_value")
        || function.starts_with("stddev")
        || function.starts_with("var")
}

/// Whether `expr` has a number that was planned as something else.
fn replanned(expr: &Expr, schema: &DFSchema) -> bool {
    match expr {
        Expr::Negative(inner) => replanned(inner, schema),
        _ => {
            retyped(expr, schema)
                || expr
                    .to_field(schema)
                    .is_ok_and(|(_, f)| f.metadata().contains_key(RETYPED))
        }
    }
}

/// What the planner made of a string that a retyped column now has a number for:
/// the cast that read it as one goes, and arithmetic is planned again, as it was
/// typed for that cast.
fn renumbered(expr: &Expr, schema: &DFSchema) -> Result<Option<Expr>> {
    if let Some(column) = arith::read_text(expr)
        && retyped(column, schema)
    {
        return Ok(Some(column.clone()));
    }
    let Some((op, left, right)) = arith::operation(expr) else {
        return Ok(None);
    };
    if !replanned(left, schema) && !replanned(right, schema) {
        return Ok(None);
    }
    let name = expr.schema_name().to_string();
    let planned = arith::Planner::new().calculate(op, left.clone(), right.clone(), schema)?;
    let mark = FieldMetadata::from(BTreeMap::from([(RETYPED.to_string(), String::new())]));
    Ok(Some(planned.alias_with_metadata(name, Some(mark))))
}

/// Whether `expr` casts a retyped number to another scale of 5 or more, as a
/// conditional does that was planned for a string.
fn rescaled(expr: &Expr, schema: &DFSchema) -> bool {
    let scale = |e: &Expr| match e.type_of(schema) {
        Ok(DataType::Decimal128(_, scale)) => Some(scale),
        _ => None,
    };
    let Expr::Cast(cast) = expr else {
        return false;
    };
    let mut inner = cast.expr.as_ref();
    while let Expr::Cast(cast) = inner {
        inner = cast.expr.as_ref();
    }
    replanned(inner, schema)
        && scale(expr).is_some_and(|to| to >= TEXT_SCALE && scale(inner) != Some(to))
}

/// Fails for a conditional of a number that was planned as a string. It reads
/// the string as `NUMBER(18,5)`, so it would give the number at that scale: a
/// text column would get `1.00000` for Snowflake's `1` (#1246).
fn conditional(expr: &Expr, schema: &DFSchema) -> Result<()> {
    let wrong = |e: &Expr| rescaled(e, schema);
    let is_wrong = match expr {
        Expr::Case(case) => {
            let thens = case.when_then_expr.iter().map(|(_, then)| then);
            thens.chain(&case.else_expr).any(|e| wrong(e))
        }
        Expr::ScalarFunction(f) if gives_an_argument(f.name()) => f.args.iter().any(wrong),
        Expr::WindowFunction(w) if matches!(w.fun.name(), "lag" | "lead") => {
            w.params.args.iter().any(wrong)
        }
        _ => false,
    };
    if !is_wrong {
        return Ok(());
    }
    Err(sf(SfError::not_supported(
        "a conditional of a column of numbers and texts in a statement that also reads the \
         column as a text (#1246; cast the texts of the set operation, as in '2'::NUMBER)",
    )))
}

/// `expr` with each retyped column that it reads as a string cast back to one.
/// Comparisons, arithmetic, sorting, grouping and the functions that work on a
/// number as well take the number.
fn text_uses(mut expr: Expr, schema: &DFSchema) -> Result<Transformed<Expr>> {
    conditional(&expr, schema)?;
    if let Some(planned) = renumbered(&expr, schema)? {
        return Ok(Transformed::yes(planned));
    }
    let changed = match &mut expr {
        // Arithmetic takes the number.
        Expr::ScalarFunction(f) if arith::call_type(f).is_some() => false,
        // It stands for operators, and has the number in a cast.
        Expr::ScalarFunction(f) if arith_chains::type_of(f).is_some() => false,
        // Nor is this one a function: it stands for the operand of a comparison.
        Expr::ScalarFunction(f) if ltz::held(f).is_some() => false,
        Expr::ScalarFunction(f) => {
            let numbers =
                gives_an_argument(f.name()) && f.args.iter().any(|a| other_number(a, schema));
            !numbers && read_as_text(&mut f.args, schema)
        }
        Expr::AggregateFunction(f) if !takes_numbers(f.func.name()) => {
            read_as_text(&mut f.params.args, schema)
        }
        // Arithmetic over the sum, the smallest or the largest of them is
        // planned again too. `MIN` and `MAX` give one of the numbers, so they
        // carry the mark of a string on as well.
        Expr::AggregateFunction(f) if matches!(f.func.name(), "sum" | "min" | "max") => {
            if f.params.args.iter().any(|a| replanned(a, schema)) {
                let mut marks = BTreeMap::from([(RETYPED.to_string(), String::new())]);
                if matches!(f.func.name(), "min" | "max")
                    && f.params.args.iter().any(|a| retyped(a, schema))
                {
                    marks.insert(WAS_TEXT.to_string(), String::new());
                }
                let name = expr.schema_name().to_string();
                return Ok(Transformed::yes(
                    expr.alias_with_metadata(name, Some(FieldMetadata::from(marks))),
                ));
            }
            false
        }
        Expr::WindowFunction(w) if !takes_numbers(w.fun.name()) => {
            read_as_text(&mut w.params.args, schema)
        }
        Expr::Like(like) | Expr::SimilarTo(like) => {
            read_as_text(std::slice::from_mut(like.expr.as_mut()), schema)
        }
        Expr::BinaryExpr(b) if b.op == Operator::StringConcat => {
            let left = read_as_text(std::slice::from_mut(b.left.as_mut()), schema);
            read_as_text(std::slice::from_mut(b.right.as_mut()), schema) || left
        }
        _ => false,
    };
    Ok(Transformed::new_transformed(expr, changed))
}

/// `node`, over inputs already typed, with the uses of its [`WAS_TEXT`] columns
/// that need a string given one. It comes before the node's schema is built
/// again, which fails for a string function over a number.
pub(crate) fn as_texts(node: LogicalPlan) -> Result<LogicalPlan> {
    let schema = input_schema(&node)?;
    let marked = |f: &arrow::datatypes::FieldRef| {
        f.metadata().contains_key(WAS_TEXT) || f.metadata().contains_key(RETYPED)
    };
    if !schema.fields().iter().any(marked) {
        return Ok(node);
    }
    map_named(node, |e| e.transform_up(|e| text_uses(e, &schema))).map(|t| t.data)
}

/// Whether a column has a string in one branch and a number in another.
fn mixed(branches: &[Arc<LogicalPlan>]) -> bool {
    let columns = branches.first().map_or(0, |p| p.schema().fields().len());
    (0..columns).any(|i| {
        let (mut text, mut number) = (false, false);
        for plan in branches {
            let (expr, schema) = original(plan, i);
            match branch(&expr, schema) {
                Branch::Literal(_) | Branch::Text => text = true,
                Branch::Number(_) | Branch::Float => number = true,
                Branch::Null | Branch::Other => {}
            }
        }
        text && number
    })
}

/// The decimal that the engine casts the `FLOAT` of `cell` to, in a column of
/// the type `to`.
fn float_cast<'a>(cell: &'a Expr, to: &DataType) -> Option<(&'a Expr, u8, i8)> {
    let DataType::Decimal128(precision, scale) = *to else {
        return None;
    };
    // The engine's decimal for a `FLOAT` beside one has at least 30 digits, 15
    // of them after the point. Any other cast is as the statement wrote it.
    if precision < 30 || scale < 15 {
        return None;
    }
    match cell {
        Expr::Cast(c)
            if c.expr
                .type_of(&DFSchema::empty())
                .is_ok_and(|t| t.is_floating()) =>
        {
            Some((c.expr.as_ref(), precision, scale))
        }
        _ => None,
    }
}

/// Whether a column of a `VALUES` list has a `FLOAT` beside its decimals.
pub(crate) fn casts_floats(values: &Values) -> bool {
    values.values.iter().any(|row| {
        let mut cells = row.iter().zip(values.schema.fields());
        cells.any(|(cell, field)| float_cast(cell, field.data_type()).is_some())
    })
}

/// The cells of a `VALUES` list that the engine casts from a `FLOAT` to its
/// column's decimal, cast by [`checked`] instead.
pub(crate) fn values(mut values: Values) -> Values {
    for row in &mut values.values {
        for (cell, field) in row.iter_mut().zip(values.schema.fields()) {
            if let Some((float, precision, scale)) = float_cast(cell, field.data_type()) {
                *cell = checked(float.clone(), precision, scale);
            }
        }
    }
    values
}

/// `float` as `NUMBER(precision, scale)`, which fails for a value that the type
/// can't hold to 12 digits. Snowflake's column is a `FLOAT` there (#934), so a
/// value must not be rounded away without an error.
fn checked(float: Expr, precision: u8, scale: i8) -> Expr {
    let udf = ScalarUDF::from(Checked {
        precision,
        scale,
        signature: Signature::any(1, Volatility::Immutable),
    });
    Expr::ScalarFunction(ScalarFunction::new_udf(Arc::new(udf), vec![float]))
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Checked {
    precision: u8,
    scale: i8,
    signature: Signature,
}

impl ScalarUDFImpl for Checked {
    fn name(&self) -> &'static str {
        "snowmock_checked_number"
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        Ok(DataType::Decimal128(self.precision, self.scale))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let [value] = args.args.as_slice() else {
            return internal_err!("{} takes one argument", self.name());
        };
        let array = arrow::compute::cast(&value.to_array(args.number_rows)?, &DataType::Float64)?;
        let numbers = array
            .as_primitive::<Float64Type>()
            .iter()
            .map(|v| {
                v.map(|v| unscaled(v, self.precision, self.scale))
                    .transpose()
            })
            .collect::<Result<Decimal128Array>>()?
            .with_precision_and_scale(self.precision, self.scale)?;
        Ok(ColumnarValue::Array(Arc::new(numbers)))
    }
}

/// The digits of `value` as a decimal of this precision and scale.
fn unscaled(value: f64, precision: u8, scale: i8) -> Result<i128> {
    let places = usize::try_from(scale).unwrap_or(0);
    // Every digit of the float, rounded at the scale.
    let text = format!("{value:.places$}");
    let kept = text
        .parse::<f64>()
        .ok()
        .filter(|kept| value.is_finite() && (kept - value).abs() <= value.abs() * 1e-12);
    let digits = kept
        .and_then(|_| text.replace('.', "").parse::<i128>().ok())
        .filter(|d| d.unsigned_abs() < 10u128.saturating_pow(u32::from(precision)));
    digits.ok_or_else(|| {
        sf(SfError::not_supported(
            "a FLOAT that the NUMBER column of a UNION or VALUES list can't hold \
             (#934; cast the NUMBER values with ::FLOAT)",
        ))
    })
}

/// `plan` with each column that has a target cast to it.
fn cast_columns(plan: Arc<LogicalPlan>, targets: &[Option<Target>]) -> Result<Arc<LogicalPlan>> {
    let exprs = plan
        .schema()
        .iter()
        .zip(targets)
        .map(|((qualifier, field), target)| {
            let column = Expr::Column(Column::new(qualifier.cloned(), field.name()));
            let expr = match target {
                Some(t) if field.data_type() != &t.to => match t.to {
                    DataType::Decimal128(precision, scale) if field.data_type().is_floating() => {
                        checked(column, precision, scale)
                    }
                    _ => cast(column, t.to.clone()),
                },
                _ => column,
            };
            let mark = target.as_ref().filter(|t| t.texts).map(|_| was_text());
            expr.alias_qualified_with_metadata(qualifier.cloned(), field.name(), mark)
        })
        .collect();
    Ok(Arc::new(LogicalPlan::Projection(Projection::try_new(
        exprs, plan,
    )?)))
}
