//! Fixed-point arithmetic (`+ - * / %`) typed and computed as Snowflake does.
//!
//! Snowflake gives the result of an operation on two `NUMBER`s a precision
//! and scale derived from the operands' (`1 + 1` is `NUMBER(2,0)`, `10 / 4`
//! is `NUMBER(8,6)` holding `2.500000`). The engine's own decimal rules
//! differ, and it divides integers as integers (`10 / 4` is `2`). So the
//! planner hands each such operation to [`Planner`], which works out the
//! Snowflake type and plans an engine function (`snowmock_add` and so on)
//! that computes the exact value at that type. The precision and scale ride
//! along as literal arguments, so the result type can't change when the
//! optimizer folds an operand into a constant.
//!
//! Operands count as fixed-point when they are `DECIMAL` (what `NUMBER`
//! columns and casts are), integers or `NULL`. An integer literal is
//! `NUMBER(d,0)` for its `d` digits, another integer `NUMBER(38,0)`, `NULL`
//! `NUMBER(18,0)`. Anything else (a `FLOAT`, a date, a string) is left to the
//! engine.
//!
//! The rules, recorded on Snowflake (#109), with `L` the digits before the
//! point (`precision - scale`), `S` the result scale and `P = min(38, L + S)`:
//!
//! - `+`, `-`: `S = max(s1, s2)`, `L = max(L1, L2) + 1`; when the scales
//!   differ, `L` is at least 3.
//! - `*`: `S = min(s1 + s2, max(s1, s2, 12))`, `L = L1 + L2`; the product is
//!   rounded half away from zero to `S`.
//! - `/`: `S = max(s1, min(s1 + 6, 12))`, `L = L1 + s2`; the quotient is
//!   rounded half away from zero to `S`.
//! - `%`: `S = max(s1, s2)`, `L = max(L1, L2, 2)`; a `NULL` operand doesn't
//!   count.
//!
//! Dividing by zero fails with `100051`; a result too large for the engine's
//! 128-bit decimals with `100046`.

use crate::instants::{engines_type, is_ntz_or_ltz};
use crate::typing::TypeOf as _;
use std::cmp::{max, min};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Arc;

use crate::argument_types::{holds_aggregate, unread};
use crate::cast::numeric_not_recognized;
use crate::int_args::is_text;
use crate::{arith_chains, domains, iff, int_args, ltz, timestamp_tz};
use arrow::array::{Array, ArrayRef, AsArray, Decimal128Array, Decimal128Builder};
use arrow::datatypes::{DataType, Decimal128Type, Field, FieldRef, i256};
use datafusion::common::{DFSchema, ScalarValue, TableReference, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::expr::ScalarFunction;
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawBinaryExpr};
use datafusion::logical_expr::{
    BinaryExpr, Cast, ColumnarValue, Expr, Operator, ReturnFieldArgs, ScalarFunctionArgs,
    ScalarUDF, ScalarUDFImpl, Signature, TryCast, Volatility, binary_expr, lit,
};
use datafusion::sql::sqlparser::ast::BinaryOperator;
use snowmock_core::SfError;

/// An arithmetic operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Op {
    Add,
    Subtract,
    Multiply,
    Divide,
    /// A division whose places past the result's are cut, not rounded, as
    /// `AVG(DISTINCT x)` is.
    DivideCut,
    /// `DIV0`: 0 for a divisor of 0.
    Div0,
    Modulo,
}

impl Op {
    const ALL: [Op; 7] = [
        Op::Add,
        Op::Subtract,
        Op::Multiply,
        Op::Divide,
        Op::DivideCut,
        Op::Div0,
        Op::Modulo,
    ];

    fn of(op: &BinaryOperator) -> Option<Self> {
        Some(match op {
            BinaryOperator::Plus => Op::Add,
            BinaryOperator::Minus => Op::Subtract,
            BinaryOperator::Multiply => Op::Multiply,
            BinaryOperator::Divide => Op::Divide,
            BinaryOperator::Modulo => Op::Modulo,
            _ => return None,
        })
    }

    /// As [`Op::of`], of the engine's operator.
    fn of_engine(op: Operator) -> Option<Self> {
        Some(match op {
            Operator::Plus => Op::Add,
            Operator::Minus => Op::Subtract,
            Operator::Multiply => Op::Multiply,
            Operator::Divide => Op::Divide,
            Operator::Modulo => Op::Modulo,
            _ => return None,
        })
    }

    fn symbol(self) -> &'static str {
        match self {
            Op::Add => "+",
            Op::Subtract => "-",
            Op::Multiply => "*",
            Op::Divide | Op::DivideCut => "/",
            Op::Div0 => "DIV0",
            Op::Modulo => "%",
        }
    }

    fn operator(self) -> Operator {
        match self {
            Op::Add => Operator::Plus,
            Op::Subtract => Operator::Minus,
            Op::Multiply => Operator::Multiply,
            Op::Divide | Op::DivideCut | Op::Div0 => Operator::Divide,
            Op::Modulo => Operator::Modulo,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Op::Add => "snowmock_add",
            Op::Subtract => "snowmock_subtract",
            Op::Multiply => "snowmock_multiply",
            Op::Divide => "snowmock_divide",
            Op::DivideCut => "snowmock_divide_cut",
            Op::Div0 => "snowmock_div0",
            Op::Modulo => "snowmock_modulo",
        }
    }
}

/// A `NUMBER`'s precision and scale.
pub(crate) type Fixed = (u8, u8);

/// The type `NULL` takes in arithmetic.
const NULL_TYPE: Fixed = (18, 0);

/// The highest precision.
pub(crate) const MAX_PRECISION: u8 = snowmock_core::types::MAX_NUMBER_PRECISION;

/// The result type of `l op r`, each operand `None` for `NULL`.
fn result_type(op: Op, l: Option<Fixed>, r: Option<Fixed>) -> Fixed {
    // Beside `NULL`, a sum keeps the other side's places and doesn't count its
    // digits before the point (recorded 2027-01-01, #1716).
    if let (Op::Add | Op::Subtract, Some((precision, scale)), None)
    | (Op::Add | Op::Subtract, None, Some((precision, scale))) = (op, l, r)
    {
        return ((precision.max(NULL_TYPE.0) + 1).min(MAX_PRECISION), scale);
    }
    if op == Op::Modulo && l.is_none() && r.is_none() {
        return (2, 0);
    }
    let (l, r) = if op == Op::Modulo {
        (l.or(r), r.or(l))
    } else {
        (l, r)
    };
    let (l, r) = (l.unwrap_or(NULL_TYPE), r.unwrap_or(NULL_TYPE));
    let lead = |(p, s): Fixed| p.saturating_sub(s);
    let (lead, scale) = match op {
        Op::Add | Op::Subtract => {
            let floor = if l.1 == r.1 { 0 } else { 2 };
            (max(max(lead(l), lead(r)), floor) + 1, max(l.1, r.1))
        }
        Op::Multiply => (lead(l) + lead(r), min(l.1 + r.1, max(max(l.1, r.1), 12))),
        Op::Divide | Op::DivideCut | Op::Div0 => (lead(l) + r.1, max(l.1, min(l.1 + 6, 12))),
        Op::Modulo => (max(max(lead(l), lead(r)), 2), max(l.1, r.1)),
    };
    ((lead + scale).clamp(1, MAX_PRECISION), scale)
}

/// Plans `+ - * / %` over fixed-point operands as the functions of
/// [`functions`].
#[derive(Debug)]
pub(crate) struct Planner {
    functions: Vec<(Op, Arc<ScalarUDF>)>,
}

impl Planner {
    pub(crate) fn new() -> Self {
        Self {
            functions: Op::ALL
                .into_iter()
                .map(|op| (op, Arc::new(ScalarUDF::from(Arith::new(op)))))
                .collect(),
        }
    }
}

/// A fixed-point operand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Operand {
    Null,
    Number(Fixed),
}

impl Operand {
    pub(crate) fn fixed(self) -> Option<Fixed> {
        match self {
            Operand::Null => None,
            Operand::Number(f) => Some(f),
        }
    }
}

/// The Snowflake type of `expr` in arithmetic; `None` when it isn't
/// fixed-point (or its type can't be told).
pub(crate) fn operand(expr: &Expr, schema: &DFSchema) -> Option<Operand> {
    match expr {
        Expr::Literal(value, _) => {
            if let Some(digits) = integer_digits(value) {
                return Some(Operand::Number((digits, 0)));
            }
            if value.is_null() && value.data_type() == DataType::Null {
                return Some(Operand::Null);
            }
        }
        Expr::Negative(inner) => return operand(inner, schema),
        _ => {}
    }
    match expr.type_of(schema).ok()? {
        DataType::Decimal128(p, s) => Some(Operand::Number((p, u8::try_from(s).ok()?))),
        DataType::Int8
        | DataType::Int16
        | DataType::Int32
        | DataType::Int64
        | DataType::UInt8
        | DataType::UInt16
        | DataType::UInt32
        | DataType::UInt64 => Some(Operand::Number((MAX_PRECISION, 0))),
        DataType::Null => Some(Operand::Null),
        _ => None,
    }
}

/// The number of digits of an integer literal.
fn integer_digits(value: &ScalarValue) -> Option<u8> {
    let v: i128 = match value {
        ScalarValue::Int8(Some(v)) => (*v).into(),
        ScalarValue::Int16(Some(v)) => (*v).into(),
        ScalarValue::Int32(Some(v)) => (*v).into(),
        ScalarValue::Int64(Some(v)) => (*v).into(),
        ScalarValue::UInt8(Some(v)) => (*v).into(),
        ScalarValue::UInt16(Some(v)) => (*v).into(),
        ScalarValue::UInt32(Some(v)) => (*v).into(),
        ScalarValue::UInt64(Some(v)) => (*v).into(),
        _ => return None,
    };
    let digits = v.unsigned_abs().checked_ilog10().map_or(1, |d| d + 1);
    u8::try_from(digits).ok()
}

/// What [`Planner::plan`] made of an operation.
enum Planned {
    Done(Expr),
    /// The operands, for the engine's own operator.
    Engine(Expr, Expr),
}

impl Planner {
    /// `left op right` as an expression.
    pub(crate) fn calculate(
        &self,
        op: Op,
        left: Expr,
        right: Expr,
        schema: &DFSchema,
    ) -> Result<Expr> {
        Ok(match self.plan(op, left, right, schema)? {
            Planned::Done(planned) => planned,
            Planned::Engine(left, right) => binary_expr(left, op.operator(), right),
        })
    }

    fn plan(&self, op: Op, left: Expr, right: Expr, schema: &DFSchema) -> Result<Planned> {
        check_dates(op, &left, &right, schema)?;
        if let Some(null) = aggregate_beside_null(&left, &right, schema) {
            return Ok(Planned::Done(null));
        }
        if let Some((left, right)) = beside_null(&left, &right, schema) {
            return Ok(Planned::Engine(left, right));
        }
        let (left, right) = read_string_columns(left, right, schema);
        let (left, right, tweak) = match convert_strings(op, left, right, schema)? {
            Converted::Planned(planned) => {
                return Ok(Planned::Done(match planned {
                    Expr::BinaryExpr(b) if needs_float_function(op, &b.left, &b.right, schema) => {
                        domains::float_division(op, *b.left, *b.right)
                    }
                    planned => planned,
                }));
            }
            Converted::Operands(l, r, tweak) => (l, r, tweak),
        };
        if needs_float_function(op, &left, &right, schema) {
            return Ok(Planned::Done(domains::float_division(op, left, right)));
        }
        if let Some(planned) = date_and_days(op, &left, &right, schema)? {
            return Ok(Planned::Done(planned));
        }
        let (Some(l), Some(r)) = (operand(&left, schema), operand(&right, schema)) else {
            return Ok(Planned::Engine(left, right));
        };
        let Some((_, udf)) = self.functions.iter().find(|(o, _)| *o == op) else {
            return Ok(Planned::Engine(left, right));
        };
        let (l, r) = (tweak.0.or(l.fixed()), tweak.1.or(r.fixed()));
        let (precision, scale) = result_type(op, l, r);
        Ok(Planned::Done(Expr::ScalarFunction(
            ScalarFunction::new_udf(
                udf.clone(),
                vec![
                    left,
                    right,
                    lit(i64::from(precision)),
                    lit(i64::from(scale)),
                ],
            ),
        )))
    }
}

impl ExprPlanner for Planner {
    fn plan_binary_op(
        &self,
        expr: RawBinaryExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawBinaryExpr>> {
        let Some(op) = Op::of(&expr.op) else {
            return Ok(PlannerResult::Original(expr));
        };
        if let Some(planned) = elapsed(op, &expr.left, &expr.right, schema)? {
            return Ok(PlannerResult::Planned(planned));
        }
        Ok(match self.plan(op, expr.left, expr.right, schema)? {
            Planned::Done(planned) => PlannerResult::Planned(planned),
            Planned::Engine(left, right) => PlannerResult::Original(RawBinaryExpr {
                op: expr.op,
                left,
                right,
            }),
        })
    }
}

/// Whether `left op right` with a `FLOAT` needs the function of `domains.rs` in place of the
/// engine's operator. A `/` does where its divisor can be zero, for which the engine gives
/// infinity or `NaN`. A `%` always does, as the engine's remainder isn't Snowflake's.
fn needs_float_function(op: Op, left: &Expr, right: &Expr, schema: &DFSchema) -> bool {
    let ty = |e: &Expr| e.type_of(schema).ok();
    let is_float = |e: &Expr| ty(e).is_some_and(|t| t.is_floating());
    let is_number = |e: &Expr| ty(e).is_some_and(|t| t.is_numeric() || t.is_null());
    let is_safe = match right {
        Expr::Literal(value, _) => !value.is_null() && !literal_is_zero(value) && is_finite(value),
        _ => false,
    };
    matches!(op, Op::Divide | Op::DivideCut | Op::Div0 | Op::Modulo)
        && (is_float(left) || is_float(right))
        && is_number(left)
        && is_number(right)
        // The engine's `%` gives another remainder than Snowflake's.
        && (op == Op::Modulo || !is_safe)
}

fn is_finite(value: &ScalarValue) -> bool {
    !matches!(value, ScalarValue::Float64(Some(v)) if !v.is_finite())
}

/// The dates and times that arithmetic knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Temporal {
    Date,
    Time,
    Timestamp,
}

fn temporal(ty: &DataType) -> Option<Temporal> {
    match ty {
        DataType::Date32 => Some(Temporal::Date),
        DataType::Time64(_) => Some(Temporal::Time),
        ty if is_ntz_or_ltz(ty) || timestamp_tz::is_timestamp_tz(ty) => Some(Temporal::Timestamp),
        _ => None,
    }
}

/// Whether a value of this type is a number of days beside a `DATE`: a fixed
/// one, typed `NULL` too.
fn is_days(ty: &DataType) -> bool {
    ty.is_integer() || matches!(ty, DataType::Decimal128(..))
}

/// `001044` for arithmetic that Snowflake refuses on a date or time (recorded
/// 2026-12-26, #540): all but a `DATE` plus or minus a number, a number plus a
/// `DATE`, and the difference of two dates or of two timestamps. An
/// `INTERVAL` is planned before this.
fn check_dates(op: Op, left: &Expr, right: &Expr, schema: &DFSchema) -> Result<()> {
    if op == Op::Div0 {
        return Ok(());
    }
    let (Ok(l), Ok(r)) = (left.type_of(schema), right.type_of(schema)) else {
        return Ok(());
    };
    // The difference of two timestamps goes back onto one, as the engine does
    // it; its other uses keep the engine's answer.
    if matches!(l, DataType::Duration(_)) || matches!(r, DataType::Duration(_)) {
        return Ok(());
    }
    let (a, b) = (temporal(&l), temporal(&r));
    let allowed = match (op, a, b) {
        (_, None, None) => true,
        (Op::Add | Op::Subtract, Some(Temporal::Date), None) => is_days(&r),
        (Op::Add, None, Some(Temporal::Date)) => is_days(&l),
        (Op::Subtract, Some(a), Some(b)) => a == b && a != Temporal::Time,
        _ => false,
    };
    if allowed {
        return Ok(());
    }
    Err(sf(SfError::new(
        "001044",
        "42P13",
        format!(
            "SQL compilation error: error line 0 at position 0\nInvalid argument types for \
             function '{}': ({}, {})",
            op.symbol(),
            iff::type_name(left, schema)?,
            iff::type_name(right, schema)?
        ),
    )))
}

/// The time between two timestamps, and a timestamp that much later or earlier, as the
/// engine computes them with timestamps of its own. A `TIMESTAMP_LTZ` minus a
/// `TIMESTAMP_NTZ` is the time between two instants (recorded 2026-12-27).
fn elapsed(op: Op, left: &Expr, right: &Expr, schema: &DFSchema) -> Result<Option<Expr>> {
    let operator = match op {
        Op::Add => Operator::Plus,
        Op::Subtract => Operator::Minus,
        _ => return Ok(None),
    };
    let (Ok(l), Ok(r)) = (left.type_of(schema), right.type_of(schema)) else {
        return Ok(None);
    };
    let time = |ty: &DataType| matches!(ty, DataType::Duration(_));
    let engines = |value: &Expr, ty: &DataType| Some(ltz::plain(value.clone(), engines_type(ty)?));
    if op == Op::Subtract && engines_type(&l).is_some() && engines_type(&r).is_some() {
        let (mut left, mut right) = (left.clone(), right.clone());
        ltz::to_highest(&mut [&mut left, &mut right], schema)?;
        let sides = engines(&left, &left.type_of(schema)?);
        let sides = sides.zip(engines(&right, &right.type_of(schema)?));
        return Ok(sides.map(|(left, right)| binary_expr(left, operator, right)));
    }
    Ok(if time(&r) {
        engines(left, &l).map(|left| (binary_expr(left, operator, right.clone()), l))
    } else if time(&l) && op == Op::Add {
        engines(right, &r).map(|right| (binary_expr(left.clone(), operator, right), r))
    } else {
        None
    }
    .map(|(sum, ty)| ltz::plain(sum, ty)))
}

/// A `DATE` plus or minus a number is that many days later or earlier, the
/// number rounded to a whole one, and the number may come first in a sum. Two
/// dates differ by a `NUMBER(9,0)` of days (recorded on Snowflake 2026-12-23
/// and 2026-12-26). The engine adds only its own integers to a date.
fn date_and_days(op: Op, left: &Expr, right: &Expr, schema: &DFSchema) -> Result<Option<Expr>> {
    let operator = match op {
        Op::Add => Operator::Plus,
        Op::Subtract => Operator::Minus,
        _ => return Ok(None),
    };
    let ty = |e: &Expr| e.type_of(schema).ok();
    let date = |e: &Expr| ty(e) == Some(DataType::Date32);
    let number = |e: &Expr| ty(e).is_some_and(|t| is_days(&t));
    let days = |e: &Expr| -> Result<Expr> {
        let whole = int_args::Planner::new().whole(e.clone(), false)?;
        Ok(Expr::Cast(Cast::new(Box::new(whole), DataType::Int32)))
    };
    if op == Op::Subtract && date(left) && date(right) {
        let difference = binary_expr(left.clone(), operator, right.clone());
        let to = DataType::Decimal128(9, 0);
        return Ok(Some(Expr::Cast(Cast::new(Box::new(difference), to))));
    }
    let (left, right) = if date(left) && number(right) {
        (left.clone(), days(right)?)
    } else if op == Op::Add && number(left) && date(right) {
        (days(left)?, right.clone())
    } else {
        return Ok(None);
    };
    Ok(Some(binary_expr(left, operator, right)))
}

/// A string column or expression is read as a number (recorded on Snowflake
/// 2026-12-20, #257): `NUMBER(18,5)` beside a number, and a `FLOAT` beside a
/// string (literal or not) or a `FLOAT`. A bad value fails `100038` when cast.
/// A boolean or `NULL` beside it is left to [`convert_strings`].
fn read_string_columns(left: Expr, right: Expr, schema: &DFSchema) -> (Expr, Expr) {
    let text = |e: &Expr| {
        !matches!(e, Expr::Literal(..))
            && matches!(
                e.type_of(schema),
                Ok(DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View)
            )
    };
    let (lt, rt) = (text(&left), text(&right));
    if !lt && !rt {
        return (left, right);
    }
    let float = |e: &Expr| e.type_of(schema).is_ok_and(|t| t.is_floating());
    let to_float = |this_text: bool, other: &Expr, other_text: bool| {
        this_text && (other_text || string_literal(other).is_some() || float(other))
    };
    let ty = if to_float(lt, &right, rt) || to_float(rt, &left, lt) {
        DataType::Float64
    } else if (lt && matches!(operand(&right, schema), Some(Operand::Number(_))))
        || (rt && matches!(operand(&left, schema), Some(Operand::Number(_))))
    {
        DataType::Decimal128(18, 5)
    } else {
        return (left, right);
    };
    // A column of a table is never one that a set operation gives a number: its
    // cast stays as a statement writes it, so `t::NUMBER(18,5) + 1` is `t + 1`
    // to `GROUP BY`.
    let table = |e: &Expr| matches!(e, Expr::Column(c) if matches!(c.relation, Some(TableReference::Full { .. })));
    let read = |e: Expr, is_text: bool| match is_text {
        true if table(&e) => Expr::Cast(Cast::new(Box::new(e), ty.clone())),
        true => text_read(e, ty.clone()),
        false => e,
    };
    (read(left, lt), read(right, rt))
}

/// The mark of a cast that the planner writes to read a string as a number.
const READ_TEXT: &str = "snowmock.read_text";

/// `text` read as a number of the type `ty`, marked so that [`read_text`] finds
/// it.
pub(crate) fn text_read(text: Expr, ty: DataType) -> Expr {
    let mark = HashMap::from([(READ_TEXT.to_string(), String::new())]);
    let field = Field::new("", ty, true).with_metadata(mark);
    Expr::Cast(Cast::new_from_field(Box::new(text), Arc::new(field)))
}

/// The operator and operands of `expr`, if it is arithmetic of two.
pub(crate) fn operation(expr: &Expr) -> Option<(Op, &Expr, &Expr)> {
    match expr {
        Expr::ScalarFunction(call) => {
            let op = call.func.inner().downcast_ref::<Arith>()?.op;
            let [left, right, _, _] = call.args.as_slice() else {
                return None;
            };
            Some((op, left, right))
        }
        Expr::BinaryExpr(b) => Some((Op::of_engine(b.op)?, &b.left, &b.right)),
        _ => None,
    }
}

/// The string that `expr` reads as a number, if it is a cast of [`text_read`].
pub(crate) fn read_text(expr: &Expr) -> Option<&Expr> {
    match expr {
        Expr::Cast(c) if c.field.metadata().contains_key(READ_TEXT) => Some(&c.expr),
        _ => None,
    }
}

/// What [`convert_strings`] made of the operands.
enum Converted {
    /// The whole operation, planned.
    Planned(Expr),
    /// The operands to plan, with a type to use in place of a converted
    /// string operand's own (see [`string_type`]).
    Operands(Expr, Expr, (Option<Fixed>, Option<Fixed>)),
}

/// A string literal's text.
pub(crate) fn string_literal(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Literal(
            ScalarValue::Utf8(Some(s))
            | ScalarValue::LargeUtf8(Some(s))
            | ScalarValue::Utf8View(Some(s)),
            _,
        ) => Some(s),
        _ => None,
    }
}

/// A string converted to a number.
pub(crate) enum Parsed {
    /// A plain decimal: unscaled digits and scale.
    Decimal(i128, u8, u8, f64),
    /// Any other number (`1e2`).
    Float(f64),
}

/// Reads `text` as Snowflake converts a string operand: a decimal number
/// stays exact (`'1.5'` is 15 at scale 1), another form of number is a
/// `FLOAT`.
pub(crate) fn parse_number(text: &str) -> Option<Parsed> {
    let t = text.trim();
    let digits = t.strip_prefix(['+', '-']).unwrap_or(t);
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    let plain = !(whole.is_empty() && fraction.is_empty())
        && whole
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit());
    if plain {
        let kept = fraction.trim_end_matches('0');
        let scale = u8::try_from(kept.len()).ok()?;
        let all = format!("{whole}{kept}");
        // The digits the number needs: its significant ones, or its places
        // when it is a fraction of many leading zeros.
        let count = u8::try_from(all.trim_start_matches('0').len().max(1))
            .ok()?
            .max(scale);
        if count <= MAX_PRECISION {
            let v: i128 = all.parse().ok()?;
            return Some(Parsed::Decimal(
                if t.starts_with('-') { -v } else { v },
                count,
                scale,
                t.parse().ok()?,
            ));
        }
    }
    t.parse::<f64>()
        .ok()
        .filter(|v| v.is_finite())
        .map(Parsed::Float)
}

/// The type a converted string has in arithmetic. It is `NUMBER(18,s)` like
/// `NULL` is, so `'1.5' + 1` is `NUMBER(19,1)`; `%` doesn't count it
/// (`'7' % 2` is `NUMBER(2,0)`).
fn string_type(op: Op, digits: u8, scale: u8) -> Fixed {
    if op == Op::Modulo {
        (digits.max(1), scale)
    } else {
        (digits.max(NULL_TYPE.0), scale)
    }
}

/// Whether a number literal is zero.
fn literal_is_zero(value: &ScalarValue) -> bool {
    match value {
        ScalarValue::Float32(Some(v)) => *v == 0.0,
        ScalarValue::Float64(Some(v)) => *v == 0.0,
        ScalarValue::Decimal128(Some(v), ..) => *v == 0,
        other => integer_digits(other).is_some() && other.to_string() == "0",
    }
}

/// The SQL name of an operand's type in an error message.
fn type_name(operand: Operand) -> String {
    match operand {
        Operand::Null => "NUMBER(18,0)".into(),
        Operand::Number((p, s)) => format!("NUMBER({p},{s})"),
    }
}

/// NULL beside a string or `FLOAT` that holds an aggregate, which is read all the same
/// (recorded 2027-01-02, #1716). The engine would drop it beside a NULL.
fn aggregate_beside_null(left: &Expr, right: &Expr, schema: &DFSchema) -> Option<Expr> {
    let of = |e: &Expr| e.type_of(schema).ok();
    // In casts too. What holds an aggregate is none, and can be a long chain.
    let is_null = |e: &Expr| {
        !holds_aggregate(e) && int_args::constant_value(e).is_some_and(|value| value.is_null())
    };
    let value = [(left, right), (right, left)]
        .into_iter()
        .find_map(|(value, null)| {
            let (ty, of_null) = (of(value)?, of(null)?);
            // A string beside a typed number is read as a number, in a function that the
            // engine keeps.
            let number = of_null.is_numeric() && !of_null.is_floating();
            let of_float = of_null.is_floating() || is_text(&of_null) || of_null.is_null();
            let is_read = is_text(&ty) && of_float || ty.is_floating() && (of_float || number);
            // One without a type is a NULL whatever it is, as `(SELECT NULL)`.
            let is_null = || of_null.is_null() || is_null(null);
            (is_read && holds_aggregate(value) && is_null()).then_some(value)
        })?;
    let read = Expr::Cast(Cast::new(Box::new(value.clone()), DataType::Float64));
    Some(unread(&[read], ScalarValue::Float64(None)))
}

/// Both sides as `FLOAT`s, if one is `NULL` and the other a string: Snowflake reads no
/// number from the string then (recorded 2027-01-01, #1716). The string stays in a cast
/// that can't fail, so that `s + NULL` and `u + NULL` remain two expressions.
fn beside_null(left: &Expr, right: &Expr, schema: &DFSchema) -> Option<(Expr, Expr)> {
    let ty = |e: &Expr| e.type_of(schema).ok();
    let is_null = |e: &Expr| matches!(e, Expr::Literal(value, _) if value.data_type().is_null());
    let is_string = |e: &Expr| ty(e).is_some_and(|t| is_text(&t));
    let null = || lit(ScalarValue::Float64(None));
    let read = |e: &Expr| Expr::TryCast(TryCast::new(Box::new(e.clone()), DataType::Float64));
    if is_null(left) && is_string(right) {
        Some((null(), read(right)))
    } else if is_string(left) && is_null(right) {
        Some((read(left), null()))
    } else {
        None
    }
}

/// Converts a string literal operand to a number, as Snowflake does, and
/// fails for a boolean.
///
/// - A string that reads as a decimal becomes a `DECIMAL` literal, typed by
///   [`string_type`] in the arithmetic.
/// - A string that reads as another number, or that meets a `FLOAT` or
///   another string, makes the operation `FLOAT`.
/// - Any other string fails with `100038`, and a boolean beside a number
///   with `001044`.
fn convert_strings(op: Op, left: Expr, right: Expr, schema: &DFSchema) -> Result<Converted> {
    let boolean = |e: &Expr| e.type_of(schema).is_ok_and(|t| t == DataType::Boolean);
    if boolean(&left) || boolean(&right) {
        if let (Some(l), Some(r)) = (
            if boolean(&left) {
                Some("BOOLEAN".to_string())
            } else {
                operand(&left, schema).map(type_name)
            },
            if boolean(&right) {
                Some("BOOLEAN".to_string())
            } else {
                operand(&right, schema).map(type_name)
            },
        ) {
            return Err(sf(SfError::new(
                "001044",
                "42P13",
                format!(
                    "Invalid argument types for function '{}': ({l}, {r})",
                    op.symbol()
                ),
            )));
        }
        return Ok(Converted::Operands(left, right, (None, None)));
    }
    let (ls, rs) = (string_literal(&left), string_literal(&right));
    if ls.is_none() && rs.is_none() {
        return Ok(Converted::Operands(left, right, (None, None)));
    }
    let parse = |text: &str| parse_number(text).ok_or_else(|| sf(numeric_not_recognized(text)));
    let (pl, pr) = (ls.map(parse).transpose()?, rs.map(parse).transpose()?);
    let float = |p: &Parsed| match p {
        Parsed::Float(v) => *v,
        Parsed::Decimal(.., f) => *f,
    };
    let is_float = |e: &Expr| e.type_of(schema).is_ok_and(|t| t.is_floating());
    let usable =
        |p: &Option<Parsed>, e: &Expr| p.is_some() || operand(e, schema).is_some() || is_float(e);
    if !usable(&pl, &left) || !usable(&pr, &right) {
        return Ok(Converted::Operands(left, right, (None, None)));
    }
    let any_float = matches!(pl, Some(Parsed::Float(_))) || matches!(pr, Some(Parsed::Float(_)));
    if (pl.is_some() && pr.is_some()) || any_float || is_float(&left) || is_float(&right) {
        // Two strings, a FLOAT, or a number that isn't exact: a FLOAT.
        let side = |p: &Option<Parsed>, e: Expr| p.as_ref().map_or(e, |p| lit(float(p)));
        return Ok(Converted::Planned(Expr::BinaryExpr(BinaryExpr::new(
            Box::new(side(&pl, left)),
            op.operator(),
            Box::new(side(&pr, right)),
        ))));
    }
    let decimal = |p: &Option<Parsed>, e: Expr| match p {
        Some(Parsed::Decimal(v, count, scale, _)) => (
            Expr::Literal(
                ScalarValue::Decimal128(
                    Some(*v),
                    (*count).max(NULL_TYPE.0),
                    i8::try_from(*scale).unwrap_or(0),
                ),
                None,
            ),
            Some(string_type(op, *count, *scale)),
        ),
        _ => (e, None),
    };
    let (l, lt) = decimal(&pl, left);
    let (r, rt) = decimal(&pr, right);
    Ok(Converted::Operands(l, r, (lt, rt)))
}

/// `l / r` as `NUMBER(precision, scale)`, rounded half away from zero, or
/// `cut`.
pub(crate) fn divide(l: Expr, r: Expr, (precision, scale): Fixed, cut: bool) -> Expr {
    let op = if cut { Op::DivideCut } else { Op::Divide };
    let udf = Arc::new(ScalarUDF::from(Arith::new(op)));
    Expr::ScalarFunction(ScalarFunction::new_udf(
        udf,
        vec![l, r, lit(i64::from(precision)), lit(i64::from(scale))],
    ))
}

/// `snowmock_add(l, r, precision, scale)` and the other operators: `l op r`
/// as `NUMBER(precision, scale)`.
#[derive(Debug, PartialEq, Eq, Hash)]
struct Arith {
    op: Op,
    signature: Signature,
}

impl Arith {
    fn new(op: Op) -> Self {
        Self {
            op,
            signature: Signature::any(4, Volatility::Immutable),
        }
    }
}

/// The precision and scale arguments, which the planner writes as literals.
fn result_args(precision: Option<&ScalarValue>, scale: Option<&ScalarValue>) -> Result<Fixed> {
    let digits = |v: Option<&ScalarValue>| match v {
        Some(ScalarValue::Int64(Some(n))) => u8::try_from(*n).ok(),
        _ => None,
    };
    let (Some(p), Some(s)) = (digits(precision), digits(scale)) else {
        return internal_err!("arithmetic takes a constant precision and scale");
    };
    Ok((p, s))
}

fn sf(e: SfError) -> DataFusionError {
    DataFusionError::External(Box::new(e))
}

impl ScalarUDFImpl for Arith {
    fn name(&self) -> &str {
        self.op.name()
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    /// The engine's own name, written in one pass. Its default writes the name
    /// of each call into the next one's, so a chain of `+` copied its names
    /// again at every level (#868).
    fn schema_name(&self, args: &[Expr]) -> Result<String> {
        let mut name = String::new();
        write_call(&mut name, self.name(), args)?;
        Ok(name)
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let fixed = result_args(
            args.scalar_arguments.get(2).copied().flatten(),
            args.scalar_arguments.get(3).copied().flatten(),
        )?;
        let nullable = args.arg_fields.iter().take(2).any(|f| f.is_nullable());
        let ty = decimal(fixed)?;
        Ok(Arc::new(Field::new(self.name(), ty, nullable)))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let [l, r, _, _] = args.args.as_slice() else {
            return internal_err!("{} takes four arguments", self.name());
        };
        let DataType::Decimal128(precision, scale) = *args.return_field.data_type() else {
            return internal_err!("{} returns a decimal", self.name());
        };
        let nullable = args.return_field.is_nullable();
        let scalar = matches!((l, r), (ColumnarValue::Scalar(_), ColumnarValue::Scalar(_)));
        let rows = if scalar { 1 } else { args.number_rows };
        let (l, ls) = decimals(&l.to_array(rows)?)?;
        let (r, rs) = decimals(&r.to_array(rows)?)?;
        let result = Target {
            precision,
            scale: u8::try_from(scale).unwrap_or(0),
            nullable,
        };
        let mut out = Decimal128Builder::with_capacity(rows);
        for i in 0..rows {
            if l.is_null(i) || r.is_null(i) {
                out.append_null();
            } else {
                let v = compute(self.op, (l.value(i), ls), (r.value(i), rs), result.scale)
                    .and_then(|v| {
                        // The average of the largest values can pass its type.
                        if self.op == Op::DivideCut && !fits(v, precision) {
                            Err(Failure::Overflow)
                        } else {
                            Ok(v)
                        }
                    })
                    .map_err(|failure| {
                        sf(result.error(failure, self.op, (l.value(i), ls), (r.value(i), rs)))
                    })?;
                out.append_value(v);
            }
        }
        let out: ArrayRef = Arc::new(out.finish().with_precision_and_scale(precision, scale)?);
        Ok(if scalar {
            ColumnarValue::Scalar(ScalarValue::try_from_array(&out, 0)?)
        } else {
            ColumnarValue::Array(out)
        })
    }
}

/// The type of `expr`, if it is a call of arithmetic that says it itself: the last two
/// arguments of a fixed-point one are its precision and scale.
pub(crate) fn fixed_type(expr: &Expr) -> Option<DataType> {
    let Expr::ScalarFunction(call) = expr else {
        return None;
    };
    match call_type(call) {
        Some(fixed) => decimal(fixed).ok(),
        None => arith_chains::type_of(call),
    }
}

/// The type of `call`, if it is one of the functions here.
pub(crate) fn call_type(call: &ScalarFunction) -> Option<Fixed> {
    let [_, _, Expr::Literal(precision, _), Expr::Literal(scale, _)] = call.args.as_slice() else {
        return None;
    };
    if !call.func.inner().is::<Arith>() {
        return None;
    }
    result_args(Some(precision), Some(scale)).ok()
}

/// Gives `call`, if it is a fixed-point one with an operand of 38 digits, the precision
/// of its operands where that is higher than the planned one: a bit function of a cast
/// to an integer name is widened after its arithmetic is planned
/// ([`crate::bitwise::int_casts`]). The scale stays.
pub(crate) fn widen(call: &mut ScalarFunction, schema: &DFSchema) -> bool {
    let Some((planned, _)) = call_type(call) else {
        return false;
    };
    let Some(op) = call.func.inner().downcast_ref::<Arith>().map(|a| a.op) else {
        return false;
    };
    let [left, right, precision, _] = call.args.as_mut_slice() else {
        return false;
    };
    let fixed = |e: &Expr| operand(e, schema).and_then(Operand::fixed);
    let (l, r) = (fixed(left), fixed(right));
    if ![l, r].iter().flatten().any(|f| f.0 == MAX_PRECISION) {
        return false;
    }
    let (wider, _) = result_type(op, l, r);
    if wider <= planned {
        return false;
    }
    *precision = lit(i64::from(wider));
    true
}

/// `NUMBER(precision, scale)` as the engine has it.
pub(crate) fn decimal((precision, scale): Fixed) -> Result<DataType> {
    let scale = i8::try_from(scale).map_err(|e| DataFusionError::Internal(e.to_string()))?;
    Ok(DataType::Decimal128(precision, scale))
}

/// Appends `name(a,b,…)`, with arithmetic among the arguments appended in
/// place. A cast has its value's name.
fn write_call(out: &mut String, name: &str, args: &[Expr]) -> Result<()> {
    write!(out, "{name}(")?;
    for (i, arg) in args.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        write_arg(out, arg)?;
    }
    out.push(')');
    Ok(())
}

/// Appends the name of `arg`, an argument of a call.
pub(crate) fn write_arg(out: &mut String, arg: &Expr) -> Result<()> {
    let mut inner = arg;
    while let Expr::Cast(Cast { expr, .. }) | Expr::TryCast(TryCast { expr, .. }) = inner {
        inner = expr;
    }
    match inner {
        Expr::ScalarFunction(call) if call.func.inner().is::<Arith>() => {
            write_call(out, call.func.name(), &call.args)
        }
        _ => Ok(write!(out, "{}", inner.schema_name())?),
    }
}

/// An operand as decimals and their scale. Integers and `NULL` are scale 0.
/// Any other type is a planning error: casting it would round it.
fn decimals(array: &ArrayRef) -> Result<(Decimal128Array, u8)> {
    let array = match array.data_type() {
        DataType::Decimal128(..) => array.clone(),
        t if t.is_integer() || *t == DataType::Null => {
            arrow::compute::cast(array, &DataType::Decimal128(MAX_PRECISION, 0))?
        }
        t => return internal_err!("fixed-point arithmetic on {t}"),
    };
    let DataType::Decimal128(_, scale) = *array.data_type() else {
        return internal_err!("arithmetic on {}", array.data_type());
    };
    let Ok(scale) = u8::try_from(scale) else {
        return internal_err!("arithmetic on a negative scale");
    };
    Ok((array.as_primitive::<Decimal128Type>().clone(), scale))
}

/// Why a value couldn't be computed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Failure {
    DivisionByZero,
    Overflow,
}

/// The result type, for error messages.
struct Target {
    precision: u8,
    scale: u8,
    nullable: bool,
}

impl Target {
    fn error(&self, failure: Failure, op: Op, l: (i128, u8), r: (i128, u8)) -> SfError {
        match failure {
            Failure::DivisionByZero => SfError::new("100051", "22012", "Division by zero"),
            Failure::Overflow => SfError::new(
                "100046",
                "22003",
                format!(
                    "Number out of representable range: type FIXED[SB16]({},{}){{{}}}, value {}",
                    self.precision,
                    self.scale,
                    if self.nullable {
                        "nullable"
                    } else {
                        "not null"
                    },
                    general(approximate(op, l, r)),
                ),
            ),
        }
    }
}

/// `10^n`.
fn pow10(n: u8) -> Option<i256> {
    i256::from_i128(10).checked_pow(u32::from(n))
}

/// Whether `v` has no more than `precision` digits.
fn fits(v: i128, precision: u8) -> bool {
    10_u128
        .checked_pow(precision.into())
        .is_none_or(|limit| v.unsigned_abs() < limit)
}

/// `n / d` rounded half away from zero.
fn divide_rounded(n: i256, d: i256) -> Option<i256> {
    let (q, r) = n.checked_div_rem(d)?;
    let twice = r.wrapping_abs().checked_mul(i256::from_i128(2))?;
    Some(if twice >= d.wrapping_abs() {
        q.checked_add(n.signum().checked_mul(d.signum())?)?
    } else {
        q
    })
}

/// `l op r` at `scale`, each operand an unscaled value and its scale.
fn compute(op: Op, l: (i128, u8), r: (i128, u8), scale: u8) -> Result<i128, Failure> {
    let (a, b) = (i256::from_i128(l.0), i256::from_i128(r.0));
    let up = |v: i256, from: u8| {
        scale
            .checked_sub(from)
            .and_then(pow10)
            .and_then(|f| v.checked_mul(f))
    };
    let exact = match op {
        Op::Add | Op::Subtract | Op::Modulo => {
            let (a, b) = (up(a, l.1), up(b, r.1));
            let (Some(a), Some(b)) = (a, b) else {
                return Err(Failure::Overflow);
            };
            match op {
                Op::Add => a.checked_add(b),
                Op::Subtract => a.checked_sub(b),
                _ if b == i256::ZERO => return Err(Failure::DivisionByZero),
                _ => a.checked_rem(b),
            }
        }
        Op::Multiply => a.checked_mul(b).and_then(|p| {
            (l.1 + r.1)
                .checked_sub(scale)
                .and_then(pow10)
                .and_then(|f| divide_rounded(p, f))
        }),
        Op::Divide | Op::DivideCut | Op::Div0 => {
            if b == i256::ZERO && op == Op::Div0 {
                return Ok(0);
            }
            if b == i256::ZERO {
                return Err(Failure::DivisionByZero);
            }
            (scale + r.1)
                .checked_sub(l.1)
                .and_then(pow10)
                .and_then(|f| a.checked_mul(f))
                .and_then(|n| {
                    if op == Op::DivideCut {
                        n.checked_div(b)
                    } else {
                        divide_rounded(n, b)
                    }
                })
        }
    };
    exact.and_then(i256::to_i128).ok_or(Failure::Overflow)
}

/// `l op r` as a float, for an overflow message.
#[allow(clippy::cast_precision_loss)]
fn approximate(op: Op, l: (i128, u8), r: (i128, u8)) -> f64 {
    let value = |(v, s): (i128, u8)| v as f64 / 10_f64.powi(i32::from(s));
    let (a, b) = (value(l), value(r));
    match op {
        Op::Add => a + b,
        Op::Subtract => a - b,
        Op::Multiply => a * b,
        Op::Divide | Op::DivideCut | Op::Div0 => a / b,
        Op::Modulo => a % b,
    }
}

/// `v` as C's `%g` writes it (`1e+39`), as Snowflake's messages show values.
pub(crate) fn general(v: f64) -> String {
    let text = format!("{v:.5e}");
    let Some((mantissa, exponent)) = text.split_once('e') else {
        return text;
    };
    let exponent: i32 = exponent.parse().unwrap_or(0);
    if (-4..6).contains(&exponent) {
        let fixed = format!("{v:.*}", usize::try_from(5 - exponent).unwrap_or(0));
        return if fixed.contains('.') {
            fixed
                .trim_end_matches('0')
                .trim_end_matches('.')
                .to_string()
        } else {
            fixed
        };
    }
    let mantissa = mantissa.trim_end_matches('0').trim_end_matches('.');
    let sign = if exponent < 0 { '-' } else { '+' };
    format!("{mantissa}e{sign}{:02}", exponent.unsigned_abs())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn result_types_follow_snowflake() {
        // (op, left, right, Snowflake's result), recorded on Snowflake (#109).
        let n = |p, s| Some((p, s));
        let cases = [
            (Op::Add, n(1, 0), n(1, 0), (2, 0)),
            (Op::Add, n(2, 0), n(1, 0), (3, 0)),
            (Op::Add, n(2, 1), n(1, 0), (4, 1)),
            (Op::Add, n(1, 0), n(2, 1), (4, 1)),
            (Op::Add, n(2, 1), n(2, 0), (4, 1)),
            (Op::Add, n(2, 1), n(3, 0), (5, 1)),
            (Op::Add, n(3, 1), n(1, 0), (4, 1)),
            (Op::Add, n(5, 1), n(4, 0), (6, 1)),
            (Op::Add, n(5, 1), n(5, 0), (7, 1)),
            (Op::Add, n(3, 2), n(1, 0), (5, 2)),
            (Op::Add, n(3, 2), n(2, 1), (5, 2)),
            (Op::Add, n(2, 1), n(2, 1), (3, 1)),
            (Op::Add, n(1, 1), n(1, 1), (2, 1)),
            (Op::Add, n(3, 3), n(3, 3), (4, 3)),
            (Op::Add, n(1, 1), n(1, 0), (4, 1)),
            (Op::Add, n(2, 2), n(1, 1), (5, 2)),
            (Op::Add, n(4, 3), n(2, 1), (6, 3)),
            (Op::Add, n(4, 3), n(3, 0), (7, 3)),
            (Op::Add, n(6, 5), n(3, 0), (9, 5)),
            (Op::Add, n(10, 2), n(1, 0), (11, 2)),
            (Op::Add, n(38, 10), n(10, 2), (38, 10)),
            (Op::Add, n(36, 35), n(1, 0), (38, 35)),
            (Op::Add, n(37, 36), n(1, 0), (38, 36)),
            (Op::Add, n(38, 37), n(1, 0), (38, 37)),
            (Op::Add, None, None, (19, 0)),
            (Op::Add, n(1, 0), None, (19, 0)),
            (Op::Subtract, n(2, 1), n(1, 0), (4, 1)),
            (Op::Subtract, n(4, 0), n(1, 0), (5, 0)),
            (Op::Multiply, n(1, 0), n(1, 0), (2, 0)),
            (Op::Multiply, n(2, 1), n(1, 0), (3, 1)),
            (Op::Multiply, n(2, 1), n(2, 1), (4, 2)),
            (Op::Multiply, n(10, 9), n(10, 9), (14, 12)),
            (Op::Multiply, n(15, 14), n(1, 0), (16, 14)),
            (Op::Multiply, n(10, 2), n(10, 2), (20, 4)),
            (Op::Multiply, n(30, 10), n(30, 10), (38, 12)),
            (Op::Multiply, n(10, 2), n(2, 1), (12, 3)),
            (Op::Multiply, n(38, 0), n(10, 2), (38, 2)),
            (Op::Multiply, n(2, 1), n(38, 37), (38, 37)),
            (Op::Multiply, n(12, 8), n(3, 2), (15, 10)),
            (Op::Multiply, n(2, 1), None, (20, 1)),
            (Op::Divide, n(2, 0), n(1, 0), (8, 6)),
            (Op::Divide, n(1, 0), n(1, 0), (7, 6)),
            (Op::Divide, n(2, 1), n(1, 0), (8, 7)),
            (Op::Divide, n(10, 9), n(1, 0), (13, 12)),
            (Op::Divide, n(1, 0), n(2, 1), (8, 6)),
            (Op::Divide, n(3, 0), n(3, 2), (11, 6)),
            (Op::Divide, n(38, 0), n(1, 0), (38, 6)),
            (Op::Divide, n(38, 10), n(1, 0), (38, 12)),
            (Op::Divide, n(38, 30), n(1, 0), (38, 30)),
            (Op::Divide, n(10, 2), n(10, 2), (18, 8)),
            (Op::Divide, n(10, 2), n(38, 0), (16, 8)),
            (Op::Divide, n(20, 10), n(20, 10), (32, 12)),
            (Op::Divide, n(38, 0), n(38, 30), (38, 6)),
            (Op::Divide, n(7, 6), n(1, 0), (13, 12)),
            (Op::Divide, None, n(1, 0), (24, 6)),
            (Op::Modulo, n(1, 0), n(1, 0), (2, 0)),
            (Op::Modulo, n(5, 0), n(1, 0), (5, 0)),
            (Op::Modulo, n(1, 0), n(5, 0), (5, 0)),
            (Op::Modulo, n(2, 1), n(1, 0), (3, 1)),
            (Op::Modulo, n(1, 1), n(1, 1), (3, 1)),
            (Op::Modulo, n(3, 3), n(3, 3), (5, 3)),
            (Op::Modulo, n(3, 2), n(1, 0), (4, 2)),
            (Op::Modulo, n(4, 3), n(3, 0), (6, 3)),
            (Op::Modulo, n(10, 2), n(1, 0), (10, 2)),
            (Op::Modulo, n(36, 35), n(1, 0), (37, 35)),
            (Op::Modulo, n(38, 1), n(38, 0), (38, 1)),
            (Op::Modulo, None, n(1, 0), (2, 0)),
        ];
        for (op, l, r, want) in cases {
            assert_eq!(result_type(op, l, r), want, "{op:?} {l:?} {r:?}");
        }
    }

    #[test]
    fn values_round_half_away_from_zero() {
        let c = |op, l, r, s| compute(op, l, r, s);
        assert_eq!(c(Op::Divide, (10, 0), (4, 0), 6), Ok(2_500_000));
        assert_eq!(c(Op::Divide, (2, 0), (3, 0), 6), Ok(666_667));
        assert_eq!(c(Op::Divide, (-2, 0), (3, 0), 6), Ok(-666_667));
        assert_eq!(c(Op::Divide, (-5, 0), (10_000_000, 0), 6), Ok(-1));
        assert_eq!(c(Op::Divide, (15, 1), (3, 0), 7), Ok(5_000_000));
        assert_eq!(c(Op::Divide, (333_333, 6), (3, 0), 12), Ok(111_111_000_000));
        assert_eq!(
            c(Op::Divide, (1, 0), (0, 0), 6),
            Err(Failure::DivisionByZero)
        );
        assert_eq!(
            c(Op::Multiply, (1_123_456_789, 9), (1_123_456_789, 9), 12),
            Ok(1_262_155_156_750)
        );
        assert_eq!(c(Op::Multiply, (-5, 1), (1, 0), 1), Ok(-5));
        assert_eq!(c(Op::Add, (15, 1), (1, 0), 1), Ok(25));
        assert_eq!(c(Op::Subtract, (15, 1), (1, 0), 1), Ok(5));
        assert_eq!(c(Op::Modulo, (-7, 0), (3, 0), 0), Ok(-1));
        assert_eq!(c(Op::Modulo, (7, 0), (-3, 0), 0), Ok(1));
        assert_eq!(c(Op::Modulo, (123_456, 3), (1, 0), 3), Ok(456));
        assert_eq!(
            c(Op::Modulo, (7, 0), (0, 0), 0),
            Err(Failure::DivisionByZero)
        );
        let big = 10_i128.pow(38) - 1;
        assert_eq!(c(Op::Add, (big, 0), (1, 0), 0), Ok(10_i128.pow(38)));
        assert_eq!(
            c(Op::Multiply, (big, 0), (10, 0), 0),
            Err(Failure::Overflow)
        );
        // 1.5 * 1.5 at scale 37: the product needs more than 128 bits
        // before it is scaled back.
        let one_and_a_half = 15 * 10_i128.pow(36);
        assert_eq!(
            c(Op::Multiply, (one_and_a_half, 37), (one_and_a_half, 37), 37),
            Ok(225 * 10_i128.pow(35))
        );
    }

    #[test]
    fn overflow_values_print_as_snowflake_does() {
        assert_eq!(general(1e39), "1e+39");
        assert_eq!(general(9.025e38), "9.025e+38");
        assert_eq!(general(-1.5e40), "-1.5e+40");
        assert_eq!(general(123_456.0), "123456");
        assert_eq!(general(1.5), "1.5");
    }

    #[test]
    fn literals_have_their_digits() {
        assert_eq!(integer_digits(&ScalarValue::Int64(Some(0))), Some(1));
        assert_eq!(integer_digits(&ScalarValue::Int64(Some(-7))), Some(1));
        assert_eq!(integer_digits(&ScalarValue::Int64(Some(999))), Some(3));
        assert_eq!(integer_digits(&ScalarValue::Int64(Some(1000))), Some(4));
        assert_eq!(
            integer_digits(&ScalarValue::UInt64(Some(u64::MAX))),
            Some(20)
        );
        assert_eq!(integer_digits(&ScalarValue::Int64(None)), None);
    }

    #[test]
    fn strings_read_as_snowflake_converts_them() {
        let decimal = |t| match parse_number(t) {
            Some(Parsed::Decimal(v, p, s, _)) => Some((v, p, s)),
            _ => None,
        };
        assert_eq!(decimal("1"), Some((1, 1, 0)));
        assert_eq!(decimal(" -1.50 "), Some((-15, 2, 1)));
        assert_eq!(decimal("007"), Some((7, 1, 0)));
        assert!(matches!(parse_number("1e2"), Some(Parsed::Float(v)) if (v - 100.0).abs() < 1e-9));
        assert!(parse_number("a").is_none());
        assert!(parse_number("").is_none());
        assert!(parse_number(".").is_none());
        assert!(parse_number("inf").is_none());
    }

    #[test]
    fn long_strings_keep_their_digits_or_become_float() {
        let decimal = |t| match parse_number(t) {
            Some(Parsed::Decimal(_, p, s, _)) => Some((p, s)),
            _ => None,
        };
        // Precision covers the scale as well as the significant digits.
        assert_eq!(decimal("0.0000000000000000001"), Some((19, 19)));
        assert_eq!(decimal("12345678901234567890123"), Some((23, 0)));
        // More than 38 places in all is no NUMBER.
        assert!(matches!(
            parse_number("0.000000000000000000000000000000000000001"),
            Some(Parsed::Float(_))
        ));
        assert!(matches!(
            parse_number("1234567890123456789012345678901234567890"),
            Some(Parsed::Float(_))
        ));
        // A string counts for its digits, at least 18 (`%` ignores the 18).
        assert_eq!(string_type(Op::Add, 23, 0), (23, 0));
        assert_eq!(string_type(Op::Add, 1, 0), (18, 0));
        assert_eq!(string_type(Op::Modulo, 2, 0), (2, 0));
        assert_eq!(string_type(Op::Modulo, 1, 1), (1, 1));
    }
}
