//! The columns of a `VALUES` list.
//!
//! Snowflake gives a column of a list one type, which depends on all its cells
//! (recorded on 10.44 on 2026-12-25 and 2026-12-26, #300, #897): the longest
//! length or largest scale of cells of one kind, and for a string beside other
//! values their type, which the string is read as. That holds for the list of an
//! `INSERT` too, before the table's column takes the values. [`common`] is the
//! rule.
//!
//! The engine has rules of its own, reads a number beside a string as a string,
//! and fails for cells whose field metadata differ, in which snowmock keeps a
//! length or a scale. So `snowmock-sql` puts the cells of such a column into a
//! function, [`Cell`]. The first time a statement is planned, the function says
//! that every cell is a `NULL`, with which any list can be planned, and notes
//! what the cells are. Then the statement is planned again, and now the function
//! gives every cell the column's type. So whatever reads the column is planned
//! with it. [`typed`] takes the function out of the plan and converts the cells.
//!
//! The own list of an `INSERT` has its cells as text, which the engine always
//! plans; there the function, with the number [`OWN_CELL`], only hides the metadata
//! that a cast keeps. [`typed`] converts these cells below the cast to text.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use arrow::datatypes::{DataType, Field, FieldRef, TimeUnit};
use datafusion::common::tree_node::Transformed;
use datafusion::common::{DFSchema, ScalarValue, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::execution::FunctionRegistry;
use datafusion::logical_expr::expr::{Case, Cast, TryCast};
use datafusion::logical_expr::{
    ColumnarValue, Expr, ExprSchemable as _, LogicalPlan, ReturnFieldArgs, ScalarFunctionArgs,
    ScalarUDF, ScalarUDFImpl, Signature, Values, Volatility, lit,
};
use datafusion::prelude::SessionContext;
use snowmock_core::types::MAX_NUMBER_PRECISION;
use snowmock_core::{SfError, SfType};
use snowmock_sql::{LIST_CELL, OWN_CELL};

use crate::arith::Fixed;
use crate::instants::{self, Stamp, ltz_type, ntz_type};
use crate::ltz::overflow;
use crate::session_formats::SessionFormats;
use crate::stamp_cast;
use crate::typing::IsBytes as _;
use crate::widths::{self, Rule, Width};
use crate::{
    ColumnSpec, assign, cast, iff, literal, ltz, sized, timestamp_scale, timestamp_tz, variant,
};

/// The name of an `INSERT`'s source beside the columns that it leaves out.
const SOURCE: &str = "__SOURCE";

/// The types of a statement's columns, by the number of the column.
pub(crate) type Columns = HashMap<i64, Column>;

/// What the cells of a column have in common.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Column {
    /// The type that the cells become; `None` where the engine's rule does.
    to: Option<Type>,
    width: Option<Width>,
}

/// The type of a column with cells of several kinds. A time or timestamp has the
/// largest scale of the cells that are one, which the strings are cut to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Type {
    Number(Fixed),
    Float,
    Boolean,
    Date,
    Time(u8),
    Ntz(u8),
    Ltz(u8),
    Tz(u8),
}

impl Type {
    fn arrow(self) -> DataType {
        match self {
            Self::Number((p, s)) => DataType::Decimal128(p, i8::try_from(s).unwrap_or(0)),
            Self::Float => DataType::Float64,
            Self::Boolean => DataType::Boolean,
            Self::Date => DataType::Date32,
            Self::Time(_) => DataType::Time64(TimeUnit::Nanosecond),
            Self::Ntz(_) => ntz_type(),
            Self::Ltz(_) => ltz_type(),
            Self::Tz(_) => timestamp_tz::struct_type(),
        }
    }

    fn width(self) -> Option<Width> {
        match self {
            Self::Time(s) => Some(Width::Time(s)),
            Self::Ntz(s) => Some(Width::Ntz(s)),
            Self::Ltz(s) | Self::Tz(s) => Some(Width::Ltz(s)),
            Self::Number(_) | Self::Float | Self::Boolean | Self::Date => None,
        }
    }

    /// As Snowflake's errors name it.
    fn sf(self) -> SfType {
        match self {
            Self::Number((precision, scale)) => SfType::Number { precision, scale },
            Self::Float => SfType::Float,
            Self::Boolean => SfType::Boolean,
            Self::Date => SfType::Date,
            Self::Time(scale) => SfType::Time { scale },
            Self::Ntz(scale) => SfType::TimestampNtz { scale },
            Self::Ltz(scale) => SfType::TimestampLtz { scale },
            Self::Tz(scale) => SfType::TimestampTz { scale },
        }
    }
}

/// What a cell is.
#[derive(Debug, Clone, PartialEq)]
enum Kind {
    Null,
    Text(Text),
    /// Any other value of a type that the rule is known for. A number constant
    /// comes with its digits.
    Typed(Type, Option<String>),
    Bytes,
    Other,
}

/// A string, by what it counts as beside a number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Text {
    /// `NULL::VARCHAR`, which counts for nothing.
    Null,
    /// A constant that is a number.
    Number(Fixed),
    /// A constant that is a number of more than 38 digits.
    Long,
    /// Any other (recorded: `VALUES (1), ('1.5' || '05')` is a `NUMBER(18,5)`).
    Other,
}

/// A cell, as [`Cell`] notes it and [`typed`] sees it.
#[derive(Debug, Clone, PartialEq)]
struct Seen {
    /// Whether this is all that can be known of the cell: [`Cell`] sees only the
    /// type of one that isn't a constant.
    whole: bool,
    /// Whether it is a `NULL` with a type.
    null: bool,
    kind: Kind,
    width: Width,
}

impl Seen {
    fn of(own: &Expr) -> Result<Self> {
        let none = DFSchema::empty();
        let width = Width::of_expr(own, &none)?;
        let (_, field) = own.to_field(&none)?;
        let own = widths::untagged(own);
        let constant = match own {
            Expr::Literal(value, _) => Some(value),
            _ => None,
        };
        let number = match iff::branch(own, &none)? {
            iff::Branch::Number(fixed) => Some(fixed),
            _ => None,
        };
        let mut seen = Self::new(field.data_type(), constant, number, width);
        seen.whole = true;
        seen.null = is_null(own);
        match &mut seen.kind {
            Kind::Typed(Type::Number(_), digits) if digits.is_none() => *digits = digits_of(own),
            Kind::Text(text) if seen.null => *text = Text::Null,
            _ => {}
        }
        Ok(seen)
    }

    fn new(
        ty: &DataType,
        constant: Option<&ScalarValue>,
        number: Option<Fixed>,
        width: Width,
    ) -> Self {
        // A constant's length is not in its field.
        let width = match constant.and_then(literal::length) {
            Some(n) if ty.is_string() => Width::Text(u32::try_from(n).unwrap_or(u32::MAX)),
            Some(n) if ty.is_bytes() => Width::Binary(u32::try_from(n).unwrap_or(u32::MAX)),
            _ => width,
        };
        let scale = match width {
            Width::Time(s) | Width::Ltz(s) | Width::Ntz(s) | Width::Mixed(s) => s,
            _ => 9,
        };
        let typed = |ty| Kind::Typed(ty, None);
        let kind = match ty {
            DataType::Null => Kind::Null,
            ty if ty.is_string() => Kind::Text(match constant {
                Some(
                    ScalarValue::Utf8(Some(t))
                    | ScalarValue::LargeUtf8(Some(t))
                    | ScalarValue::Utf8View(Some(t)),
                ) => match snowmock_sql::number_in_text(t) {
                    Some(number) => Text::Number(number),
                    None if snowmock_sql::is_long_number(t) => Text::Long,
                    None => Text::Other,
                },
                _ => Text::Other,
            }),
            ty if ty.is_bytes() => Kind::Bytes,
            DataType::Boolean => typed(Type::Boolean),
            DataType::Date32 => typed(Type::Date),
            DataType::Time64(_) => typed(Type::Time(scale)),
            DataType::Timestamp(_, None) => typed(Type::Ntz(scale)),
            DataType::Timestamp(_, Some(_)) => typed(Type::Ltz(scale)),
            ty if timestamp_tz::is_timestamp_tz(ty) => typed(Type::Tz(scale)),
            DataType::Float64 | DataType::Float32 => typed(Type::Float),
            ty if ty.is_integer() || matches!(ty, DataType::Decimal128(..)) => {
                let digits = constant.and_then(digits);
                let fixed = number.unwrap_or(match (ty, &digits) {
                    (DataType::Decimal128(p, s), _) => (*p, u8::try_from(*s).unwrap_or(0)),
                    (_, Some(digits)) => snowmock_sql::number_in_text(digits).unwrap_or((38, 0)),
                    _ => (38, 0),
                });
                Kind::Typed(Type::Number(fixed), digits)
            }
            _ => Kind::Other,
        };
        let whole = constant.is_some();
        Self {
            whole,
            null: false,
            kind,
            width,
        }
    }

    /// As Snowflake's errors name it.
    fn sf(&self) -> SfType {
        match (&self.kind, self.width) {
            (Kind::Typed(ty, _), _) => ty.sf(),
            (Kind::Bytes, Width::Binary(length)) => SfType::Binary { length },
            (Kind::Bytes, _) => SfType::Binary {
                length: snowmock_sql::CAST_BINARY_LENGTH,
            },
            (_, Width::Text(length)) => SfType::Varchar {
                length: length.max(1),
            },
            _ => SfType::Varchar {
                length: snowmock_sql::CAST_VARCHAR_LENGTH,
            },
        }
    }
}

/// The digits of a whole or decimal constant, without zeros at the end of its
/// places.
fn digits(constant: &ScalarValue) -> Option<String> {
    let ScalarValue::Decimal128(Some(unscaled), _, scale) = constant else {
        let whole = constant.data_type().is_integer() && !constant.is_null();
        return whole.then(|| constant.to_string());
    };
    let places = usize::try_from(*scale).ok()?;
    let digits = unscaled.unsigned_abs().to_string();
    let digits = format!("{digits:0>width$}", width = places + 1);
    let (whole, fraction) = digits.split_at(digits.len() - places);
    let fraction = fraction.trim_end_matches('0');
    let point = if fraction.is_empty() { "" } else { "." };
    let sign = if *unscaled < 0 { "-" } else { "" };
    Some(format!("{sign}{whole}{point}{fraction}"))
}

/// [`digits`] of a constant with signs and casts to a number around it:
/// `1::NUMBER(10,2)` is 1 (recorded). `None` if a cast could change it.
fn digits_of(own: &Expr) -> Option<String> {
    match own {
        Expr::Literal(value, _) if !value.data_type().is_string() => digits(value),
        Expr::Alias(a) => digits_of(&a.expr),
        Expr::ScalarFunction(f) if f.func.name() == "snowmock_plus" => digits_of(f.args.first()?),
        Expr::Negative(inner) => match digits_of(inner)? {
            digits if digits == "0" => Some(digits),
            digits => Some(match digits.strip_prefix('-') {
                Some(positive) => positive.to_string(),
                None => format!("-{digits}"),
            }),
        },
        Expr::Cast(c) => {
            let to = c.field.data_type();
            let number = to.is_integer() || matches!(to, DataType::Decimal128(..));
            digits_of(&c.expr).filter(|digits| number && !digits.contains('.'))
        }
        _ => None,
    }
}

/// Whether `own` is a `NULL` with casts around it.
fn is_null(own: &Expr) -> bool {
    match own {
        Expr::Literal(value, _) => value.is_null(),
        Expr::Alias(a) => is_null(&a.expr),
        Expr::Cast(c) => is_null(&c.expr),
        Expr::ScalarFunction(f) => {
            f.func.name() == sized::varchar_cast().name() && f.args.first().is_some_and(is_null)
        }
        _ => false,
    }
}

/// The constant date that `own` is, written alone or cast to a `DATE`, if the
/// engine has no timestamp for it.
fn far_date(own: &Expr) -> Option<String> {
    let text = match own {
        Expr::Alias(a) => return far_date(&a.expr),
        Expr::Cast(c) if *c.field.data_type() == DataType::Date32 => return far_date(&c.expr),
        Expr::Literal(value, _) => value.try_as_str().flatten()?,
        _ => return None,
    };
    let shape = |(at, b): (usize, u8)| match at {
        4 | 7 => b == b'-',
        _ => b.is_ascii_digit(),
    };
    if text.len() != 10 || !text.bytes().enumerate().all(shape) {
        return None;
    }
    let day = ScalarValue::from(text).cast_to(&DataType::Date32).ok()?;
    let day = stamp_cast::nanos(&day.to_array().ok()?, true).ok()?;
    let fails = matches!(day[..], [Some(at)] if !instants::fits(at));
    fails.then(|| text.to_string())
}

/// The type of a string beside a number, unless it is a constant number.
const TEXT_AS_NUMBER: Fixed = (18, 5);

fn external(error: SfError) -> DataFusionError {
    DataFusionError::External(Box::new(error))
}

fn failed(code: &str, state: &str, message: String) -> DataFusionError {
    external(SfError::new(code, state, message))
}

/// `100039` for a constant number that has too many digits before the point for
/// the column's type (recorded).
fn fits(cells: &[Seen], to: Type) -> Result<()> {
    let Type::Number((precision, scale)) = to else {
        return Ok(());
    };
    for cell in cells {
        // Not by its type: `1::INT` is a `NUMBER(38,0)`, and fits beside `2.5`.
        if let Kind::Typed(Type::Number(_), Some(digits)) = &cell.kind
            && let whole = digits.trim_start_matches('-').split('.').next()
            && whole.map_or(0, |w| w.trim_start_matches('0').len())
                > usize::from(precision.saturating_sub(scale))
        {
            let message = format!("Numeric value '{digits}' is out of range");
            return Err(failed("100039", "22003", message));
        }
    }
    Ok(())
}

/// `002013` for a cell that Snowflake doesn't take after the ones before it.
fn invalid(cell: &Seen) -> DataFusionError {
    failed(
        "002013",
        "22000",
        format!(
            "SQL compilation error:\nInvalid data type [{}] in VALUES clause",
            cell.sf()
        ),
    )
}

/// The type of a date or time and a later one, if they go together.
fn together(before: Type, later: Type) -> Option<Type> {
    use Type as T;
    Some(match (before, later) {
        (T::Date, T::Date) => T::Date,
        (T::Time(a), T::Time(b)) => T::Time(a.max(b)),
        (T::Date, ty @ (T::Ntz(_) | T::Ltz(_) | T::Tz(_)))
        | (ty @ (T::Ntz(_) | T::Ltz(_) | T::Tz(_)), T::Date) => ty,
        (T::Ntz(a), T::Ntz(b)) => T::Ntz(a.max(b)),
        (T::Ltz(a) | T::Ntz(a), T::Ltz(b)) | (T::Ltz(a), T::Ntz(b)) => T::Ltz(a.max(b)),
        // Not after one of the others (recorded).
        (T::Tz(a), T::Tz(b) | T::Ltz(b) | T::Ntz(b)) => T::Tz(a.max(b)),
        _ => return None,
    })
}

/// The type of a column with these cells, in the order of the rows, if it is
/// one of the types that the rule is known for. The flag is whether any cell is
/// of another kind.
///
/// # Errors
/// `002013`, `001010` and `100037` as Snowflake fails for cells that don't go
/// together (recorded 2026-12-26); it depends on their order. `SNOWMOCK-0001`
/// for a mix with a `BOOLEAN` whose rule isn't known.
fn common(cells: &[Seen]) -> Result<Option<(Type, bool)>> {
    use Type as T;
    let unsupported = |what: &str| {
        external(SfError::not_supported(format!(
            "{what} in one column of a VALUES list"
        )))
    };
    let mut column: Option<Type> = None;
    let mut mixed = false;
    // The strings as numbers.
    let mut texts: Option<Fixed> = None;
    let mut strings = false;
    let mut long = false;
    let mut bytes = false;
    let mut others = false;
    for cell in cells {
        let (ty, digits) = match &cell.kind {
            Kind::Null => continue,
            Kind::Other => return Ok(None),
            Kind::Bytes if strings || column.is_some() => return Err(invalid(cell)),
            Kind::Bytes => {
                bytes = true;
                continue;
            }
            _ if bytes => return Err(invalid(cell)),
            Kind::Text(text) => {
                strings = true;
                let number = match text {
                    Text::Null => continue,
                    Text::Number(number) => *number,
                    Text::Long => {
                        long = true;
                        continue;
                    }
                    Text::Other => TEXT_AS_NUMBER,
                };
                texts = Some(texts.map_or(number, |t| iff::common(t, number)));
                continue;
            }
            Kind::Typed(ty, digits) => (*ty, digits),
        };
        let Some(before) = column else {
            column = Some(ty);
            others |= (texts.is_some() || long) && ty == Type::Boolean;
            continue;
        };
        let now = match (before, ty) {
            (T::Number(a), T::Number(b)) => T::Number(iff::common(a, b)),
            (T::Float, T::Number(_) | T::Float) | (T::Number(_), T::Float) => T::Float,
            (T::Boolean, T::Boolean) => T::Boolean,
            (T::Boolean, T::Number(_) | T::Float) if others => {
                return Err(unsupported("a string, a BOOLEAN and a number"));
            }
            (T::Boolean, T::Number(_)) => match digits.as_deref() {
                Some("0" | "1") => T::Boolean,
                Some(digits) => {
                    return Err(external(cast::not_recognized(
                        "100037",
                        "Boolean value",
                        digits,
                    )));
                }
                // It is looked at again once the list is planned.
                None if !cell.whole || cell.null => T::Boolean,
                None => {
                    return Err(unsupported(
                        "a number that isn't a constant after a BOOLEAN",
                    ));
                }
            },
            (T::Boolean, T::Float) if !cell.whole || cell.null => T::Boolean,
            (T::Boolean, T::Float) => {
                return Err(unsupported("a FLOAT after a BOOLEAN"));
            }
            (time @ T::Time(_), other @ (T::Ntz(_) | T::Ltz(_) | T::Tz(_)))
            | (other @ (T::Ntz(_) | T::Ltz(_) | T::Tz(_)), time @ T::Time(_)) => {
                return Err(failed(
                    "001010",
                    "42846",
                    format!(
                        "SQL compilation error:\nincompatible types: [{}] and [{}]",
                        time.sf(),
                        other.sf()
                    ),
                ));
            }
            _ => together(before, ty).ok_or_else(|| invalid(cell))?,
        };
        mixed |= std::mem::discriminant(&before) != std::mem::discriminant(&ty);
        column = Some(now);
    }
    if long && matches!(column, Some(T::Number(_))) {
        // Snowflake fails for one with 50 digits, as it has no such type.
        return Err(unsupported(
            "a number of more than 38 digits, written as a string beside a number,",
        ));
    }
    Ok(column.map(|ty| match (ty, texts) {
        (T::Number(a), Some(b)) => (T::Number(iff::common(a, b)), true),
        (ty, _) => (ty, mixed || strings),
    }))
}

/// The functions that a cell is converted with.
struct Convert {
    to_ltz: Arc<ScalarUDF>,
    to_tz: Arc<ScalarUDF>,
    timestamp_scale: Arc<ScalarUDF>,
    time_scale: Arc<ScalarUDF>,
}

impl Convert {
    fn new(ctx: &SessionContext) -> Result<Self> {
        Ok(Self {
            to_ltz: ctx.udf("snowmock_to_ltz")?,
            to_tz: ctx.udf(timestamp_tz::NAME)?,
            timestamp_scale: ctx.udf(timestamp_scale::NAME)?,
            time_scale: ctx.udf("snowmock_time_scale")?,
        })
    }

    /// The cell `own` as a value of `to`.
    ///
    /// # Errors
    /// `SNOWMOCK-0001` for a constant date that is no timestamp in the engine.
    fn cell(&self, own: Expr, seen: &Seen, to: Type) -> Result<Expr> {
        let plain = |own| Expr::Cast(Cast::new(Box::new(own), to.arrow()));
        let places = |s: u8| lit(i64::from(s));
        let from = match &seen.kind {
            Kind::Typed(ty, _) => Some(*ty),
            // A string.
            _ => None,
        };
        let stamp = matches!(to, Type::Ntz(_) | Type::Ltz(_) | Type::Tz(_));
        if stamp && matches!(from, None | Some(Type::Date)) && far_date(&own).is_some() {
            return Err(ltz::overflow());
        }
        Ok(match (from, to) {
            (Some(Type::Number(_)), Type::Boolean) => match &seen.kind {
                Kind::Typed(_, Some(digits)) => lit(digits == "1"),
                _ => plain(own),
            },
            (_, Type::Number(_) | Type::Float | Type::Date | Type::Boolean)
            | (Some(Type::Date), Type::Ntz(_)) => plain(own),
            (None, Type::Time(s)) => self.time_scale.call(vec![plain(own), places(s)]),
            (None, Type::Ntz(s)) => {
                let args = vec![plain(own), places(s), lit(false)];
                self.timestamp_scale.call(args)
            }
            (None, Type::Ltz(s)) => {
                let args = vec![self.to_ltz.call(vec![own]), places(s), lit(true)];
                self.timestamp_scale.call(args)
            }
            (None | Some(Type::Date), Type::Tz(s)) => {
                self.to_tz.call(vec![own, places(s), lit(false)])
            }
            (Some(Type::Date), Type::Ltz(_)) => self.to_ltz.call(vec![own]),
            // The clock as if it were UTC's (recorded).
            (Some(Type::Ntz(_)), Type::Ltz(_))
            | (Some(Type::Ntz(_) | Type::Ltz(_)), Type::Tz(_)) => {
                in_utc(to.arrow()).call(vec![own])
            }
            _ => own,
        })
    }
}

/// The function to register in every engine session.
pub(crate) fn function() -> ScalarUDF {
    ScalarUDF::from(Cell {
        state: Arc::default(),
        signature: Signature::any(2, Volatility::Immutable),
    })
}

/// What [`Cell`] knows of the columns, and what it has noted of their cells.
#[derive(Debug, Default)]
struct State {
    columns: Columns,
    /// In the columns' order, which is that of the errors too.
    seen: BTreeMap<i64, Vec<Seen>>,
    /// The columns of an `INSERT`'s own list whose cells are converted.
    converted: Vec<Converted>,
}

/// A column of an `INSERT`'s own list whose cells are converted to one type
/// before the table's column takes them.
#[derive(Debug)]
struct Converted {
    column: String,
    /// The type; `None` for one that the statement fails on at once.
    to: Option<Type>,
    /// The constants in it.
    constants: Vec<String>,
    /// Whether it has strings that aren't constants.
    computed: bool,
}

impl Converted {
    /// Whether an error with this code can come from here.
    fn fails(&self, code: &str) -> bool {
        let codes: &[&str] = match self.to {
            None => return true,
            Some(Type::Number(_) | Type::Float) => &["100038", "100039"],
            Some(Type::Boolean) => &["100037"],
            Some(Type::Date) => &["100040"],
            Some(Type::Time(_)) => &["100108"],
            Some(Type::Ntz(_) | Type::Ltz(_) | Type::Tz(_)) => &["100035"],
        };
        codes.contains(&code)
    }
}

/// `error` with the column that it is about, as Snowflake reports it for a value
/// of an `INSERT`: a cell that isn't of its list's type fails before the
/// table's column has it.
pub(crate) fn named(ctx: &SessionContext, table: &str, error: SfError) -> SfError {
    let conversion = matches!(
        error.code.as_str(),
        "100035" | "100037" | "100038" | "100039" | "100040" | "100108"
    );
    if !conversion || error.message.starts_with("DML operation") {
        return error;
    }
    let quoted = error.message.split_once('\'');
    let value = quoted.and_then(|(_, rest)| rest.rsplit_once('\''));
    let Some((value, _)) = value else {
        return error;
    };
    let column = with_state(ctx, |state| {
        // The last one can be the one that failed at once.
        let last = state.converted.last().filter(|c| c.to.is_none());
        let can = || state.converted.iter().filter(|c| c.fails(&error.code));
        let holds = |c: &&Converted| c.constants.iter().any(|constant| constant == value);
        let found = last.or_else(|| can().find(holds));
        let found = found.or_else(|| can().find(|c| c.computed));
        found.map(|c| c.column.clone())
    });
    match column {
        Ok(Some(column)) => assign::failed(table, &column, error),
        _ => error,
    }
}

fn with_state<T>(ctx: &SessionContext, act: impl FnOnce(&mut State) -> T) -> Result<T> {
    let function = ctx.udf(LIST_CELL)?;
    let Some(cell) = function.inner().downcast_ref::<Cell>() else {
        return internal_err!("{LIST_CELL} is another function");
    };
    let Ok(mut state) = cell.state.lock() else {
        return internal_err!("the columns of a list are poisoned");
    };
    Ok(act(&mut state))
}

/// Has the function of the session `ctx` give cells the types of `columns`.
/// Whether it gave them others until now.
pub(crate) fn set(ctx: &SessionContext, columns: Columns) -> Result<bool> {
    with_state(ctx, |state| {
        let mut changed = false;
        for (number, column) in columns {
            changed |= state.columns.get(&number) != Some(&column);
            state.columns.insert(number, column);
        }
        changed
    })
}

/// Adds the columns that the function of the session `ctx` has met and didn't
/// know. Whether there were any: then the statement has to be planned again,
/// whatever came of it.
///
/// # Errors
/// As [`common`].
pub(crate) fn learn(ctx: &SessionContext) -> Result<bool> {
    let seen = with_state(ctx, |state| std::mem::take(&mut state.seen))?;
    let columns = seen
        .into_iter()
        .map(|(number, cells)| Ok((number, column(&cells)?)))
        .collect::<Result<Vec<_>>>()?;
    let any = !columns.is_empty();
    with_state(ctx, |state| state.columns.extend(columns))?;
    Ok(any)
}

/// The column of a queried list with these cells.
fn column(cells: &[Seen]) -> Result<Column> {
    let common = common(cells)?;
    // A cell that isn't known yet can make the type narrower than it is.
    if let Some((to, _)) = common
        && cells.iter().all(|cell| cell.whole)
    {
        fits(cells, to)?;
    }
    let to = match common {
        // The engine makes one type of numbers, but a decimal of a decimal and
        // a `FLOAT` (#934).
        Some((Type::Number(_), true)) if !has_text(cells) => None,
        Some((ty, true)) => Some(ty),
        _ => None,
    };
    let width = if let Some(ty) = to {
        ty.width()
    } else {
        let widths: Vec<Width> = cells.iter().map(|cell| cell.width).collect();
        widths::widest(&widths, Rule::Union)
            .filter(|width| !matches!(width, Width::Null | Width::Date | Width::Other))
    };
    Ok(Column { to, width })
}

fn has_text(cells: &[Seen]) -> bool {
    cells.iter().any(|cell| matches!(cell.kind, Kind::Text(_)))
}

#[derive(Debug)]
struct Cell {
    state: Arc<Mutex<State>>,
    signature: Signature,
}

impl PartialEq for Cell {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.state, &other.state)
    }
}

impl Eq for Cell {}

impl std::hash::Hash for Cell {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        LIST_CELL.hash(state);
    }
}

impl ScalarUDFImpl for Cell {
    fn name(&self) -> &'static str {
        LIST_CELL
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let number = args.scalar_arguments.get(1).copied().flatten();
        let (Some(input), Some(ScalarValue::Int64(Some(number)))) =
            (args.arg_fields.first(), number)
        else {
            return internal_err!("{LIST_CELL} takes a cell and a number");
        };
        let Ok(mut state) = self.state.lock() else {
            return internal_err!("the columns of a list are poisoned");
        };
        let ty = input.data_type();
        if *number == OWN_CELL {
            return Ok(Arc::new(Field::new(
                LIST_CELL,
                ty.clone(),
                input.is_nullable(),
            )));
        }
        if let Some(column) = state.columns.get(number) {
            let to = column.to.filter(|_| !ty.is_null());
            let ty = to.map_or_else(|| ty.clone(), Type::arrow);
            let field = Field::new(LIST_CELL, ty, input.is_nullable());
            return Ok(Arc::new(widths::field_with(&field, column.width)));
        }
        let constant = args.scalar_arguments.first().copied().flatten();
        let seen = Seen::new(ty, constant, None, Width::of_field(input));
        state.seen.entry(*number).or_default().push(seen);
        Ok(Arc::new(Field::new(LIST_CELL, DataType::Null, true)))
    }

    fn invoke_with_args(&self, _args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        internal_err!("{LIST_CELL} is taken out of the plan")
    }
}

/// `plan` without [`Cell`], with its cells as the type of their column, and the
/// columns. `inserted` are the ones that an `INSERT` writes to. If the
/// plan is the `INSERT`'s own list, whose cells are cast to text, those get
/// their column's type too, below that cast.
///
/// # Errors
/// As [`common`].
pub(crate) fn typed(
    ctx: &SessionContext,
    plan: LogicalPlan,
    inserted: &[ColumnSpec],
    formats: &SessionFormats,
) -> Result<(LogicalPlan, Columns)> {
    let mut columns = Columns::new();
    let mut converted = Vec::new();
    let own_list = !inserted.is_empty() && is_list(&plan);
    let convert = Convert::new(ctx)?;
    let plan = plan.transform_up_with_subqueries(|node| match node {
        LogicalPlan::Values(mut values) => {
            wrapped(&mut values, &convert, &mut columns)?;
            if own_list {
                converted.clear();
                as_text(&mut values, inserted, &convert, formats, &mut converted)?;
            }
            Ok(Transformed::yes(LogicalPlan::Values(values)))
        }
        node => Ok(Transformed::no(node)),
    });
    // Also for an error.
    with_state(ctx, |state| state.converted = converted)?;
    Ok((plan?.data, columns))
}

/// Whether `plan` is a `VALUES` list, perhaps with the columns of a table that
/// the statement leaves out. The service writes those beside the list, which it
/// names [`SOURCE`].
fn is_list(plan: &LogicalPlan) -> bool {
    let plan = match plan {
        LogicalPlan::Projection(p) => match p.input.as_ref() {
            LogicalPlan::SubqueryAlias(a) if a.alias.table() == SOURCE => a.input.as_ref(),
            _ => return false,
        },
        plan => plan,
    };
    matches!(plan, LogicalPlan::Values(_))
}

/// Converts the cells of `list` that are in a [`Cell`], and adds the columns.
fn wrapped(list: &mut Values, convert: &Convert, columns: &mut Columns) -> Result<()> {
    for at in 0..list.schema.fields().len() {
        let mut number = None;
        let mut cells = Vec::new();
        for cell in list.values.iter_mut().filter_map(|row| row.get_mut(at)) {
            each_wrapped(cell, &mut |cell| {
                let (own, of) = arguments(cell)?;
                if of == OWN_CELL {
                    *cell = own.clone();
                    return Ok(());
                }
                number = Some(of);
                cells.push(Seen::of(own)?);
                Ok(())
            })?;
        }
        let Some(number) = number else {
            continue;
        };
        let column = column(&cells)?;
        let mut cells = cells.into_iter();
        for cell in list.values.iter_mut().filter_map(|row| row.get_mut(at)) {
            each_wrapped(cell, &mut |cell| {
                let own = arguments(cell)?.0.clone();
                *cell = match (column.to, cells.next()) {
                    (Some(to), Some(seen)) if seen.kind != Kind::Null => {
                        convert.cell(own, &seen, to)?
                    }
                    _ => own,
                };
                Ok(())
            })?;
        }
        columns.insert(number, column);
    }
    Ok(())
}

/// The cell in a call of [`Cell`], and the number of its column.
fn arguments(call: &Expr) -> Result<(&Expr, i64)> {
    if let Expr::ScalarFunction(function) = call
        && let [own, Expr::Literal(ScalarValue::Int64(Some(number)), _)] = function.args.as_slice()
    {
        return Ok((own, *number));
    }
    internal_err!("{LIST_CELL} takes a cell and a number")
}

/// Has `act` see each call of [`Cell`] in a cell, below its casts.
fn each_wrapped(cell: &mut Expr, act: &mut impl FnMut(&mut Expr) -> Result<()>) -> Result<()> {
    match cell {
        Expr::Alias(a) => each_wrapped(&mut a.expr, act),
        Expr::Cast(c) => each_wrapped(&mut c.expr, act),
        Expr::ScalarFunction(f) if f.func.name() == LIST_CELL => act(cell),
        // A cell for a VARIANT column.
        Expr::ScalarFunction(f) => f.args.iter_mut().try_for_each(|arg| each_wrapped(arg, act)),
        _ => Ok(()),
    }
}

/// Converts the cells of an `INSERT`'s own `list`, which are cast to text for its
/// `columns`, and adds the ones it converts to `converted`.
///
/// # Errors
/// As [`common`], and [`assign::check_type`] for the type of the list's column.
fn as_text(
    list: &mut Values,
    columns: &[ColumnSpec],
    convert: &Convert,
    formats: &SessionFormats,
    converted: &mut Vec<Converted>,
) -> Result<()> {
    /// The value of a cell that is cast to text, or that a VARIANT takes.
    fn value(cell: &mut Expr) -> Option<&mut Expr> {
        match cell {
            Expr::Alias(a) => value(&mut a.expr),
            Expr::Cast(c) if c.field.data_type().is_string() => Some(c.expr.as_mut()),
            // For a VARIANT column.
            Expr::ScalarFunction(f) if f.func.name() == variant::CELL => f.args.first_mut(),
            _ => None,
        }
    }
    for (at, column) in columns.iter().enumerate() {
        let cells = list.values.iter_mut().filter_map(|row| row.get_mut(at));
        let Some(mut cells) = cells.map(value).collect::<Option<Vec<_>>>() else {
            continue;
        };
        let seen = cells.iter().map(|cell| Seen::of(cell));
        let seen = seen.collect::<Result<Vec<_>>>()?;
        // `as_text.rs` checks these, with the column's own type.
        if seen.iter().any(|cell| cell.kind == Kind::Bytes) {
            continue;
        }
        let constant = |(cell, seen): (&&mut Expr, &Seen)| match (&**cell, &seen.kind) {
            (_, Kind::Typed(_, digits)) => digits.clone(),
            (Expr::Literal(value, _), _) => Some(value.to_string()),
            _ => None,
        };
        let computed = |(cell, seen): (&&mut Expr, &Seen)| {
            matches!(seen.kind, Kind::Text(_)) && !matches!(&**cell, Expr::Literal(..))
        };
        // For the errors from here on.
        converted.push(Converted {
            column: column.name.clone(),
            to: None,
            computed: cells.iter().zip(&seen).any(computed),
            constants: cells.iter().zip(&seen).filter_map(constant).collect(),
        });
        let Some((to, mixed)) = common(&seen)? else {
            converted.pop();
            continue;
        };
        // Cells whose text the column would read as another value than the cell,
        // or not at all: a number for a BOOLEAN, a timestamp for a TIME, and a
        // FLOAT, which is rounded from its exact value.
        let through = match (to, column.ty) {
            (Type::Number(_) | Type::Float, SfType::Boolean) => Some(DataType::Boolean),
            (Type::Ntz(_), SfType::Time { .. }) => Some(Type::Time(9).arrow()),
            (Type::Float, SfType::Number { precision, scale }) => {
                Some(Type::Number((precision, scale)).arrow())
            }
            _ => None,
        };
        let scales = || {
            let scale = |cell: &Seen| match cell.kind {
                Kind::Typed(Type::Number((_, scale)), _) => Some(scale),
                _ => None,
            };
            seen.iter().filter_map(scale)
        };
        // Numbers of several scales have one in their text; a column of numbers
        // doesn't show it, but a VARIANT does.
        let mut same = mixed;
        if let Type::Number((precision, _)) = to {
            let several = scales().min() != scales().max();
            same |= several
                && (precision == MAX_NUMBER_PRECISION
                    || matches!(column.ty, SfType::Varchar { .. } | SfType::Variant));
        }
        if !same && through.is_none() {
            converted.pop();
            continue;
        }
        assign::check_type(column, to.sf()).map_err(external)?;
        fits(&seen, to)?;
        if let Some(converted) = converted.last_mut() {
            converted.to = Some(to);
        }
        for (cell, seen) in cells.iter_mut().zip(&seen) {
            if seen.kind == Kind::Null {
                continue;
            }
            let mut own = std::mem::take(*cell);
            // The engine's timestamps end in 2262, and a DATE column doesn't
            // need them, nor does the text of one without a zone.
            let day = matches!(seen.kind, Kind::Typed(Type::Date, _));
            // A format of the session could read or write another date.
            let formatted = formats.reads() || formats.writes();
            let far = far_date(&own).filter(|_| !formatted);
            if column.ty == SfType::Date && (day || far.is_some()) {
                **cell = Expr::Cast(Cast::new(Box::new(own), DataType::Date32));
                continue;
            }
            if let (Some(date), Type::Ntz(_), SfType::Varchar { .. }) = (far, to, column.ty) {
                **cell = lit(format!("{date} 00:00:00.000"));
                continue;
            }
            if same {
                own = convert.cell(own, seen, to)?;
            }
            **cell = match &through {
                Some(ty @ DataType::Decimal128(..)) => rounded(own, ty),
                Some(ty) => Expr::Cast(Cast::new(Box::new(own), ty.clone())),
                None => own,
            };
        }
    }
    Ok(())
}

/// The `FLOAT` `own` as a number of the type `ty`; as it is where it doesn't fit,
/// which the column then fails on.
fn rounded(own: Expr, ty: &DataType) -> Expr {
    let number = Expr::TryCast(TryCast::new(Box::new(own.clone()), ty.clone()));
    let text = |value| Box::new(Expr::Cast(Cast::new(Box::new(value), DataType::Utf8)));
    let fits = Box::new(number.clone().is_not_null());
    Expr::Case(Case::new(None, vec![(fits, text(number))], Some(text(own))))
}

/// A function that reads the clock of a `TIMESTAMP_NTZ`, or the instant of a
/// `TIMESTAMP_LTZ`, as a time in UTC of the type `to`.
fn in_utc(to: DataType) -> ScalarUDF {
    ScalarUDF::from(InUtc {
        to,
        signature: Signature::any(1, Volatility::Immutable),
    })
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct InUtc {
    to: DataType,
    signature: Signature,
}

impl ScalarUDFImpl for InUtc {
    fn name(&self) -> &'static str {
        "snowmock_in_utc"
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        Ok(self.to.clone())
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let [value] = args.args.as_slice() else {
            return internal_err!("{} takes one argument", self.name());
        };
        let array = value.to_array(args.number_rows)?;
        let values = instants::values(&array)?;
        let array = match Stamp::of(&self.to) {
            Some(Stamp::Tz) => {
                instants::zoned_column(values.map(|at| Ok(at.map(|at| (at, 0)))), overflow)?
            }
            Some(stamp) => instants::column(stamp == Stamp::Ltz, values.map(Ok), overflow)?,
            None => return internal_err!("{} gives no {}", self.name(), self.to),
        };
        Ok(ColumnarValue::Array(array))
    }
}
