//! Compares a `DATE` with a timestamp by day. A `DATE` is its midnight, in the
//! session's zone beside a `TIMESTAMP_LTZ` (recorded, #528), but the engine's
//! timestamps end in 2262, and `9999-12-31` for "still valid" is common.
//!
//! So [`rewrite`] doesn't cast the `DATE`. The timestamp becomes the `DATE` that
//! gives the same answer: `d > t` is `d > ` the last day that begins by `t`. A
//! timestamp that is no midnight equals no `DATE`, so for `=` it becomes one that
//! doesn't occur. The `DATE` column stays bare, so partitions are skipped with
//! it and a join has its keys.
//!
//! A constant `DATE` is cast instead, to the nearest end of the range when it lies
//! outside, so that the timestamp column stays bare. So is any `DATE` in a
//! `BETWEEN` of a timestamp that isn't constant, or in a list with other
//! timestamps. Only a timestamp at the very first or last nanosecond of the range
//! would compare wrongly with one of these.
//!
//! A function that gives the `DATE` back as a timestamp (`GREATEST`,
//! `COALESCE`) still can't take such a day (#228).

use crate::typing::TypeOf as _;
use std::sync::Arc;

use arrow::array::timezone::Tz;
use arrow::array::{AsArray, Date32Array};
use arrow::datatypes::{DataType, Date32Type, Field, FieldRef};
use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::common::{Column, DFSchema, ScalarValue, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::expr::Between;
use datafusion::logical_expr::{
    ColumnarValue, Expr, LogicalPlan, Operator, Projection, ReturnFieldArgs, ScalarFunctionArgs,
    ScalarUDF, ScalarUDFImpl, Signature, Subquery, Volatility, binary_expr,
};

use crate::date_trunc::{instant, local};
use crate::instants::{self, Stamp, ltz_type, ntz_type};
use crate::ltz::{input_schema, keys_as_positions, map_named, overflow, positions_as_keys, zone};
use crate::outer_refs;

const DAY: i128 = 86_400_000_000_000;

/// The day that stands for a timestamp which is no midnight, about 5.8 million
/// years ago. No `DATE` is that early.
const NO_DAY: i32 = i32::MIN;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum To {
    /// The last day that begins at the timestamp or before.
    Last,
    /// The first day that begins at the timestamp or after.
    First,
    /// The day that begins at the timestamp, or [`NO_DAY`].
    Same,
    /// The midnight of a `DATE`, or the end of the range nearest to it.
    Midnight,
}

impl To {
    /// What `t` becomes in `d <op> t`.
    fn beside(op: Operator) -> Option<Self> {
        Some(match op {
            Operator::Gt | Operator::LtEq => Self::Last,
            Operator::GtEq | Operator::Lt => Self::First,
            Operator::Eq
            | Operator::NotEq
            | Operator::IsDistinctFrom
            | Operator::IsNotDistinctFrom => Self::Same,
            _ => return None,
        })
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Compared {
    to: To,
    /// The zone of a `TIMESTAMP_LTZ`, `None` for a `TIMESTAMP_NTZ`.
    time_zone: Option<String>,
    signature: Signature,
}

/// The instant at which `day` begins.
fn midnight(day: i64, tz: Option<&Tz>) -> i128 {
    let wall = i128::from(day) * DAY;
    // Without an offset the day is far outside the range in any case.
    instant(wall, tz).unwrap_or(wall)
}

/// The day that stands for the timestamp `at`.
fn day(at: i128, to: To, tz: Option<&Tz>) -> i32 {
    let wall = local(at, tz).unwrap_or(at);
    // A clock set back past midnight shows the day before again.
    let mut last = i64::try_from(wall.div_euclid(DAY)).unwrap_or_default() + 1;
    while midnight(last, tz) > at {
        last -= 1;
    }
    let found = match to {
        To::Last | To::Midnight => last,
        To::Same if midnight(last, tz) == at => last,
        To::Same => return NO_DAY,
        To::First => {
            let mut first = last + 1;
            // More than once where a zone skips a whole day.
            while midnight(first - 1, tz) >= at {
                first -= 1;
            }
            first
        }
    };
    i32::try_from(found).unwrap_or(NO_DAY)
}

impl ScalarUDFImpl for Compared {
    fn name(&self) -> &str {
        match self.to {
            To::Midnight => "snowmock_midnight",
            _ => "snowmock_compared_day",
        }
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        Ok(match (self.to, &self.time_zone) {
            (To::Midnight, None) => ntz_type(),
            (To::Midnight, Some(_)) => ltz_type(),
            _ => DataType::Date32,
        })
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let nullable = args.arg_fields.iter().any(|f| f.is_nullable());
        let ty = self.return_type(&[])?;
        Ok(Arc::new(Field::new(self.name(), ty, nullable)))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let [value] = args.args.as_slice() else {
            return internal_err!("{} takes one argument", self.name());
        };
        let is_scalar = matches!(value, ColumnarValue::Scalar(_));
        let array = value.to_array(if is_scalar { 1 } else { args.number_rows })?;
        let tz = self.time_zone.as_deref().map(zone).transpose()?;
        let out: arrow::array::ArrayRef = if self.to == To::Midnight {
            let Some(days) = array.as_primitive_opt::<Date32Type>() else {
                return internal_err!("{} of a {}", self.name(), array.data_type());
            };
            let begins = |day: i32| instants::clamped(midnight(day.into(), tz.as_ref()));
            let out = days.iter().map(|day| Ok(day.map(begins)));
            instants::column(tz.is_some(), out, overflow)?
        } else {
            let out: Date32Array = instants::values(&array)?
                .map(|at| at.map(|at| day(at, self.to, tz.as_ref())))
                .collect();
            Arc::new(out)
        };
        Ok(if is_scalar {
            ColumnarValue::Scalar(ScalarValue::try_from_array(&out, 0)?)
        } else {
            ColumnarValue::Array(out)
        })
    }
}

/// The types that are compared here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Date,
    Ntz,
    Ltz,
    Null,
}

impl Kind {
    fn of(ty: &DataType) -> Option<Self> {
        match ty {
            DataType::Date32 => Some(Self::Date),
            DataType::Null => Some(Self::Null),
            ty => match Stamp::of(ty)? {
                Stamp::Ntz => Some(Self::Ntz),
                Stamp::Ltz => Some(Self::Ltz),
                Stamp::Tz => None,
            },
        }
    }

    fn is_timestamp(self) -> bool {
        matches!(self, Self::Ntz | Self::Ltz)
    }
}

/// Whether `expr` has the same value for each row.
fn is_constant(expr: &Expr) -> bool {
    !expr.any_column_refs()
        && !expr.contains_outer()
        && !expr
            .exists(|e| Ok(matches!(e, Expr::ScalarSubquery(_))))
            .unwrap_or(true)
}

/// The function that `expr` is a call of, and its argument.
fn compared(expr: &Expr) -> Option<(&Compared, &Expr)> {
    let Expr::ScalarFunction(call) = expr else {
        return None;
    };
    Some((call.func.inner().downcast_ref()?, call.args.first()?))
}

/// `d = t` for `d >= t AND d <= t`, already rewritten, in any order. The engine
/// runs some correlated subqueries only with the equality, and doesn't find it
/// when `t` became two days.
fn same_day(left: &Expr, right: &Expr) -> Option<Expr> {
    // `d <= day`, whichever side `d` is on.
    let bound = |expr: &Expr| {
        let Expr::BinaryExpr(b) = expr else {
            return None;
        };
        let (date, op, day) = match compared(&b.right) {
            Some(day) => (b.left.as_ref().clone(), b.op, day),
            None => (b.right.as_ref().clone(), b.op.swap()?, compared(&b.left)?),
        };
        let (function, time) = day;
        match (op, function.to) {
            (Operator::GtEq, To::First) | (Operator::LtEq, To::Last) => {}
            _ => return None,
        }
        Some((date, op, function.time_zone.clone(), time.clone()))
    };
    let ((d1, op1, zone1, t1), (d2, op2, zone2, t2)) = (bound(left)?, bound(right)?);
    (d1 == d2 && op1 != op2 && zone1 == zone2 && t1 == t2).then(|| d1.eq(call(To::Same, zone1, t1)))
}

/// `to` of `value`, in the zone of a `TIMESTAMP_LTZ`.
fn call(to: To, time_zone: Option<String>, value: Expr) -> Expr {
    ScalarUDF::from(Compared {
        to,
        time_zone,
        signature: Signature::any(1, Volatility::Immutable),
    })
    .call(vec![value])
}

struct Rewriter<'a> {
    time_zone: &'a str,
}

impl Rewriter<'_> {
    /// Puts `to` of `value` in its place, where `timestamp` is the type of the
    /// timestamp in the comparison.
    fn wrap(&self, value: &mut Expr, to: To, timestamp: Kind) {
        let time_zone = (timestamp == Kind::Ltz).then(|| self.time_zone.to_string());
        *value = call(to, time_zone, std::mem::take(value));
    }

    /// `left <op> right`.
    fn pair(
        &self,
        left: &mut Expr,
        op: Operator,
        right: &mut Expr,
        schema: &DFSchema,
    ) -> Result<bool> {
        if To::beside(op).is_none() {
            return Ok(false);
        }
        let (a, b) = (
            Kind::of(&left.type_of(schema)?),
            Kind::of(&right.type_of(schema)?),
        );
        let (date, op, time, kind) = match (a, b) {
            (Some(Kind::Date), Some(kind)) if kind.is_timestamp() => (left, op, right, kind),
            (Some(kind), Some(Kind::Date)) if kind.is_timestamp() => {
                (right, op.swap().unwrap_or(op), left, kind)
            }
            _ => return Ok(false),
        };
        if is_constant(date) {
            self.wrap(date, To::Midnight, kind);
        } else if let Some(to) = To::beside(op) {
            self.wrap(time, to, kind);
        }
        Ok(true)
    }

    /// Whether `value` is a timestamp and each of `others` a `DATE`, not all of
    /// them constant: then the timestamp is the side to change, so that the
    /// columns stay bare. Its type, if so.
    fn among_days(value: &Expr, others: &[&Expr], schema: &DFSchema) -> Result<Option<Kind>> {
        let of = Kind::of(&value.type_of(schema)?).filter(|kind| kind.is_timestamp());
        let mut constant = true;
        for other in others {
            match Kind::of(&other.type_of(schema)?) {
                Some(Kind::Date) => constant &= is_constant(other),
                Some(Kind::Null) => {}
                _ => return Ok(None),
            }
        }
        Ok(of.filter(|_| !constant))
    }

    /// `value` equal to one of `others`.
    fn equal(&self, value: &mut Expr, others: Vec<&mut Expr>, schema: &DFSchema) -> Result<bool> {
        let days: Vec<&Expr> = others.iter().map(|e| &**e).collect();
        if let Some(kind) = Self::among_days(value, &days, schema)? {
            self.wrap(value, To::Same, kind);
            return Ok(true);
        }
        let others = others.into_iter().map(|e| (e, To::Same)).collect();
        self.list(value, others, schema)
    }

    /// A constant timestamp between two values of which one is a `DATE` column, as
    /// two comparisons: it becomes a different day for each `DATE`.
    fn between_days(&self, between: &Between, schema: &DFSchema) -> Result<Option<Expr>> {
        let (value, low, high) = (&between.expr, &between.low, &between.high);
        let kind = |e: &Expr| Ok::<_, DataFusionError>(Kind::of(&e.type_of(schema)?));
        let (of, bounds) = (kind(value)?, [(low, kind(low)?), (high, kind(high)?)]);
        if !of.is_some_and(Kind::is_timestamp)
            || !is_constant(value)
            || bounds.iter().any(|(_, kind)| kind.is_none())
            || !bounds
                .iter()
                .any(|(bound, kind)| *kind == Some(Kind::Date) && !is_constant(bound))
        {
            return Ok(None);
        }
        let side = |op: Operator, bound: &Expr| -> Result<Expr> {
            let (mut left, mut right) = (value.as_ref().clone(), bound.clone());
            self.pair(&mut left, op, &mut right, schema)?;
            Ok(binary_expr(left, op, right))
        };
        let both = side(Operator::GtEq, low)?.and(side(Operator::LtEq, high)?);
        Ok(Some(if between.negated { !both } else { both }))
    }

    /// `value` compared with each of `others` by its operator.
    fn list(&self, value: &Expr, others: Vec<(&mut Expr, To)>, schema: &DFSchema) -> Result<bool> {
        let kinds = others
            .iter()
            .map(|(e, _)| Ok(Kind::of(&e.type_of(schema)?)))
            .collect::<Result<Option<Vec<Kind>>>>()?;
        let (Some(of), Some(kinds)) = (Kind::of(&value.type_of(schema)?), kinds) else {
            // A string, say, is read as the type that the others give.
            return Ok(false);
        };
        let mut changed = false;
        for ((other, to), kind) in others.into_iter().zip(kinds) {
            if of == Kind::Date && kind.is_timestamp() {
                self.wrap(other, to, kind);
                changed = true;
            } else if of.is_timestamp() && kind == Kind::Date {
                self.wrap(other, To::Midnight, of);
                changed = true;
            }
        }
        Ok(changed)
    }

    /// The same for the column that a subquery gives.
    fn subquery(
        &self,
        value: &Expr,
        op: Operator,
        subquery: &mut Subquery,
        schema: &DFSchema,
    ) -> Result<bool> {
        let plan = Arc::clone(&subquery.subquery);
        let mut columns = plan.schema().iter();
        let (Some((qualifier, field)), None, Some(to)) =
            (columns.next(), columns.next(), To::beside(op))
        else {
            return Ok(false);
        };
        let of = Kind::of(&value.type_of(schema)?);
        let (to, kind) = match (of, Kind::of(field.data_type())) {
            (Some(Kind::Date), Some(kind)) if kind.is_timestamp() => (to, kind),
            (Some(of), Some(Kind::Date)) if of.is_timestamp() => (To::Midnight, of),
            _ => return Ok(false),
        };
        let mut column = Expr::Column(Column::new(qualifier.cloned(), field.name()));
        self.wrap(&mut column, to, kind);
        let column = column.alias_qualified(qualifier.cloned(), field.name());
        subquery.subquery = Arc::new(LogicalPlan::Projection(Projection::try_new(
            vec![column],
            Arc::clone(&plan),
        )?));
        Ok(true)
    }

    fn expr(&self, mut expr: Expr, schema: &DFSchema) -> Result<Transformed<Expr>> {
        if let Expr::Between(b) = &mut expr
            && b.low == b.high
            && !b.negated
        {
            // The equality that it is.
            let mut time = b.low.as_ref().clone();
            if self.pair(&mut b.expr, Operator::Eq, &mut time, schema)? {
                let value = std::mem::take(b.expr.as_mut());
                return Ok(Transformed::yes(value.eq(time)));
            }
        }
        if let Expr::Between(b) = &expr
            && let Some(both) = self.between_days(b, schema)?
        {
            return Ok(Transformed::yes(both));
        }
        let changed = match &mut expr {
            Expr::BinaryExpr(b) if b.op == Operator::And => {
                let Some(same) = same_day(&b.left, &b.right) else {
                    return Ok(Transformed::no(expr));
                };
                expr = same;
                true
            }
            Expr::BinaryExpr(b) => self.pair(&mut b.left, b.op, &mut b.right, schema)?,
            Expr::Between(b) => {
                let bounds = vec![(b.low.as_mut(), To::First), (b.high.as_mut(), To::Last)];
                self.list(&b.expr, bounds, schema)?
            }
            Expr::InList(list) => {
                self.equal(&mut list.expr, list.list.iter_mut().collect(), schema)?
            }
            Expr::Case(case) => match &mut case.expr {
                Some(operand) => {
                    let whens = case.when_then_expr.iter_mut();
                    self.equal(
                        operand,
                        whens.map(|(when, _)| when.as_mut()).collect(),
                        schema,
                    )?
                }
                None => false,
            },
            Expr::InSubquery(s) => self.subquery(&s.expr, Operator::Eq, &mut s.subquery, schema)?,
            Expr::SetComparison(s) => self.subquery(&s.expr, s.op, &mut s.subquery, schema)?,
            Expr::ScalarFunction(f) if f.func.name() == "nullif" => match f.args.as_mut_slice() {
                [first, second] => self.list(first, vec![(second, To::Same)], schema)?,
                _ => false,
            },
            _ => false,
        };
        Ok(Transformed::new_transformed(expr, changed))
    }

    fn node(&self, node: LogicalPlan) -> Result<Transformed<LogicalPlan>> {
        let schema = input_schema(&node)?;
        let mut node = map_named(node, |e| e.transform_up(|e| self.expr(e, &schema)))?;
        // A join's keys are pairs of expressions, compared with each other.
        if let LogicalPlan::Join(join) = &mut node.data {
            for (left, right) in &mut join.on {
                node.transformed |= self.pair(left, Operator::Eq, right, &schema)?;
            }
        }
        node.map_data(LogicalPlan::recompute_schema)
    }
}

/// Makes `left <op> right` of a `DATE` and a timestamp one by day, in the zone
/// `time_zone`. [`rewrite`] does so for the comparisons that are only seen in the plan.
pub(crate) fn pair(
    (left, op, right): (&mut Expr, Operator, &mut Expr),
    schema: &DFSchema,
    time_zone: &str,
) -> Result<bool> {
    Rewriter { time_zone }.pair(left, op, right, schema)
}

/// [`pair`] for the two arguments of a `NULLIF`, which has the type of the first.
pub(crate) fn nullif(
    first: &Expr,
    second: &mut Expr,
    schema: &DFSchema,
    time_zone: &str,
) -> Result<bool> {
    Rewriter { time_zone }.list(first, vec![(second, To::Same)], schema)
}

/// `plan` with each comparison of a `DATE` and a timestamp made by day.
pub(crate) fn rewrite(plan: LogicalPlan, time_zone: &str) -> Result<LogicalPlan> {
    let rewriter = Rewriter { time_zone };
    // `GROUPING` has to find its key again after both are rewritten.
    let Some(marked) = keys_as_positions(plan.clone())? else {
        return Ok(plan);
    };
    let rewritten = outer_refs::transform_up(marked, |node| rewriter.node(node))?;
    if !rewritten.transformed {
        return Ok(plan);
    }
    let rewritten = rewritten
        .data
        .transform_up_with_subqueries(positions_as_keys)?;
    // The walk worked the schemas out again, so give the columns their widths.
    crate::plan_widths::widest(rewritten.data)
}
