//! The text of a `FLOAT`, a `TIMESTAMP_NTZ` and a `TIME`.
//!
//! Snowflake writes them the same way wherever a value becomes text: in a cast,
//! in `||`, and as the argument of a function that takes a string. Recorded on
//! Snowflake 10.44 on 2026-12-25 (#394), with the default output formats:
//!
//! - A `TIMESTAMP_NTZ` is `2026-01-01 10:00:00.123`: always three fraction
//!   digits, the others cut off and not rounded.
//! - A `TIME` is `10:11:12`, without its fraction.
//! - A `FLOAT` is written as C's `%g` writes it, with 9 digits after the point
//!   but 10 to 15 significant digits in all: `0.3333333333`, `3.333333333`,
//!   `12345.678901235`, `123456789012.346`. The zeros at the end are left out,
//!   and there is an exponent of at least two digits below `1e-04` and from
//!   `1e+15`.
//!
//! These are the texts that a driver's session and a task get. A session of
//! Snowflake's SQL API writes a `FLOAT` with 17 digits.
//!
//! The engine's own casts write other text. Some casts are written and the
//! engine implies the others, so [`Rule`] replaces them after the engine has
//! added its own and before it computes constants. A function also keeps the
//! engine from reading `ts::VARCHAR = '...'` as a comparison of timestamps,
//! which is a different condition: two timestamps can have the same text.
//!
//! An `INSERT ... VALUES` passes each cell to its column as text. There
//! [`exact_cells`] keeps the digits that this text leaves out, and writes bytes
//! as hexadecimal.

use crate::typing::{IsBytes as _, TypeOf as _};
use std::fmt::Write;
use std::sync::Arc;

use arrow::array::{Array, ArrayRef, AsArray, StringArray, StringBuilder};
use arrow::compute::cast;
use arrow::datatypes::{
    DataType, Date32Type, Field, FieldRef, Float64Type, Time64NanosecondType, TimeUnit,
};
use datafusion::common::config::ConfigOptions;
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{DFSchema, ScalarValue, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::expr::{Cast, ScalarFunction, TryCast};
use datafusion::logical_expr::{
    ColumnarValue, Expr, LogicalPlan, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF,
    ScalarUDFImpl, Signature, Volatility, lit,
};
use datafusion::optimizer::AnalyzerRule;
use datafusion::optimizer::analyzer::type_coercion::TypeCoercion;
use snowmock_core::{SfError, SfType};

use crate::date_trunc::civil_from_days;
use crate::format_funcs::{self, Target};
use crate::instants::{self, Stamp, is_ntz, is_temporal};
use crate::ltz::{self, input_schema, map_named};
use crate::session_formats::{OWN_TEXT, SessionFormats};
use crate::stamp_cast;
use crate::{
    ColumnSpec, StatementTime, assign, detect, number_text, plan_widths, sf_type_of, sized,
    timestamp_tz, to_boolean, variant,
};

const DAY: i128 = 86_400_000_000_000;

/// Whether the engine writes a value of this type as other text than Snowflake.
fn differs(ty: &DataType) -> bool {
    ty.is_floating() || matches!(ty, DataType::Time64(_) | DataType::Date32) || is_ntz(ty)
}

/// `array` as text. The types that this module doesn't write are cast by the
/// engine.
pub(crate) fn to_text(array: &ArrayRef) -> Result<ArrayRef> {
    let text = match array.data_type() {
        ty if ty.is_floating() => cast(array, &DataType::Float64)?
            .as_primitive::<Float64Type>()
            .iter()
            .map(|v| v.map(float))
            .collect(),
        DataType::Time64(_) => cast(array, &DataType::Time64(TimeUnit::Nanosecond))?
            .as_primitive::<Time64NanosecondType>()
            .iter()
            .map(|v| v.map(|v| time(i128::from(v))))
            .collect(),
        ty if is_ntz(ty) => {
            let values = stamp_cast::nanos(array, false)?.into_iter();
            values.map(|v| v.map(timestamp)).collect()
        }
        DataType::Date32 => {
            let days = array.as_primitive::<Date32Type>();
            // Written into one buffer: an array of dates is common.
            let mut texts = StringBuilder::with_capacity(days.len(), days.len() * 10);
            for value in days {
                if let Some(value) = value {
                    write_date(&mut texts, i64::from(value))
                        .map_err(|e| DataFusionError::External(Box::new(e)))?;
                    texts.append_value("");
                } else {
                    texts.append_null();
                }
            }
            texts.finish()
        }
        _ => return Ok(cast(array, &DataType::Utf8)?),
    };
    Ok(Arc::new(text))
}

/// The date `days` after 1970-01-01. Outside the years 0 to 9999 Snowflake
/// writes no `+` and pads no negative year (recorded, #735).
fn write_date(out: &mut impl Write, days: i64) -> std::fmt::Result {
    let (year, month, day) = civil_from_days(days);
    let width = if year < 0 { 0 } else { 4 };
    write!(out, "{year:0width$}-{month:02}-{day:02}")
}

/// The time of day `nanos` after midnight.
pub(crate) fn time(nanos: i128) -> String {
    let seconds = nanos / 1_000_000_000;
    format!(
        "{:02}:{:02}:{:02}",
        seconds / 3_600,
        seconds / 60 % 60,
        seconds % 60
    )
}

/// The wall clock `nanos` after 1970.
pub(crate) fn timestamp(nanos: i128) -> String {
    let days = i64::try_from(nanos.div_euclid(DAY)).unwrap_or(0);
    let in_day = nanos.rem_euclid(DAY);
    let millis = in_day / 1_000_000 % 1_000;
    let mut text = String::new();
    // Writing into a `String` can't fail.
    let _ = write_date(&mut text, days);
    let _ = write!(text, " {}.{millis:03}", time(in_day));
    text
}

/// [`timestamp`] with each digit of the second that isn't 0, in threes, as the engine
/// writes its own timestamps.
pub(crate) fn exact_timestamp(nanos: i128) -> String {
    let in_day = nanos.rem_euclid(DAY);
    let mut text = String::new();
    let _ = write_date(&mut text, i64::try_from(nanos.div_euclid(DAY)).unwrap_or(0));
    let _ = write!(text, "T{}", time(in_day));
    match in_day % 1_000_000_000 {
        0 => {}
        rest if rest % 1_000_000 == 0 => _ = write!(text, ".{:03}", rest / 1_000_000),
        rest if rest % 1_000 == 0 => _ = write!(text, ".{:06}", rest / 1_000),
        rest => _ = write!(text, ".{rest:09}"),
    }
    text
}

/// `value` as C's `%g` writes it with 9 digits after the point, but 10 to 15 in
/// all.
pub(crate) fn float(value: f64) -> String {
    if !value.is_finite() {
        // `NaN`, `inf` and `-inf`.
        return value.to_string();
    }
    let exponent_of = |text: &str| -> i32 {
        let exponent = text.split_once('e').map(|(_, exponent)| exponent);
        exponent.and_then(|e| e.parse().ok()).unwrap_or_default()
    };
    let digits = (exponent_of(&format!("{value:e}")) + 10).clamp(10, 15);
    let decimals = usize::try_from(digits - 1).unwrap_or_default();
    let scientific = format!("{value:.decimals$e}");
    // Rounding can have made it one larger.
    let exponent = exponent_of(&scientific);
    let trim = |text: &str| {
        let text = if text.contains('.') {
            text.trim_end_matches('0').trim_end_matches('.')
        } else {
            text
        };
        text.to_string()
    };
    if (-4..digits).contains(&exponent) {
        let decimals = usize::try_from(digits - 1 - exponent).unwrap_or_default();
        return trim(&format!("{value:.decimals$}"));
    }
    let mantissa = scientific.split_once('e').map_or("", |(m, _)| m);
    let sign = if exponent < 0 { '-' } else { '+' };
    format!("{}e{sign}{:02}", trim(mantissa), exponent.abs())
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Text {
    /// Every digit of the value, for a cell that a column reads again, and
    /// before it [`OWN_TEXT`] if the column reads that.
    exact: bool,
    marked: bool,
    signature: Signature,
}

fn call((exact, marked): (bool, bool), value: Expr) -> Expr {
    let udf = ScalarUDF::from(Text {
        exact,
        marked,
        signature: Signature::any(1, Volatility::Immutable),
    });
    Expr::ScalarFunction(ScalarFunction::new_udf(Arc::new(udf), vec![value]))
}

impl ScalarUDFImpl for Text {
    fn name(&self) -> &str {
        if self.exact {
            "snowmock_exact_text"
        } else {
            "snowmock_text"
        }
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        Ok(DataType::Utf8)
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let Some(input) = args.arg_fields.first() else {
            return internal_err!("{} takes one argument", self.name());
        };
        // As through the engine's cast, the field's metadata stays.
        let field = Field::new(self.name(), DataType::Utf8, input.is_nullable());
        Ok(Arc::new(field.with_metadata(input.metadata().clone())))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let [value] = args.args.as_slice() else {
            return internal_err!("{} takes one argument", self.name());
        };
        let array = value.to_array(args.number_rows)?;
        let text = if self.exact {
            // A date has one text, which the engine writes otherwise.
            let text = if array.data_type() == &DataType::Date32 {
                to_text(&array)?
            } else if Stamp::of(array.data_type()) == Some(Stamp::Ltz) {
                // The text has no zone to say which instant it is.
                return internal_err!("the exact text of a TIMESTAMP_LTZ");
            } else if Stamp::of(array.data_type()) == Some(Stamp::Ntz) {
                // Each digit after the point that isn't 0, in threes, as the engine
                // writes its own.
                let texts = instants::values(&array)?.map(|at| at.map(exact_timestamp));
                Arc::new(texts.collect::<StringArray>())
            } else {
                cast(&array, &DataType::Utf8)?
            };
            if self.marked {
                let texts = text.as_string::<i32>().iter();
                Arc::new(
                    texts
                        .map(|text| text.map(|text| format!("{OWN_TEXT}{text}")))
                        .collect::<StringArray>(),
                )
            } else {
                text
            }
        } else {
            to_text(&array)?
        };
        Ok(match value {
            ColumnarValue::Scalar(_) => {
                ColumnarValue::Scalar(ScalarValue::try_from_array(&text, 0)?)
            }
            ColumnarValue::Array(_) => ColumnarValue::Array(text),
        })
    }
}

/// Replaces the engine's casts to text of the types that this module writes,
/// and the casts for which the session has a format
/// ([`crate::session_formats`]).
#[derive(Debug)]
pub(crate) struct Rule {
    time_zone: String,
    formats: SessionFormats,
}

impl Rule {
    pub(crate) fn new(time: &StatementTime) -> Self {
        Self {
            time_zone: time.time_zone.clone(),
            formats: time.formats.clone(),
        }
    }

    /// Whether the session has a format that a text is read as `to` in.
    pub(crate) fn reads_in_a_format(&self, to: &DataType) -> bool {
        Target::of(to).is_some_and(|target| self.formats.input(target).is_some())
    }

    /// `value` as text in the session's format, if it has one for its type.
    fn written(&self, value: &Expr, schema: &DFSchema) -> Result<Option<Expr>> {
        let ty = value.type_of(schema)?;
        if ty.is_bytes() && self.formats.base64() {
            return Ok(Some(sized::write_call(value.clone())));
        }
        let format = self.formats.output(&ty);
        format
            .map(|format| format_funcs::write_call(value.clone(), schema, &self.time_zone, format))
            .transpose()
    }

    /// `text` read as `to` in the session's format, if it has one for it.
    fn read(
        &self,
        text: &Expr,
        to: &DataType,
        try_: bool,
        schema: &DFSchema,
    ) -> Result<Option<Expr>> {
        let Some((target, format)) = Target::of(to).and_then(|t| Some((t, self.formats.input(t)?)))
        else {
            return Ok(None);
        };
        if !text.type_of(schema)?.is_string() {
            return Ok(None);
        }
        let read = format_funcs::read_call(text.clone(), target, try_, &self.time_zone, format);
        Ok(Some(read))
    }

    pub(crate) fn time_zone(&self) -> &str {
        &self.time_zone
    }

    /// `plan` with the text that is read as a date, time or timestamp read in
    /// the session's formats. Values become text in them only once the plan is
    /// analyzed: before, a cell of a `VALUES` list is no different from text.
    pub(crate) fn read_texts(&self, plan: LogicalPlan) -> Result<LogicalPlan> {
        if self.formats == SessionFormats::default() {
            return Ok(plan);
        }
        let read = Self {
            time_zone: self.time_zone.clone(),
            formats: self.formats.input_only(),
        };
        plan.transform_up_with_subqueries(|node| {
            let schema = input_schema(&node)?;
            map_named(node, |e| e.transform_up(|e| read.formatted(e, &schema)))
        })
        .map(|t| t.data)
    }

    /// `plan` with the values that become text written in the session's
    /// formats. `FF` needs the scale of the value, and the engine forgets the
    /// scale of a set operation when it adds its implied casts. So they are
    /// added now, and the scales given back; a branch that needs such a cast has the scale
    /// of the set operation. It comes after [`exact_cells`],
    /// which marks the cells that no format is for.
    pub(crate) fn write_texts(&self, plan: LogicalPlan) -> Result<LogicalPlan> {
        if !self.formats.writes() {
            return Ok(plan);
        }
        // `GROUPING` finds its keys by their expressions.
        let Some(marked) = ltz::keys_as_positions(plan.clone())? else {
            return Ok(plan);
        };
        let marked = plan_widths::branches_cast(marked)?;
        let coerced = TypeCoercion::new().analyze(marked, &ConfigOptions::default())?;
        let written = plan_widths::widest(coerced)?.transform_up_with_subqueries(|node| {
            let schema = input_schema(&node)?;
            map_named(node, |e| e.transform_up(|e| self.formatted(e, &schema)))
        })?;
        written
            .data
            .transform_up_with_subqueries(ltz::positions_as_keys)
            .map(|t| t.data)
    }

    /// `expr`, a cast or one of snowmock's functions for a cast, in the
    /// session's format.
    fn formatted(&self, expr: Expr, schema: &DFSchema) -> Result<Transformed<Expr>> {
        let (value, to, try_) = match &expr {
            Expr::Cast(c) => (c.expr.as_ref(), c.field.data_type().clone(), false),
            Expr::TryCast(c) => (c.expr.as_ref(), c.field.data_type().clone(), true),
            Expr::ScalarFunction(f) => {
                let Some(value) = f.args.first() else {
                    return Ok(Transformed::no(expr));
                };
                if let Some((to, try_)) = ltz::cast_of(&f.func) {
                    (value, to, try_)
                } else {
                    let mut call = f.clone();
                    let input = |target| self.formats.input(target).map(str::to_string);
                    if variant::set_format(&mut call, input, self.formats.binary_input()) {
                        return Ok(Transformed::yes(Expr::ScalarFunction(call)));
                    }
                    if self.formats.writes()
                        && variant::print_arguments(
                            &mut call,
                            schema,
                            (&self.formats, &self.time_zone),
                            |value| self.written(value, schema),
                        )?
                    {
                        return Ok(Transformed::yes(Expr::ScalarFunction(call)));
                    }
                    // Without a format it reads text in the session's.
                    if let ("to_binary" | "try_to_binary", [value], Some(encoding)) =
                        (f.func.name(), &f.args[..], self.formats.binary_input())
                        && value.type_of(schema)?.is_string()
                    {
                        call.args.push(lit(encoding.name()));
                        return Ok(Transformed::yes(Expr::ScalarFunction(call)));
                    }
                    // These go on with a value that is converted already.
                    let first = match f.func.name() {
                        "snowmock_cast_varchar" => self.written(value, schema)?,
                        "snowmock_cast_binary"
                            if value.type_of(schema)?.is_string() && !variant::reads(value) =>
                        {
                            let try_ = f.args.get(2) == Some(&lit(true));
                            let encoding = self.formats.binary_input();
                            encoding.map(|e| sized::read_call(value.clone(), e, try_))
                        }
                        timestamp_tz::NAME => {
                            let try_ = f.args.get(2) == Some(&lit(true));
                            self.read(value, &timestamp_tz::struct_type(), try_, schema)?
                        }
                        _ => None,
                    };
                    let Some(first) = first else {
                        return Ok(Transformed::no(expr));
                    };
                    let mut f = f.clone();
                    f.args[0] = first;
                    return Ok(Transformed::yes(Expr::ScalarFunction(f)));
                }
            }
            _ => return Ok(Transformed::no(expr)),
        };
        let out = if to.is_string() {
            self.written(value, schema)?
        } else {
            self.read(value, &to, try_, schema)?
        };
        let Some(out) = out else {
            return Ok(Transformed::no(expr));
        };
        Ok(Transformed::yes(if out.type_of(schema)? == to {
            out
        } else {
            Expr::Cast(Cast::new(Box::new(out), to))
        }))
    }
}

impl AnalyzerRule for Rule {
    fn analyze(&self, plan: LogicalPlan, _config: &ConfigOptions) -> Result<LogicalPlan> {
        plan.transform_up_with_subqueries(|node| {
            let schema = input_schema(&node)?;
            let node = if self.formats == SessionFormats::default() {
                Transformed::no(node)
            } else {
                map_named(node, |e| e.transform_up(|e| self.formatted(e, &schema)))?
            };
            node.transform_data(|node| map_named(node, |e| rewrite(e, &schema)))
        })
        .map(|t| t.data)
    }

    fn name(&self) -> &'static str {
        "snowmock_as_text"
    }
}

/// `plan` with `LENGTH` of bytes as their number. The engine's `LENGTH` counts
/// the characters of a string, for which it casts bytes to one.
pub(crate) fn byte_lengths(plan: LogicalPlan) -> Result<LogicalPlan> {
    plan.transform_up_with_subqueries(|node| {
        let schema = input_schema(&node)?;
        map_named(node, |e| {
            e.transform_up(|e| match e {
                Expr::ScalarFunction(mut f)
                    if f.func.name() == "character_length"
                        && let [value] = f.args.as_slice()
                        && value.type_of(&schema).is_ok_and(|t| t.is_bytes()) =>
                {
                    f.func = crate::counted_calls::octet_length();
                    Ok(Transformed::yes(Expr::ScalarFunction(f)))
                }
                e => Ok(Transformed::no(e)),
            })
        })
    })
    .map(|t| t.data)
}

/// Refuses a statement in which the engine itself casts bytes to text or text
/// to bytes, because it takes the characters for the bytes then. A cast that
/// the statement has itself is a function of [`crate::sized`] and right.
/// [`crate::mixed_bytes`] has the errors for the cases that are recorded; this
/// is for all others.
///
/// The engine implies the casts later. Of a constant it leaves nothing but the
/// new constant, so this looks at a copy of the plan where every constant of
/// bytes is inside a function: any other one in it was text before.
pub(crate) fn no_characters_as_bytes(plan: &LogicalPlan) -> Result<()> {
    let shield = Arc::new(crate::sized::binary_cast());
    let shielded = plan
        .clone()
        .transform_up_with_subqueries(|node| {
            map_named(node, |e| {
                e.transform_up(|e| match e {
                    Expr::Literal(value, _) if value.data_type().is_bytes() => {
                        let length = lit(i64::from(snowmock_sql::CAST_BINARY_LENGTH));
                        Ok(Transformed::yes(shield.call(vec![
                            lit(value),
                            length,
                            lit(false),
                        ])))
                    }
                    e => Ok(Transformed::no(e)),
                })
            })
        })?
        .data;
    // What the engine can't plan, it says itself.
    let Ok(plan) = TypeCoercion::new().analyze(shielded, &ConfigOptions::default()) else {
        return Ok(());
    };
    plan.apply_with_subqueries(|node| {
        let schema = input_schema(node)?;
        let is_list = matches!(node, LogicalPlan::Values(_));
        node.apply_expressions(|expr| {
            // A `VALUES` list has its cells as text; [`exact_cells`] sees to that.
            let mut cell = expr;
            while let Expr::Alias(alias) = cell {
                cell = &alias.expr;
            }
            let expr = match cell {
                Expr::Cast(c) if is_list && c.field.data_type().is_string() => &c.expr,
                _ => expr,
            };
            no_implied_cast(expr, &schema)?;
            Ok(TreeNodeRecursion::Continue)
        })
    })
    .map(drop)
}

/// [`no_characters_as_bytes`] for one expression.
fn no_implied_cast(expr: &Expr, schema: &DFSchema) -> Result<()> {
    let from_to = |e: &Expr| -> Result<Option<(bool, bool)>> {
        let (Expr::Cast(Cast { expr, field }) | Expr::TryCast(TryCast { expr, field })) = e else {
            return Ok(None);
        };
        let (from, to) = (expr.type_of(schema)?, field.data_type());
        Ok(Some((
            from.is_bytes() && to.is_string(),
            from.is_string() && to.is_bytes(),
        )))
    };
    expr.apply(|e| {
        let mixes = match e {
            Expr::ScalarFunction(f) if f.func.name() == crate::sized::binary_cast().name() => {
                return Ok(match f.args.first() {
                    Some(Expr::Literal(..)) => TreeNodeRecursion::Jump,
                    _ => TreeNodeRecursion::Continue,
                });
            }
            Expr::Literal(value, _) => value.data_type().is_bytes() && !value.is_null(),
            e => matches!(from_to(e)?, Some((true, _) | (_, true))),
        };
        if mixes {
            return Err(DataFusionError::External(Box::new(SfError::not_supported(
                "an expression that takes a BINARY value for a string or a string for a BINARY \
                 value (cast it with ::BINARY or ::VARCHAR)",
            ))));
        }
        Ok(TreeNodeRecursion::Continue)
    })
    .map(drop)
}

/// `expr` with its casts to text replaced.
fn rewrite(expr: Expr, schema: &DFSchema) -> Result<Transformed<Expr>> {
    expr.transform_up(|e| {
        // The engine's cast of a text to a boolean takes a part of a word too.
        let e = match e {
            Expr::Cast(c) if says_boolean(&c.expr, c.field.data_type(), schema)? => {
                return Ok(Transformed::yes(to_boolean::cast_words(*c.expr, false)?));
            }
            Expr::TryCast(c) if says_boolean(&c.expr, c.field.data_type(), schema)? => {
                return Ok(Transformed::yes(to_boolean::cast_words(*c.expr, true)?));
            }
            e => e,
        };
        // The engine's cast reads fewer texts as a number, and rounds a `FLOAT`
        // after multiplying it.
        let e = match e {
            Expr::Cast(mut c) => {
                if let Some((p, s)) = float_number(&c.expr, c.field.data_type(), schema)? {
                    let number = number_text::cast_of_float(*c.expr, p, s, false);
                    return Ok(Transformed::yes(number));
                }
                number_source(&mut c.expr, c.field.data_type(), schema)?;
                Expr::Cast(c)
            }
            Expr::TryCast(mut c) => {
                if let Some((p, s)) = float_number(&c.expr, c.field.data_type(), schema)? {
                    let number = number_text::cast_of_float(*c.expr, p, s, true);
                    return Ok(Transformed::yes(number));
                }
                number_source(&mut c.expr, c.field.data_type(), schema)?;
                Expr::TryCast(c)
            }
            e => e,
        };
        let (value, to) = match e {
            Expr::Cast(c) if is_ours(&c.expr, c.field.data_type(), schema)? => (c.expr, c.field),
            Expr::TryCast(c) if is_ours(&c.expr, c.field.data_type(), schema)? => (c.expr, c.field),
            e => return Ok(Transformed::no(e)),
        };
        let text = call((false, false), *value);
        Ok(Transformed::yes(if *to.data_type() == DataType::Utf8 {
            text
        } else {
            Expr::Cast(Cast::new(Box::new(text), to.data_type().clone()))
        }))
    })
}

/// The precision and scale of a cast of a `FLOAT` to a `NUMBER`.
fn float_number(value: &Expr, to: &DataType, schema: &DFSchema) -> Result<Option<(u8, i8)>> {
    Ok(match *to {
        DataType::Decimal128(p, s) if value.type_of(schema)?.is_floating() => Some((p, s)),
        _ => None,
    })
}

/// Makes `value`, which is cast to `to`, one that the engine's cast to a number
/// reads as Snowflake's does.
fn number_source(value: &mut Box<Expr>, to: &DataType, schema: &DFSchema) -> Result<()> {
    let float = to.is_floating();
    if !float && !matches!(to, DataType::Decimal128(..)) {
        return Ok(());
    }
    let from = value.type_of(schema)?;
    if from.is_string() {
        let text = std::mem::take(value.as_mut());
        **value = number_text::cast_of_text(text, float);
    }
    Ok(())
}

fn says_boolean(value: &Expr, to: &DataType, schema: &DFSchema) -> Result<bool> {
    Ok(*to == DataType::Boolean && value.type_of(schema)?.is_string())
}

fn is_ours(value: &Expr, to: &DataType, schema: &DFSchema) -> Result<bool> {
    Ok(to.is_string() && differs(&value.type_of(schema)?))
}

/// The type of a value, as Snowflake's errors name it: a constant has the
/// length of what it holds.
pub(crate) fn cell_type(cell: &Expr, from: &DataType) -> SfType {
    let length = |n: usize| u32::try_from(n.max(1)).unwrap_or(u32::MAX);
    match cell {
        Expr::Literal(ScalarValue::Binary(Some(b)), _) => SfType::Binary {
            length: length(b.len()),
        },
        Expr::Literal(ScalarValue::Utf8(Some(t)), _) => SfType::Varchar {
            length: length(t.chars().count()),
        },
        _ if from.is_bytes() => SfType::Binary {
            length: snowmock_sql::CAST_BINARY_LENGTH,
        },
        _ if from.is_string() => SfType::Varchar {
            length: snowmock_sql::CAST_VARCHAR_LENGTH,
        },
        _ => crate::sf_type_of(from).unwrap_or(SfType::Variant),
    }
}

/// Checks the cells that a `VALUES` list has for a `column` of bytes or of text,
/// and writes bytes as hexadecimal, which is how a `BINARY` column reads text.
/// Where the session reads text as bytes, they say that it is snowmock's own
/// text, so that its `BINARY_INPUT_FORMAT` doesn't read it. Whether there were any bytes.
fn hex_cells(
    rows: &mut [Vec<Expr>],
    index: usize,
    column: &ColumnSpec,
    formats: &SessionFormats,
    schema: &DFSchema,
) -> Result<bool> {
    // Whether the cells so far are bytes; `None` while all are NULL.
    let mut bytes = None;
    for row in rows {
        let Some(mut cell) = row.get_mut(index) else {
            continue;
        };
        // A cell that a rewrite before this one changed keeps its name.
        while let Expr::Alias(alias) = cell {
            cell = alias.expr.as_mut();
        }
        // The value itself, before the list has it as text.
        let (value, as_text) = match cell {
            Expr::Cast(c) if c.field.data_type().is_string() => (c.expr.as_mut(), true),
            cell => (cell, false),
        };
        let from = value.type_of(schema)?;
        if from.is_null() {
            continue;
        }
        if !as_text && !from.is_string() {
            // A list with its own types, whose columns are checked by name.
            return Ok(false);
        }
        let ty = cell_type(value, &from);
        // Bytes don't go together with anything else in one column.
        if *bytes.get_or_insert(from.is_bytes()) != from.is_bytes() {
            return Err(DataFusionError::External(Box::new(SfError::new(
                "002013",
                "22000",
                format!("SQL compilation error:\nInvalid data type [{ty}] in VALUES clause"),
            ))));
        }
        assign::check_type(column, ty).map_err(|e| DataFusionError::External(Box::new(e)))?;
        if from.is_bytes() {
            let bytes = std::mem::take(value);
            *value = if formats.reads_binary() {
                sized::own_call(bytes)
            } else if formats.base64() {
                // The cast below is written in the output format, and the
                // column reads hexadecimal (#1230).
                sized::hex_call(bytes)
            } else {
                let hex = vec![bytes, lit(i64::from(i32::MAX)), lit(false)];
                Arc::new(sized::varchar_cast()).call(hex)
            };
        }
    }
    Ok(bytes == Some(true))
}

/// `plan` with every digit in the cells of a `VALUES` list that `columns`, the
/// types an `INSERT` writes them to, read again. A query has no such columns.
/// It comes after [`crate::ltz::rewrite`], which writes the cells that are a
/// `TIMESTAMP_LTZ` and can change which ones are.
///
/// A number isn't a date, though its text can be read as one. So a cell with a
/// number for such a column fails here, with the types of the two.
pub(crate) fn exact_cells(
    plan: LogicalPlan,
    columns: &[ColumnSpec],
    types: &[DataType],
    formats: &SessionFormats,
) -> Result<LogicalPlan> {
    let reads = |to: &DataType| detect::reads(to) || timestamp_tz::is_timestamp_tz(to);
    if columns.is_empty() {
        return Ok(plan);
    }
    plan.transform_up(|node| {
        let LogicalPlan::Values(mut values) = node else {
            return Ok(Transformed::no(node));
        };
        let schema = DFSchema::empty();
        let mut changed = false;
        for (index, (column, to)) in columns.iter().zip(types).enumerate() {
            if to.is_bytes() || to.is_string() {
                changed |= hex_cells(&mut values.values, index, column, formats, &schema)?;
            }
        }
        for row in &mut values.values {
            for (cell, (column, to)) in row.iter_mut().zip(columns.iter().zip(types)) {
                // A cell that the rewrite before this one changed keeps its name.
                let mut cell = cell;
                while let Expr::Alias(alias) = cell {
                    cell = alias.expr.as_mut();
                }
                if let Expr::Cast(c) = cell
                    && c.field.data_type().is_string()
                    && reads(to)
                    && let from = c.expr.type_of(&schema)?
                    && from.is_numeric()
                {
                    sf_type_of(&from)
                        .and_then(|from| assign::check_type(column, from))
                        .map_err(|e| DataFusionError::External(Box::new(e)))?;
                }
                if let Expr::Cast(c) = cell
                    && !to.is_string()
                    && c.field.data_type().is_string()
                    && let from = c.expr.type_of(&schema)?
                    && differs(&from)
                {
                    let moment = is_temporal(&from) && reads(to);
                    *c.expr = call((true, moment), std::mem::take(c.expr.as_mut()));
                    changed = true;
                }
            }
        }
        Ok(Transformed::new_transformed(
            LogicalPlan::Values(values),
            changed,
        ))
    })
    .map(|t| t.data)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use snowmock_core::{Timestamp, Value};
    use snowmock_storage::PartitionStore;

    use super::*;
    use crate::Engine;

    #[test]
    fn floats_are_written_with_10_to_15_digits() {
        // Recorded on Snowflake 10.44 on 2026-12-25 in a task (#394).
        for (value, text) in [
            (0.0, "0"),
            (-0.0, "-0"),
            (1.0, "1"),
            (100.0, "100"),
            (1.5, "1.5"),
            (0.1, "0.1"),
            (2.675, "2.675"),
            (0.1 + 0.2, "0.3"),
            (123_456.789, "123456.789"),
            (1_234_567.891_234_567, "1234567.89123457"),
            (1e14, "100000000000000"),
            (999_999_999_999_999.0, "999999999999999"),
            (999_999_999_999_999.5, "1e+15"),
            (1e15, "1e+15"),
            (-1e15, "-1e+15"),
            (2.5e15, "2.5e+15"),
            (9_999_999_999_999_995.0, "1e+16"),
            (123_456_789_012_345_678.0, "1.23456789012346e+17"),
            (1e20, "1e+20"),
            (1e100, "1e+100"),
            (f64::MAX, "1.79769313486232e+308"),
            (1.0 / 3.0, "0.3333333333"),
            (-2.0 / 3.0, "-0.6666666667"),
            (10.0 / 3.0, "3.333333333"),
            (100.0 / 7.0, "14.285714286"),
            (1000.0 / 7.0, "142.857142857"),
            (10_000.0 / 7.0, "1428.571428571"),
            (100_000.0 / 7.0, "14285.714285714"),
            (1_000_000.0 / 7.0, "142857.142857143"),
            (10_000_000.0 / 7.0, "1428571.42857143"),
            (123_456_789.123_456_79, "123456789.123457"),
            (1.0 / 3e4, "3.333333333e-05"),
            (1.0 / 3e3, "0.0003333333333"),
            (0.500_000_000_1, "0.5000000001"),
            (0.999_999_999_99, "1"),
            (std::f64::consts::PI, "3.141592654"),
            (0.0001, "0.0001"),
            (0.000_099_999_999_999_999_99, "0.0001"),
            (0.00001, "1e-05"),
            (0.000_012_34, "1.234e-05"),
            (1.5e-7, "1.5e-07"),
            (1e-300, "1e-300"),
            (f64::NAN, "NaN"),
            (f64::INFINITY, "inf"),
            (f64::NEG_INFINITY, "-inf"),
        ] {
            assert_eq!(float(value), text);
        }
    }

    fn query(expr: &str) -> Value {
        let engine = Engine::new(PartitionStore::in_memory());
        let sql = format!(
            "select {expr} as r from (select arrow_cast('2026-01-01 10:00:00.12', \
             'Timestamp(Nanosecond, None)') t, date '2026-01-01' d, time '10:00:00.5' tm, \
             cast(1e20 as double) f, cast(1 as double) one)"
        );
        let result = engine.query(&sql, vec![], Timestamp::from_micros(0));
        result.unwrap_or_else(|e| panic!("{expr}: {e:?}")).rows[0][0].clone()
    }

    #[test]
    fn every_conversion_gives_the_same_text() {
        // Recorded on Snowflake 10.44 on 2026-12-25 (#394).
        for (expr, text) in [
            ("t::varchar", "2026-01-01 10:00:00.120"),
            ("try_cast(t as varchar)", "2026-01-01 10:00:00.120"),
            ("t || ''", "2026-01-01 10:00:00.120"),
            ("'x' || tm", "x10:00:00"),
            ("'x' || one", "x1"),
            (
                "concat(t, '|', d, '|', tm)",
                "2026-01-01 10:00:00.120|2026-01-01|10:00:00",
            ),
            ("concat_ws('/', t, d)", "2026-01-01 10:00:00.120/2026-01-01"),
            ("replace(t::varchar, ' ', '_')", "2026-01-01_10:00:00.120"),
            ("upper(f::varchar)", "1E+20"),
        ] {
            assert_eq!(query(expr), Value::Text(text.into()), "{expr}");
        }
        assert_eq!(
            query("t::varchar = '2026-01-01 10:00:00.12'"),
            Value::Boolean(false)
        );
        assert_eq!(
            query("t::varchar = '2026-01-01 10:00:00.120'"),
            Value::Boolean(true)
        );
    }

    #[test]
    fn timestamps_are_cut_to_milliseconds() {
        // Recorded on Snowflake 10.44 on 2026-12-25 (#394).
        assert_eq!(timestamp(-1), "1969-12-31 23:59:59.999");
        assert_eq!(timestamp(-719_162 * DAY), "0001-01-01 00:00:00.000");
        assert_eq!(timestamp(2_932_897 * DAY - 1), "9999-12-31 23:59:59.999");
        assert_eq!(time(DAY - 1), "23:59:59");
    }
}
