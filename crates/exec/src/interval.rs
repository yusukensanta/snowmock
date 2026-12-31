//! `+` and `-` with an `INTERVAL`. Recorded on Snowflake 2026-12-26:
//!
//! - `x + INTERVAL '1 day, 2 hours'` is a `DATEADD` for each part of the text, in
//!   the order written, so a `DATE` stays one unless a part is below a day. A part
//!   without a unit is seconds. The interval comes second.
//! - `INTERVAL '1' day`, with its unit outside the text, is a value of its own type.
//!   A day of it is 24 hours: a `DATE` becomes a `TIMESTAMP_NTZ`, and a
//!   `TIMESTAMP_LTZ` moves by the instant. It can come first in a sum, and doesn't
//!   go with a `TIME`.
//!
//! `snowmock-sql` writes an `INTERVAL` as `snowmock_interval(text, unit)`, and
//! [`Planner`] replaces the operator beside it. It also compares one with a
//! unit outside its text with the difference of two timestamps. Elsewhere an
//! interval isn't supported.

use crate::typing::TypeOf as _;
use datafusion::common::{DFSchema, ScalarValue, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::Operator;
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawBinaryExpr};
use datafusion::logical_expr::sqlparser::ast::BinaryOperator;
use datafusion::logical_expr::{
    ColumnarValue, Expr, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, Volatility,
    binary_expr, lit,
};

use arrow::datatypes::{DataType, TimeUnit};
use snowmock_core::SfError;

use crate::StatementTime;
use crate::date_add::{self, Kind};
use crate::date_trunc::Part;
use crate::mixed_bytes::{invalid_arguments, type_name};
use crate::week::sf;

const NAME: &str = "snowmock_interval";

/// The function to register in every engine session.
pub(crate) fn function() -> ScalarUDF {
    ScalarUDF::from(Marker {
        signature: Signature::any(2, Volatility::Immutable),
    })
}

/// An `INTERVAL` until [`Planner`] replaces the operator beside it.
#[derive(Debug, PartialEq, Eq, Hash)]
struct Marker {
    signature: Signature,
}

impl ScalarUDFImpl for Marker {
    fn name(&self) -> &'static str {
        NAME
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        Err(sf(SfError::not_supported(
            "an INTERVAL that isn't added to or subtracted from a value",
        )))
    }

    fn invoke_with_args(&self, _: ScalarFunctionArgs) -> Result<ColumnarValue> {
        internal_err!("{NAME} is planned as another function")
    }
}

/// The text and the unit of an `INTERVAL`; the unit is empty if there is none.
fn interval(expr: &Expr) -> Option<(&str, &str)> {
    let Expr::ScalarFunction(call) = expr else {
        return None;
    };
    let [Expr::Literal(text, _), Expr::Literal(unit, _)] = call.args.as_slice() else {
        return None;
    };
    if call.func.name() != NAME {
        return None;
    }
    let text_of = |value: &'_ ScalarValue| value.try_as_str().is_some();
    if !text_of(text) || !text_of(unit) {
        return None;
    }
    Some((
        text.try_as_str().flatten().unwrap_or_default(),
        unit.try_as_str().flatten().unwrap_or_default(),
    ))
}

/// The parts that can be added to one value, in one text or in several intervals,
/// also when there are casts or functions between them.
/// Each is a call around the one before it. The engine works out the types of
/// such calls again and again: 400 take half a minute, and more use up the stack.
const MAX_PARTS: usize = 100;

/// Something to add: how many of a part, a `FLOAT` or a `BIGINT`, and the part.
type Step = (ScalarValue, Part);

fn too_many() -> DataFusionError {
    sf(SfError::not_supported(format!(
        "adding more than {MAX_PARTS} parts of an INTERVAL to one value"
    )))
}

/// The amounts and parts of the text of an `INTERVAL` without a unit outside of it.
pub(crate) fn parts(text: &str) -> Result<Vec<(f64, Part)>> {
    let steps = Reader { text, at: 0 }.steps()?;
    steps
        .into_iter()
        .map(|(amount, part)| match amount {
            ScalarValue::Float64(Some(amount)) => Ok((amount, part)),
            other => internal_err!("an amount of an INTERVAL that is {other}"),
        })
        .collect()
}

/// Reads the text of an `INTERVAL` without a unit outside of it.
struct Reader<'a> {
    text: &'a str,
    at: usize,
}

impl<'a> Reader<'a> {
    fn rest(&self) -> &'a str {
        &self.text[self.at..]
    }

    fn skip_spaces(&mut self) {
        let rest = self.rest();
        self.at += rest.len() - rest.trim_start().len();
        // The rest is a comment.
        if self.rest().starts_with("--") {
            self.at = self.text.len();
        }
    }

    /// The characters from here that `is` accepts, which are passed.
    fn take(&mut self, is: impl Fn(char) -> bool) -> &'a str {
        let rest = self.rest();
        let end = rest.find(|c| !is(c)).unwrap_or(rest.len());
        self.at += end;
        &rest[..end]
    }

    /// Fails at what comes next.
    fn unexpected(&self) -> DataFusionError {
        let rest = self.rest();
        let word = rest
            .find(|c: char| !is_word(c))
            .filter(|&end| end > 0)
            .or_else(|| {
                rest.chars()
                    .next()
                    .filter(|c| !is_word(*c))
                    .map(char::len_utf8)
            })
            .unwrap_or(rest.len());
        let token = if rest.is_empty() {
            "<EOF>"
        } else {
            &rest[..word]
        };
        syntax_error(self.at, token)
    }

    /// An amount with its sign. It is a `FLOAT`, as the messages show.
    fn amount(&mut self) -> Result<f64> {
        self.skip_spaces();
        let start = self.at;
        let mut number = String::new();
        if let Some(sign @ ('+' | '-')) = self.rest().chars().next() {
            self.at += 1;
            number.push(sign);
            self.skip_spaces();
        }
        let digits = self.at;
        self.take(|c| c.is_ascii_digit());
        if self.rest().starts_with('.') {
            self.at += 1;
            self.take(|c| c.is_ascii_digit());
        }
        // An exponent, unless it is the start of a unit.
        let mantissa = self.at;
        if self.rest().starts_with(['e', 'E']) {
            self.at += 1;
            if self.rest().starts_with(['+', '-']) {
                self.at += 1;
            }
            if self.take(|c| c.is_ascii_digit()).is_empty() {
                self.at = mantissa;
            }
        }
        number.push_str(&self.text[digits..self.at]);
        number.parse().map_err(|_| {
            // At the word where a number should be, or after a sign.
            self.at = if self.at == mantissa && digits == mantissa {
                digits
            } else {
                start
            };
            self.unexpected()
        })
    }

    fn steps(mut self) -> Result<Vec<Step>> {
        let mut steps = Vec::new();
        loop {
            let amount = self.amount()?;
            self.skip_spaces();
            let unit = if self.rest().starts_with(|c: char| c.is_ascii_digit()) {
                ""
            } else {
                self.take(is_word)
            };
            let part = if unit.is_empty() {
                Part::Second
            } else {
                Part::parse(unit).ok_or_else(|| {
                    sf(SfError::new(
                        "002130",
                        "22023",
                        format!("SQL compilation error: {unit} is not recognized as a date type."),
                    ))
                })?
            };
            if steps.len() == MAX_PARTS {
                return Err(too_many());
            }
            steps.push((ScalarValue::from(amount), part));
            self.skip_spaces();
            if self.rest().is_empty() {
                return Ok(steps);
            }
            if !self.rest().starts_with(',') {
                return Err(self.unexpected());
            }
            self.at += 1;
            self.skip_spaces();
        }
    }
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

fn syntax_error(at: usize, token: &str) -> DataFusionError {
    sf(SfError::new(
        "001003",
        "42000",
        format!(
            "SQL compilation error:\nsyntax error line 1 at position {at} unexpected '{token}'."
        ),
    ))
}

/// What `INTERVAL '<text>' <unit>` adds.
fn typed(text: &str, unit: &str) -> Result<Step> {
    let upper = unit.to_ascii_uppercase();
    let unit = upper.strip_suffix('S').unwrap_or(&upper);
    let invalid = |kind: &str, formats: &str| {
        sf(SfError::new(
            "260018",
            "2200V",
            format!("{kind} Interval '{text}' is invalid, expected format is {formats}"),
        ))
    };
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    let is_whole = |digits: &str| {
        !digits.is_empty() && digits.len() <= 9 && digits.bytes().all(|b| b.is_ascii_digit())
    };
    let sign = if text.starts_with('-') { -1 } else { 1 };
    let whole = |digits: &str| {
        is_whole(digits)
            .then(|| digits.parse::<i64>().ok())
            .flatten()
    };
    let step = match unit {
        "YEAR" => (whole(digits), Part::Year),
        "MONTH" => (whole(digits), Part::Month),
        // It moves the instant, which `DATEADD` of days doesn't.
        "DAY" => (whole(digits).map(|n| n * 86_400), Part::Second),
        "HOUR" => (whole(digits), Part::Hour),
        "MINUTE" => (whole(digits), Part::Minute),
        "SECOND" => {
            let (seconds, fraction) = digits.split_once('.').unwrap_or((digits, "0"));
            let nanos = whole(fraction).and(whole(&format!("{fraction:0<9}")));
            let sum = whole(seconds)
                .zip(nanos)
                .map(|(s, n)| s * 1_000_000_000 + n);
            (sum, Part::Nanosecond)
        }
        "WEEK" | "QUARTER" => return Err(syntax_error(0, &unit.to_ascii_lowercase())),
        _ => {
            return Err(sf(SfError::not_supported(format!("INTERVAL … {upper}"))));
        }
    };
    match step {
        (Some(amount), part) => Ok((ScalarValue::from(sign * amount), part)),
        (None, Part::Year | Part::Month) => Err(invalid("Year-Month", "'<sign>N(p)'")),
        (None, _) => Err(invalid("Day-Time", "'<sign>N(p)'")),
    }
}

/// Plans `+` and `-` with an `INTERVAL`. It comes before every other planner
/// of operators.
#[derive(Debug)]
pub(crate) struct Planner {
    dates: date_add::Planner,
}

impl Planner {
    pub(crate) fn new(time: &StatementTime) -> Self {
        Self {
            dates: date_add::Planner::new(time),
        }
    }
}

/// The type of an operand in a message.
fn shown(expr: &Expr, schema: &DFSchema) -> Result<String> {
    Ok(match interval(expr) {
        Some((_, "")) => "INTERVAL".to_string(),
        Some((_, unit)) => {
            let unit = unit.to_ascii_uppercase();
            format!("INTERVAL {}(9)", unit.strip_suffix('S').unwrap_or(&unit))
        }
        // One timestamp minus another.
        None if matches!(expr.type_of(schema)?, DataType::Duration(_)) => {
            "INTERVAL DAY(9) TO SECOND(9)".to_string()
        }
        None => type_name(expr, schema)?,
    })
}

/// A comparison of a subtraction of two timestamps with an `INTERVAL` whose
/// unit is outside its text (recorded, #577): the engine's difference beside a
/// duration of the same length.
fn compared(expr: &RawBinaryExpr, schema: &DFSchema) -> Result<Option<Expr>> {
    let op = match expr.op {
        BinaryOperator::Eq => Operator::Eq,
        BinaryOperator::NotEq => Operator::NotEq,
        BinaryOperator::Lt => Operator::Lt,
        BinaryOperator::LtEq => Operator::LtEq,
        BinaryOperator::Gt => Operator::Gt,
        BinaryOperator::GtEq => Operator::GtEq,
        _ => return Ok(None),
    };
    let (difference, (text, unit), first) = match (interval(&expr.left), interval(&expr.right)) {
        (None, Some(interval)) => (&expr.left, interval, false),
        (Some(interval), None) => (&expr.right, interval, true),
        _ => return Ok(None),
    };
    let ty = difference.type_of(schema)?;
    let DataType::Duration(TimeUnit::Nanosecond) = ty else {
        return Ok(None);
    };
    // The subtraction itself: the engine's sum of differences wraps past 292
    // years, and a column could hold one.
    let subtracted = matches!(difference, Expr::BinaryExpr(b) if b.op == Operator::Minus);
    if unit.is_empty() || !subtracted {
        return Ok(None);
    }
    let (ScalarValue::Int64(Some(amount)), part) = typed(text, unit)? else {
        return Ok(None);
    };
    let Some(step) = part.step() else {
        let unit = part.canonical().to_ascii_uppercase();
        return Err(sf(SfError::new(
            "001038",
            "22023",
            format!(
                "SQL compilation error:\nCan not convert parameter 'CAST('{text}' AS INTERVAL \
                 {unit}(9))' of type [INTERVAL {unit}(9)] into expected type [INTERVAL DAY(9) TO \
                 SECOND(9)]"
            ),
        )));
    };
    let Some(nanos) = amount.checked_mul(step) else {
        return Err(sf(SfError::not_supported(
            "an INTERVAL of more than 292 years",
        )));
    };
    let length = lit(ScalarValue::DurationNanosecond(Some(nanos)));
    let difference = difference.clone();
    Ok(Some(if first {
        binary_expr(length, op, difference)
    } else {
        binary_expr(difference, op, length)
    }))
}

impl ExprPlanner for Planner {
    fn plan_binary_op(
        &self,
        expr: RawBinaryExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawBinaryExpr>> {
        let (left, right) = (interval(&expr.left), interval(&expr.right));
        if left.is_none() && right.is_none() {
            return Ok(PlannerResult::Original(expr));
        }
        if let Some(compared) = compared(&expr, schema)? {
            return Ok(PlannerResult::Planned(compared));
        }
        let is_typed = |side: Option<(&str, &str)>, expr: &Expr| -> Result<bool> {
            Ok(match side {
                Some((_, unit)) => !unit.is_empty(),
                None => matches!(expr.type_of(schema)?, DataType::Duration(_)),
            })
        };
        let types = (is_typed(left, &expr.left)?, is_typed(right, &expr.right)?);
        let is_sum = matches!(expr.op, BinaryOperator::Plus | BinaryOperator::Minus);
        // One without a unit goes with nothing but a value it is added to.
        let has_untyped = [left, right].iter().flatten().any(|i| i.1.is_empty());
        if !has_untyped && (types == (true, true) || !is_sum) {
            return Err(sf(SfError::not_supported(format!(
                "{} of a value of the type INTERVAL",
                expr.op
            ))));
        }
        let mismatch = || -> Result<DataFusionError> {
            let types = [shown(&expr.left, schema)?, shown(&expr.right, schema)?];
            Ok(invalid_arguments(&expr.op.to_string(), &types.join(", ")))
        };
        let sign = match expr.op {
            BinaryOperator::Plus => 1,
            BinaryOperator::Minus => -1,
            _ => return Err(mismatch()?),
        };
        let (value, (text, unit)) = match (left, right) {
            (None, Some(interval)) => (expr.left.as_ref(), interval),
            // Only one with a type can come first.
            (Some(interval), None) if sign > 0 && !interval.1.is_empty() => {
                (expr.right.as_ref(), interval)
            }
            _ => return Err(mismatch()?),
        };
        let kind = date_add::kind_of(value, schema)?;
        let steps = if unit.is_empty() {
            Reader { text, at: 0 }.steps()?
        } else {
            vec![typed(text, unit)?]
        };
        if matches!(kind, None | Some(Kind::Text)) || (kind == Some(Kind::Time) && !unit.is_empty())
        {
            return Err(mismatch()?);
        }
        if date_add::sums(value)? + steps.len() > MAX_PARTS {
            return Err(too_many());
        }
        let function = expr.op.to_string();
        let mut out = value.clone();
        for (amount, part) in steps {
            let amount = if sign < 0 {
                amount.arithmetic_negate()?
            } else {
                amount
            };
            let name = part.canonical().to_ascii_uppercase();
            let call = (function.as_str(), name.as_str(), part);
            out = self.dates.add(call, &lit(amount), &out, schema)?;
        }
        Ok(PlannerResult::Planned(out))
    }
}
