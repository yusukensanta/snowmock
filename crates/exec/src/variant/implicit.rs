//! What Snowflake converts by itself where a `VARIANT` meets another type
//! (recorded 2026-12-25).
//!
//! - Two semi-structured values, and a `VARIANT` with a number or a boolean,
//!   compare as `VARIANT`s, by their keys ([`super::compare`]): `"12"` is not
//!   12, and nothing fails. With a string, a `VARIANT` is cast to `VARCHAR`
//!   first; with a date, time or timestamp, to that type.
//! - Arithmetic, and a function of numbers, reads a `VARIANT` as a `FLOAT`;
//!   `||`, `LIKE` and a function of strings as a `VARCHAR`; `AND` and `OR` as
//!   a `BOOLEAN`.
//! - The results of `COALESCE`, `NVL`, `IFF`, `CASE` and the like are
//!   `VARCHAR` when one of them is a string, a date or time when one of them
//!   is, and `VARIANT` otherwise.
//!
//! [`Planner`] does this while the engine plans a statement, because the
//! engine checks the types of a SELECT list before any pass over the plan
//! runs. What it can't see then is done by the pass ([`super::rewrite`]).
//!
//! The engine tells a planner nothing about the types of an aggregate's
//! arguments, and doesn't ask it about `NOT` and `IS DISTINCT FROM`. So a
//! statement that fails over a struct is planned once more, with [`Arguments`]
//! on: each argument of an aggregate is then wrapped in
//! a marker ([`Argument`]) that has the type the aggregate reads, and the pass
//! puts the cast in its place. [`second_text`] does the same for `NOT`
//! and `POSITION`, which the engine doesn't plan as functions either.

use crate::instants::is_ntz_or_ltz;
use crate::typing::TypeOf as _;
use arrow::array::AsArray;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::{Column, DFSchema, ScalarValue, TableReference};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::expr::{AggregateFunction, Case};
use datafusion::logical_expr::planner::{
    ExprPlanner, PlannerResult, RawAggregateExpr, RawBinaryExpr, RawScalarExpr, RawWindowExpr,
};
use datafusion::logical_expr::{
    BinaryExpr, Cast, ColumnarValue, Expr, Operator, ReturnFieldArgs, ScalarFunctionArgs,
    ScalarUDF, ScalarUDFImpl, Signature, Volatility,
};
use datafusion::prelude::lit;
use datafusion::sql::sqlparser::ast::BinaryOperator;

use snowmock_core::Value;

use super::compare::key_call;
use super::functions::{
    is_binary, json_type, scalar_call, sized_call, to_kind_call, to_variant_call,
};
use super::rewrite::{kind, target};
use super::{Kind, extreme};
use crate::argument_types::{holds_aggregate, unread_columns};
use crate::concat;
use crate::int_args::constant_value;
use crate::mixed_bytes;
use crate::timestamp_tz::{self, is_timestamp_tz};
use crate::widths::{self, Width};

/// Whether a `BINARY` and a semi-structured value are both among `args`.
pub(super) fn with_binary(args: &[Expr], schema: &DFSchema) -> bool {
    let binary = |e: &Expr| e.type_of(schema).is_ok_and(|t| is_binary(&t));
    args.iter().any(binary) && args.iter().any(|e| semi(e, schema).is_some())
}

/// How a function reads a `VARIANT` argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum As {
    Text,
    Float,
    /// As the text of a whole number, which a function of bits rounds.
    Fixed,
    Boolean,
    /// The value's text, marked as a `VARIANT`'s, for [`crate::percentile`].
    Ordered,
    /// As it is. It marks the side of a `DECODE`'s comparison that isn't cast.
    Kept,
}

/// The key in the metadata of a field that holds the text of a `VARIANT`.
pub(crate) const VARIANT_TEXT: &str = "snowmock.variant_text";

/// The function that gives a `VARIANT`'s text in such a field.
pub(super) const ORDERED: &str = "snowmock_variant_ordered";

impl As {
    const ALL: [Self; 6] = [
        Self::Text,
        Self::Float,
        Self::Fixed,
        Self::Boolean,
        Self::Ordered,
        Self::Kept,
    ];

    /// The function that marks an argument to be read so ([`Argument`]).
    const fn marker(self) -> &'static str {
        match self {
            Self::Text => "snowmock_text_argument",
            Self::Float => "snowmock_float_argument",
            Self::Fixed => "snowmock_fixed_argument",
            Self::Boolean => "snowmock_boolean_argument",
            Self::Ordered => "snowmock_ordered_argument",
            Self::Kept => "snowmock_kept_argument",
        }
    }

    fn data_type(self) -> DataType {
        match self {
            // [`Self::Kept`] never changes the type.
            Self::Text | Self::Fixed | Self::Ordered | Self::Kept => DataType::Utf8,
            Self::Float => DataType::Float64,
            Self::Boolean => DataType::Boolean,
        }
    }

    /// `value`, a `VARIANT`, read so.
    pub(super) fn read(self, value: Expr) -> Expr {
        match self {
            Self::Text => scalar_call(value, "VARCHAR"),
            Self::Float => cast(scalar_call(value, "REAL"), DataType::Float64),
            // 18 digits (recorded 2027-01-02, #1716).
            Self::Fixed => sized_call(value, 18, 0),
            Self::Boolean => cast(scalar_call(value, "BOOLEAN"), DataType::Boolean),
            Self::Ordered => ordered_function().call(vec![value]),
            Self::Kept => value,
        }
    }
}

fn cast(value: Expr, to: DataType) -> Expr {
    Expr::Cast(Cast::new(Box::new(value), to))
}

fn is_text(t: &DataType) -> bool {
    matches!(t, DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View)
}

fn is_temporal(t: &DataType) -> bool {
    matches!(t, DataType::Date32 | DataType::Time64(_)) || is_ntz_or_ltz(t)
}

/// Functions of strings, with the places of their arguments that are numbers.
const TEXT: &[(&str, &[usize])] = &[
    ("ascii", &[]),
    ("bit_length", &[]),
    ("btrim", &[]),
    ("character_length", &[]),
    ("char_length", &[]),
    ("charindex", &[2]),
    ("compress", &[]),
    ("concat", &[]),
    ("concat_ws", &[]),
    ("contains", &[]),
    ("editdistance", &[2]),
    ("ends_with", &[]),
    ("endswith", &[]),
    ("initcap", &[]),
    ("jarowinkler_similarity", &[]),
    ("parse_ip", &[2]),
    ("parse_url", &[1]),
    ("rtrimmed_length", &[]),
    ("unicode", &[]),
    ("left", &[1]),
    ("length", &[]),
    ("levenshtein", &[]),
    ("lower", &[]),
    ("lpad", &[1]),
    ("ltrim", &[]),
    ("md5", &[]),
    ("md5_binary", &[]),
    ("md5_number_lower64", &[]),
    ("md5_number_upper64", &[]),
    ("sha1", &[]),
    ("sha1_binary", &[]),
    ("sha2", &[1]),
    ("sha2_binary", &[1]),
    ("hex_encode", &[1]),
    ("hex_decode_string", &[]),
    ("hex_decode_binary", &[]),
    ("try_hex_decode_string", &[]),
    ("try_hex_decode_binary", &[]),
    ("base64_encode", &[1]),
    ("base64_decode_string", &[]),
    ("base64_decode_binary", &[]),
    ("try_base64_decode_string", &[]),
    ("try_base64_decode_binary", &[]),
    ("soundex", &[]),
    ("soundex_p123", &[]),
    ("insert", &[1, 2]),
    ("octet_length", &[]),
    ("position", &[2]),
    ("regexp_count", &[2]),
    ("regexp_instr", &[2, 3, 4, 6]),
    ("regexp_like", &[]),
    ("regexp_replace", &[3, 4]),
    ("regexp_substr", &[2, 3, 5]),
    ("regexp_substr_all", &[2, 3, 5]),
    ("regexp_extract_all", &[2, 3, 5]),
    ("repeat", &[1]),
    ("replace", &[]),
    ("reverse", &[]),
    ("right", &[1]),
    ("rpad", &[1]),
    ("rtrim", &[]),
    (snowmock_sql::LIKE_ESCAPE, &[]),
    (snowmock_sql::LIKE_PATTERN, &[]),
    ("split_part", &[2]),
    ("starts_with", &[]),
    ("startswith", &[]),
    ("strpos", &[]),
    ("substr", &[1, 2]),
    ("substring", &[1, 2]),
    ("translate", &[]),
    ("trim", &[]),
    ("upper", &[]),
    ("uuid_string", &[]),
];

/// Functions of whole numbers (recorded 2027-01-01, #1716).
const FIXED: &[&str] = &[
    "bit_and",
    "bit_or",
    "bit_xor",
    "bit_not",
    "bit_shiftleft",
    "bit_shiftright",
    "bitand",
    "bitor",
    "bitxor",
    "bitnot",
    "bitshiftleft",
    "bitshiftright",
    "getbit",
    "bitmap_bucket_number",
    "bitmap_bit_position",
    "bitmap_absolute_position",
];

/// Functions of numbers.
const FLOAT: &[&str] = &[
    "haversine",
    "abs",
    "acos",
    "acosh",
    "asin",
    "asinh",
    "atan",
    "atan2",
    "atanh",
    "cbrt",
    "ceil",
    "cos",
    "cosh",
    "cot",
    "degrees",
    "div0",
    "div0null",
    "exp",
    "factorial",
    "floor",
    "ln",
    "log",
    "mod",
    "power",
    "radians",
    "round",
    "sin",
    "sinh",
    "sqrt",
    "square",
    "tan",
    "tanh",
    "trunc",
    "width_bucket",
    "zeroifnull",
    "snowmock_ceil",
    "snowmock_floor",
    "snowmock_neg",
    "snowmock_plus",
];

/// How the function `name` reads its argument at `place`.
fn reads(name: &str, place: usize) -> Option<As> {
    // One argument is a number; of the other only whether it is NULL counts.
    if let "regr_valx" | "regr_valy" = name {
        return (place == usize::from(name == "regr_valx")).then_some(As::Float);
    }
    if let ("width_bucket", 3) | ("xmlget", 2) = (name, place) {
        return Some(As::Fixed);
    }
    if FLOAT.contains(&name) {
        return Some(As::Float);
    }
    if FIXED.contains(&name) {
        // The third argument is the side that the shorter of two binaries is padded on.
        return Some(if place == 2 { As::Text } else { As::Fixed });
    }
    let (_, numbers) = TEXT.iter().find(|(text, _)| *text == name)?;
    // The count of these is a `FLOAT` first (recorded 2027-01-01 for `REPEAT`, #1716).
    let float = matches!(name, "repeat" | "hex_encode" | "base64_encode");
    Some(if numbers.contains(&place) && float {
        As::Float
    } else if numbers.contains(&place) {
        As::Fixed
    } else {
        As::Text
    })
}

/// Whether the function `name` reads its argument at `place` as a text.
pub(crate) fn reads_as_text(name: &str, place: usize) -> bool {
    // `BIT_LENGTH` has no `VARIANT` rule of its own.
    // The side that `BITAND` and its like pad on reads a `VARIANT` as text, but is
    // no text to convert to.
    name == "bit_length" || !name.starts_with("bit") && reads(name, place) == Some(As::Text)
}

fn variant_text() -> HashMap<String, String> {
    HashMap::from([(VARIANT_TEXT.to_owned(), "true".to_owned())])
}

/// [`ORDERED`].
#[derive(Debug, PartialEq, Eq, Hash)]
struct Ordered {
    signature: Signature,
}

pub(super) fn ordered_function() -> ScalarUDF {
    ScalarUDF::from(Ordered {
        signature: Signature::any(1, Volatility::Immutable),
    })
}

impl ScalarUDFImpl for Ordered {
    fn name(&self) -> &'static str {
        ORDERED
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        Ok(DataType::Utf8)
    }

    fn return_field_from_args(&self, _: ReturnFieldArgs) -> Result<FieldRef> {
        let field = Field::new(ORDERED, DataType::Utf8, true);
        Ok(Arc::new(field.with_metadata(variant_text())))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let [value] = args.args.as_slice() else {
            return datafusion::common::internal_err!("{ORDERED} takes one value");
        };
        let array = value.to_array(args.number_rows)?;
        let Some(values) = array.as_struct_opt() else {
            return datafusion::common::internal_err!("{ORDERED} of {}", array.data_type());
        };
        // The text of a NULL value is NULL.
        let texts = arrow::compute::nullif(values.column(0), &arrow::compute::is_null(values)?)?;
        Ok(ColumnarValue::Array(texts))
    }
}

/// How the aggregate `name` reads its argument, when it isn't as it is.
fn aggregate_reads(name: &str) -> Option<As> {
    match name {
        "median" | "percentile_cont" => Some(As::Ordered),
        "sum"
        | "avg"
        | "stddev"
        | "stddev_pop"
        | "stddev_samp"
        | "var"
        | "var_pop"
        | "var_samp"
        | "corr"
        | "covar_pop"
        | "covar_samp"
        | "regr_slope"
        | "regr_intercept"
        | "regr_r2"
        | "regr_sxy"
        | "regr_syy"
        | "regr_sxx"
        | "regr_avgx"
        | "regr_avgy"
        | "regr_count"
        | "skew"
        | "kurtosis"
        | "approx_percentile"
        | "approx_percentile_accumulate" => Some(As::Float),
        "bitand_agg" | "bitor_agg" | "bitxor_agg" | "bitmap_construct_agg" => Some(As::Fixed),
        "string_agg" | "listagg" => Some(As::Text),
        _ => None,
    }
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

/// The kind of `expr`; `None` too when it can't be told yet.
fn semi(expr: &Expr, schema: &DFSchema) -> Option<Kind> {
    kind(expr, schema).ok().flatten()
}

/// `value`, a `VARIANT`, cast to `TIMESTAMP_TZ`.
pub(super) fn read_tz(value: Expr) -> Expr {
    // The rewrite gives the function the session's zone.
    Arc::new(timestamp_tz::function("UTC")).call(vec![
        scalar_call(value, "TIMESTAMP_TZ"),
        lit(9i64),
        lit(false),
    ])
}

/// The two sides of a comparison as the engine can compare them. `None` when
/// neither is semi-structured, or Snowflake doesn't compare them.
pub(super) fn sides(left: &Expr, right: &Expr, schema: &DFSchema) -> Result<Option<(Expr, Expr)>> {
    compared(left, right, schema, true)
}

/// [`sides`], where a `VARIANT` on the right is only cast to the left side's type
/// with `casts`.
fn compared(
    left: &Expr,
    right: &Expr,
    schema: &DFSchema,
    casts: bool,
) -> Result<Option<(Expr, Expr)>> {
    let (l, r) = (semi(left, schema), semi(right, schema));
    let keys = || Some((key_call(left.clone()), key_call(right.clone())));
    let (variant, other, mirrored) = match (l, r) {
        (None, None) => return Ok(None),
        // A `VARIANT` on the right of an `ARRAY` or an `OBJECT` is cast to it. On the
        // left, the two are compared as `VARIANT`s (recorded 2027-01-01, #1716).
        (Some(a @ (Kind::Array | Kind::Object)), Some(Kind::Variant)) if casts => {
            let read = to_kind_call(right.clone(), a);
            return Ok(Some((key_call(left.clone()), key_call(read))));
        }
        (Some(a), Some(b)) => {
            let known = a == b || a == Kind::Variant || b == Kind::Variant;
            return Ok(known.then(keys).flatten());
        }
        (Some(_), None) => (left, right, false),
        (None, Some(_)) => (right, left, true),
    };
    let to = other.type_of(schema)?;
    if to == DataType::Null {
        return Ok(keys());
    }
    if l.or(r) != Some(Kind::Variant) {
        return Ok(None);
    }
    // So is one on the right of a `BOOLEAN`.
    let read = if casts && mirrored && to == DataType::Boolean {
        As::Boolean.read(variant.clone())
    } else if is_text(&to) {
        As::Text.read(variant.clone())
    } else if let Some(name) = target(&to).filter(|_| is_temporal(&to)) {
        cast(scalar_call(variant.clone(), name), to)
    } else if is_timestamp_tz(&to) {
        // Both by their instants.
        let (read, other) = (key_call(read_tz(variant.clone())), key_call(other.clone()));
        return Ok(Some(if mirrored {
            (other, read)
        } else {
            (read, other)
        }));
    } else if is_binary(&to) {
        return Err(mixed_bytes::unlike(left, right, schema)?);
    } else if json_type(&to) {
        return Ok(keys());
    } else {
        return Ok(None);
    };
    Ok(Some(if mirrored {
        (other.clone(), read)
    } else {
        (read, other.clone())
    }))
}

/// `left op right` over a semi-structured value, for a comparison. `IS NOT DISTINCT
/// FROM` is `DECODE`'s here; the planner has `EQUAL_NULL` and the like ([`casting`]).
pub(super) fn comparison(
    left: &Expr,
    op: Operator,
    right: &Expr,
    schema: &DFSchema,
) -> Result<Option<Expr>> {
    if !is_comparison(op) {
        return Ok(None);
    }
    if op == Operator::IsNotDistinctFrom {
        decoding(left, op, right, schema)
    } else {
        casting(left, op, right, schema)
    }
}

/// A comparison that casts a `VARIANT` on the right as [`sides`] does.
fn casting(left: &Expr, op: Operator, right: &Expr, schema: &DFSchema) -> Result<Option<Expr>> {
    Ok(compared(left, right, schema, true)?
        .map(|(l, r)| Expr::BinaryExpr(BinaryExpr::new(Box::new(l), op, Box::new(r)))))
}

/// The comparison of `DECODE` and `CASE x WHEN`, which casts as `=` does but for a
/// `BOOLEAN` value without a column that may be `TRUE`: Snowflake matches only the
/// text `true` with that one, and the two are compared as `VARIANT`s here (recorded
/// 2027-01-02, #1716).
fn decoding(left: &Expr, op: Operator, right: &Expr, schema: &DFSchema) -> Result<Option<Expr>> {
    // A value that is evaluated once stands in for one of columns (`decode.rs`).
    let once = matches!(left, Expr::ScalarFunction(f) if f.func.name() == crate::decode::SUBJECT);
    let constant = !once
        && left.column_refs().is_empty()
        && left.type_of(schema)? == DataType::Boolean
        && !matches!(left, Expr::Literal(ScalarValue::Boolean(Some(false)), _));
    Ok(compared(left, right, schema, !constant)?
        .map(|(l, r)| Expr::BinaryExpr(BinaryExpr::new(Box::new(l), op, Box::new(r)))))
}

/// `value` read as `how` if it is a `VARIANT`.
pub(super) fn read_variant(value: &mut Expr, how: As, schema: &DFSchema) -> bool {
    let is_variant = semi(value, schema) == Some(Kind::Variant);
    if is_variant {
        let inner = std::mem::replace(value, lit(ScalarValue::Null));
        *value = how.read(inner);
    }
    is_variant
}

/// Whether `expr` is a written text that is a number.
fn is_constant_number(expr: &Expr) -> bool {
    let text = match expr {
        Expr::Literal(value, _) => value.try_as_str().flatten(),
        _ => None,
    };
    text.is_some_and(|text| Value::numeric_literal(text.trim()).is_some())
}

/// Beside a NULL without a type, a function of numbers doesn't read a text or a
/// `VARIANT`: `MOD('abc', NULL)` is NULL (recorded 2027-01-01, #1716). `DIV0NULL`
/// and `ZEROIFNULL` make a 0 of that NULL. An argument that holds an aggregate is read:
/// `MOD(MAX(s), NULL)` fails for the text `abc` (recorded 2027-01-02), but not with
/// `ROUND`, `TRUNC`, `CEIL` or `FLOOR`.
fn nulls_of_numbers(name: &str, args: &mut [Expr], schema: &DFSchema) {
    let is_fixed = match reads(name, 0) {
        Some(As::Float) if !matches!(name, "div0null" | "zeroifnull") => false,
        Some(As::Fixed) => true,
        _ => return,
    };
    // The mode of `ROUND` is no number.
    let numbers = args.len().min(if name == "round" { 2 } else { args.len() });
    // Beside one that is NULL a `VARIANT` isn't read, but for what holds an aggregate.
    if let ("round", [value, places, Expr::Literal(mode, _)]) = (name, &mut *args)
        && mode.is_null()
    {
        for arg in [value, places] {
            if semi(arg, schema) == Some(Kind::Variant) && !holds_aggregate(arg) {
                *arg = unread_columns(std::slice::from_ref(arg), ScalarValue::Float64(None));
            }
        }
    }
    let args = &mut args[..numbers];
    let types: Vec<Option<DataType>> = args.iter().map(|a| a.type_of(schema).ok()).collect();
    let untyped = types.contains(&Some(DataType::Null));
    // The digits of a `FLOAT` aren't looked at beside a NULL with a type either.
    let wide = |(place, ty): (usize, &Option<DataType>)| {
        ty.as_ref().is_some_and(DataType::is_floating) && reads(name, place) == Some(As::Fixed)
    };
    let is_null = |arg: &Expr| {
        !holds_aggregate(arg) && constant_value(arg).is_some_and(|value| value.is_null())
    };
    if !(untyped || types.iter().enumerate().any(wide) && args.iter().any(is_null)) {
        return;
    }
    let rounds = matches!(name, "round" | "trunc" | "snowmock_ceil" | "snowmock_floor");
    let is_read = |arg: &Expr| !rounds && holds_aggregate(arg);
    for (place, (arg, ty)) in args.iter_mut().zip(types.iter().flatten()).enumerate() {
        let is_variant = Kind::of(ty) == Some(Kind::Variant);
        let null = match is_fixed {
            // A text among bits is read by the function, which counts its digits.
            true if !is_variant && is_read(arg) => continue,
            _ if is_read(arg) && ty.is_floating() => continue,
            _ if ty.is_floating() && reads(name, place) == Some(As::Fixed) => {
                ScalarValue::Float64(None)
            }
            _ if !untyped => continue,
            _ if !is_variant && !is_text(ty) => continue,
            false => ScalarValue::Float64(None),
            // A constant number keeps its digits, which the result has.
            true if is_constant_number(arg) => continue,
            // The width of the result is that of a `NUMBER(2,0)`, and here of 18 digits.
            true if is_variant && name != "bitmap_absolute_position" => {
                ScalarValue::Decimal128(None, 2, 0)
            }
            true => ScalarValue::Utf8(None),
        };
        // What is read is read for its error alone.
        if is_read(arg) {
            let value = std::mem::replace(arg, lit(ScalarValue::Null));
            *arg = match reads(name, place) {
                Some(how) if is_variant => how.read(value),
                _ => cast(value, DataType::Float64),
            };
        }
        *arg = unread_columns(std::slice::from_ref(arg), null);
    }
}

/// Makes the operands of `+` and the like numbers where one is a `VARIANT`.
fn arithmetic(left: &mut Expr, right: &mut Expr, schema: &DFSchema) {
    // Beside a date or time it stays one, for `001044` (#540).
    let temporal = |e: &Expr| e.type_of(schema).is_ok_and(|t| is_temporal(&t));
    if temporal(left) || temporal(right) {
        return;
    }
    // Beside `NULL` a `VARIANT` isn't read, so one that is no number doesn't fail
    // (recorded 2027-01-01, #1716), but for what holds an aggregate (2027-01-02).
    let is_null = |e: &Expr| matches!(e, Expr::Literal(value, _) if value.data_type().is_null());
    let is_variant = |e: &Expr| semi(e, schema) == Some(Kind::Variant) && !holds_aggregate(e);
    if is_null(left) && is_variant(right) || is_variant(left) && is_null(right) {
        // As a string, which the arithmetic then reads beside `NULL` (`arith.rs`).
        read_variant(left, As::Text, schema);
        read_variant(right, As::Text, schema);
        return;
    }
    let of_left = read_variant(left, As::Float, schema);
    let of_right = read_variant(right, As::Float, schema);
    for (side, other) in [(left, of_right), (right, of_left)] {
        let number = |t: DataType| t.is_numeric() || t.is_null() || is_text(&t);
        if other && side.type_of(schema).is_ok_and(number) {
            let inner = std::mem::replace(side, lit(ScalarValue::Null));
            *side = cast(inner, DataType::Float64);
        }
    }
}

/// The second argument of `NULLIF` read as the type of the first, where one of them is a
/// boolean and the other a string, and `001038` for an array or object beside another
/// type (recorded 2027-01-01, #1716).
fn null_if_mixed(value: &Expr, other: &mut Expr, schema: &DFSchema) -> Result<()> {
    let (first, second) = (value.type_of(schema)?, other.type_of(schema)?);
    if first.is_null() || second.is_null() {
        return Ok(());
    }
    if Kind::of(&first) != Kind::of(&second) {
        return Err(mixed_bytes::unlike(value, other, schema)?);
    }
    let boolean = |ty: &DataType| *ty == DataType::Boolean;
    if boolean(&first) && is_text(&second) || is_text(&first) && boolean(&second) {
        let inner = std::mem::replace(other, lit(ScalarValue::Null));
        *other = cast(inner, first);
    }
    Ok(())
}

/// The place and type of the first of `results` that isn't an untyped NULL.
fn first_typed(results: &[&mut Expr], schema: &DFSchema) -> Result<Option<(usize, DataType)>> {
    for (i, result) in results.iter().enumerate() {
        let ty = result.type_of(schema)?;
        if !ty.is_null() {
            return Ok(Some((i, ty)));
        }
    }
    Ok(None)
}

fn is_container(t: &DataType) -> bool {
    matches!(Kind::of(t), Some(Kind::Array | Kind::Object))
}

/// Casts the `VARIANT`s among `results` to `kind`.
fn cast_variants(results: &mut [&mut Expr], kind: Kind, schema: &DFSchema) {
    for result in results {
        if semi(result, schema) == Some(Kind::Variant) {
            let inner = std::mem::replace(*result, lit(ScalarValue::Null));
            **result = to_kind_call(inner, kind);
        }
    }
}

/// Reads a `VARIANT` and what stands beside it as booleans where a boolean is the first
/// of `results` and the others are numbers or booleans. They are joined from the last to
/// the first, so a number before a `VARIANT` is one by then, and 1 fails as in one, but
/// not where a boolean stands between them (recorded 2027-01-02, #1716). Whether it did.
fn booleans(results: &mut [&mut Expr], schema: &DFSchema) -> Result<bool> {
    let types = results.iter().map(|e| e.type_of(schema));
    let types = types.collect::<Result<Vec<_>>>()?;
    let is_variant = |ty: &DataType| Kind::of(ty) == Some(Kind::Variant);
    let mut known = types.iter().filter(|ty| !ty.is_null());
    let first = known.next() == Some(&DataType::Boolean);
    let taken = |ty: &DataType| *ty == DataType::Boolean || ty.is_numeric() || is_variant(ty);
    if !first || !known.all(taken) || !types.iter().any(is_variant) {
        return Ok(false);
    }
    let mut before_variant = false;
    for (result, ty) in results.iter_mut().zip(&types).rev() {
        if ty.is_numeric() && before_variant {
            let inner = std::mem::replace(&mut **result, lit(ScalarValue::Null));
            **result = As::Boolean.read(to_variant_call(inner));
        } else if is_variant(ty) {
            read_variant(result, As::Boolean, schema);
            before_variant = true;
        } else if *ty == DataType::Boolean {
            before_variant = false;
        }
    }
    Ok(true)
}

/// [`one_type`] for the results of a conditional. Snowflake joins them from the
/// last to the first, as `IFNULL(a, IFNULL(b, c))`, and the first of two
/// decides where one is an `ARRAY` or an `OBJECT` (recorded 2026-12-26).
pub(super) fn conditional(results: &mut [&mut Expr], schema: &DFSchema) -> Result<()> {
    let containers = results
        .iter()
        .any(|e| matches!(semi(e, schema), Some(Kind::Array | Kind::Object)));
    if !containers {
        if booleans(results, schema)? {
            return Ok(());
        }
        return one_type(results, schema);
    }
    let Some((at, first)) = first_typed(results, schema)? else {
        return Ok(());
    };
    let (head, rest) = results.split_at_mut(at + 1);
    conditional(rest, schema)?;
    let Some((next, second)) = first_typed(rest, schema)? else {
        return Ok(());
    };
    match (Kind::of(&first), Kind::of(&second)) {
        (Some(Kind::Variant), _) | (_, Some(Kind::Variant)) if !is_container(&first) => {
            one_type(results, schema)
        }
        (Some(kind), Some(Kind::Variant)) => {
            cast_variants(rest, kind, schema);
            Ok(())
        }
        (a, b) if a != b => Err(mixed_bytes::unlike(&*head[at], &*rest[next], schema)?),
        _ => Ok(()),
    }
}

/// [`one_type`] for `GREATEST` and `LEAST`, which join their arguments from the
/// first to the last.
fn extremes(args: &mut [Expr], schema: &DFSchema) -> Result<()> {
    let mut results: Vec<&mut Expr> = args.iter_mut().collect();
    let Some((at, first)) = first_typed(&results, schema)? else {
        return Ok(());
    };
    match Kind::of(&first) {
        Some(kind @ (Kind::Array | Kind::Object)) => {
            cast_variants(&mut results, kind, schema);
            return Ok(());
        }
        Some(Kind::Variant) => {}
        None => {
            let next = results.iter().find(|e| semi(e, schema).is_some());
            if let Some(next) = next
                && semi(next, schema) != Some(Kind::Variant)
            {
                return Err(mixed_bytes::unlike(&*results[at], next, schema)?);
            }
        }
    }
    // Behind a boolean a `VARIANT` is one (recorded 2027-01-01, #1716).
    let types = results.iter().map(|e| e.type_of(schema));
    let types = types.collect::<Result<Vec<_>>>()?;
    let is_variant = |ty: &DataType| Kind::of(ty) == Some(Kind::Variant);
    let before = types.iter().take_while(|ty| !is_variant(ty));
    let (mut boolean, mut other) = (false, false);
    for ty in before {
        boolean |= *ty == DataType::Boolean;
        other |= *ty != DataType::Boolean && !ty.is_numeric() && !ty.is_null();
    }
    if boolean && !other {
        // Beside a NULL without a type none is read.
        let null = types.contains(&DataType::Null);
        for (result, ty) in results.iter_mut().zip(&types) {
            if null && is_variant(ty) {
                let args = std::slice::from_ref(&**result);
                **result = unread_columns(args, ScalarValue::Boolean(None));
            } else {
                read_variant(result, As::Boolean, schema);
            }
        }
        return Ok(());
    }
    // What stands before the string that makes all of it text is a `VARIANT`
    // by then, if one of them is.
    let mut text = None;
    for (i, result) in results.iter().enumerate() {
        if is_text(&result.type_of(schema)?) {
            text = Some(i);
            break;
        }
    }
    let variant = results
        .iter()
        .position(|e| semi(e, schema) == Some(Kind::Variant));
    if let (Some(variant), Some(text)) = (variant, text)
        && variant < text
    {
        for result in &mut results[..text] {
            let ty = result.type_of(schema)?;
            if !ty.is_null() && json_type(&ty) && Kind::of(&ty) != Some(Kind::Variant) {
                let inner = std::mem::replace(*result, lit(ScalarValue::Null));
                **result = to_variant_call(inner);
            }
        }
    }
    one_type(&mut results, schema)
}

/// Makes `results`, of which one is what the expression returns, of one type.
/// Those that Snowflake doesn't mix stay, and are refused later.
fn one_type(results: &mut [&mut Expr], schema: &DFSchema) -> Result<()> {
    let kinds: Vec<Option<Kind>> = results.iter().map(|e| semi(e, schema)).collect();
    if !kinds.contains(&Some(Kind::Variant)) {
        return Ok(());
    }
    let types = results
        .iter()
        .map(|e| e.type_of(schema))
        .collect::<Result<Vec<_>>>()?;
    // A `VARIANT` and a `BINARY` are not mixed; the first of them decides.
    let first = types
        .iter()
        .position(|t| is_binary(t) || Kind::of(t) == Some(Kind::Variant));
    let other = first.and_then(|first| {
        let binary = is_binary(&types[first]);
        let unlike =
            |t: &DataType| is_binary(t) != binary && (is_binary(t) || Kind::of(t).is_some());
        types.iter().position(unlike)
    });
    if let (Some(first), Some(other)) = (first, other) {
        return Err(mixed_bytes::unlike(results[first], results[other], schema)?);
    }
    let scalar = types
        .iter()
        .find(|t| is_text(t))
        .or_else(|| types.iter().find(|t| is_temporal(t)))
        .and_then(|t| Some((t.clone(), target(t)?)));
    let zoned = scalar.is_none() && types.iter().any(is_timestamp_tz);
    for ((result, kind), ty) in results.iter_mut().zip(kinds).zip(&types) {
        let inner = std::mem::replace(*result, lit(ScalarValue::Null));
        **result = match (&scalar, kind) {
            (Some((to, _)), Some(Kind::Variant)) if is_text(to) => As::Text.read(inner),
            (Some((to, name)), Some(Kind::Variant)) => cast(scalar_call(inner, name), to.clone()),
            (None, Some(Kind::Variant)) if zoned => read_tz(inner),
            (Some(_), _) | (None, Some(Kind::Variant)) => inner,
            (None, _) if *ty == DataType::Null || !json_type(ty) => inner,
            (None, _) => to_variant_call(inner),
        };
    }
    Ok(())
}

/// Whether `args`, of which some can be NULL, are semi-structured values of one
/// kind. `001038` for an `OBJECT` with an `ARRAY`, or either with a scalar.
fn of_one_kind(args: &[Expr], schema: &DFSchema) -> Result<bool> {
    let mut typed = Vec::new();
    for arg in args {
        let ty = arg.type_of(schema)?;
        if !ty.is_null() {
            typed.push((arg, Kind::of(&ty)));
        }
    }
    let Some((first, kind)) = typed.first().copied() else {
        return Ok(false);
    };
    let other = typed.iter().find(|(_, k)| *k != kind);
    if let Some((other, _)) = other
        && typed.iter().any(|(_, k)| k.is_some())
    {
        return Err(mixed_bytes::unlike(first, other, schema)?);
    }
    Ok(kind.is_some())
}

/// A `CASE` over semi-structured values: its results of one type, and
/// `CASE v WHEN x` as `CASE WHEN v = x`.
pub(crate) fn case(mut case: Case, schema: &DFSchema) -> Result<Case> {
    let compared = case.expr.as_deref().is_some_and(|operand| {
        semi(operand, schema).is_some()
            || case
                .when_then_expr
                .iter()
                .any(|(when, _)| semi(when, schema).is_some())
    });
    if compared && let Some(operand) = case.expr.clone() {
        let mut whens = Vec::new();
        for (when, _) in &case.when_then_expr {
            whens.push(decoding(&operand, Operator::Eq, when, schema)?);
        }
        // All of them, or the operand stays for the ones that are left.
        if whens.iter().all(Option::is_some) {
            case.expr = None;
            for ((when, _), new) in case
                .when_then_expr
                .iter_mut()
                .zip(whens.into_iter().flatten())
            {
                **when = new;
            }
        }
    }
    let mut results: Vec<&mut Expr> = case
        .when_then_expr
        .iter_mut()
        .map(|(_, then)| then.as_mut())
        .chain(case.else_expr.as_deref_mut())
        .collect();
    conditional(&mut results, schema)?;
    Ok(case)
}

/// The arguments that the one of `OBJECT_CONSTRUCT(*)` stands for: the name and
/// the value of each column, of one table for `t.*`.
#[allow(deprecated)] // the engine still makes a wildcard of the argument
fn every_column(args: &[Expr], schema: &DFSchema) -> Option<Vec<Expr>> {
    let [Expr::Wildcard { qualifier, .. }] = args else {
        return None;
    };
    let of_table = |table: Option<&TableReference>| {
        qualifier
            .as_ref()
            .is_none_or(|q| table.is_some_and(|table| q.resolved_eq(table)))
    };
    Some(
        schema
            .iter()
            .filter(|(table, field)| of_table(*table) && !snowmock_sql::is_own_column(field.name()))
            .flat_map(|(table, field)| {
                let name = snowmock_sql::column_name(field.name()).to_string();
                [lit(name), Expr::Column(Column::from((table, field)))]
            })
            .collect(),
    )
}

/// `args` with each `*` or `t.*` as the columns that it stands for.
pub(crate) fn columns_for_stars(args: Vec<Expr>, schema: &DFSchema) -> Vec<Expr> {
    args.into_iter()
        .flat_map(
            |arg| match every_column(std::slice::from_ref(&arg), schema) {
                // Without the keys that `OBJECT_CONSTRUCT` has before each.
                Some(pairs) => pairs.into_iter().skip(1).step_by(2).collect(),
                None => vec![arg],
            },
        )
        .collect()
}

/// Whether the arguments of aggregates are wrapped: a statement's second try.
#[derive(Debug, Default)]
pub(crate) struct Arguments(AtomicBool);

impl Arguments {
    pub(super) fn set(&self, on: bool) {
        self.0.store(on, Ordering::Relaxed);
    }

    fn on(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// Plans what [the module](self) describes. It comes before every other
/// planner, which then see a `VARIANT` only where it is one for Snowflake too.
#[derive(Debug)]
pub(super) struct Planner {
    pub(super) arguments: Arc<Arguments>,
}

impl Planner {
    fn wrap(&self, name: &str, args: &mut [Expr]) {
        let Some(how) = aggregate_reads(name).filter(|_| self.arguments.on()) else {
            return;
        };
        // A cast is no `VARIANT`, and the engine leaves it out of the name by
        // which it tells two aggregates apart.
        let reads = crate::stat_args::reads(name).unwrap_or([true, false]);
        for (arg, read) in args.iter_mut().zip(reads) {
            if read && !matches!(arg, Expr::Cast(_) | Expr::Literal(..)) {
                let inner = std::mem::replace(arg, lit(ScalarValue::Null));
                *arg = argument_call(inner, how);
            }
        }
    }
}

impl ExprPlanner for Planner {
    fn plan_binary_op(
        &self,
        mut expr: RawBinaryExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawBinaryExpr>> {
        use BinaryOperator as B;
        let op = match expr.op {
            B::Eq => Operator::Eq,
            B::NotEq => Operator::NotEq,
            B::Lt => Operator::Lt,
            B::LtEq => Operator::LtEq,
            B::Gt => Operator::Gt,
            B::GtEq => Operator::GtEq,
            B::Spaceship => Operator::IsNotDistinctFrom,
            B::Plus | B::Minus | B::Multiply | B::Divide | B::Modulo => {
                arithmetic(&mut expr.left, &mut expr.right, schema);
                return Ok(PlannerResult::Original(expr));
            }
            // `a || b` before `|| c` is a string. Asking for its type takes time
            // for all of a chain (#342).
            B::StringConcat if concat::is_chain(&expr.left) => {
                read_variant(&mut expr.right, As::Text, schema);
                return Ok(PlannerResult::Original(expr));
            }
            B::StringConcat => {
                let binary = |e: &Expr| e.type_of(schema).is_ok_and(|t| is_binary(&t));
                let (left, right) = (&expr.left, &expr.right);
                if (binary(left) && semi(right, schema).is_some())
                    || (binary(right) && semi(left, schema).is_some())
                {
                    let args = [left.as_ref().clone(), right.as_ref().clone()];
                    return Err(mixed_bytes::no_such_arguments("||", &args, schema)?);
                }
                read_variant(&mut expr.left, As::Text, schema);
                read_variant(&mut expr.right, As::Text, schema);
                return Ok(PlannerResult::Original(expr));
            }
            B::And | B::Or => {
                read_variant(&mut expr.left, As::Boolean, schema);
                read_variant(&mut expr.right, As::Boolean, schema);
                return Ok(PlannerResult::Original(expr));
            }
            _ => return Ok(PlannerResult::Original(expr)),
        };
        // `<=>` is `EQUAL_NULL` and `IS [NOT] DISTINCT FROM`, which always cast as `=`
        // does. `DECODE` comes here only on a second try, with its search marked.
        let decodes = matches!(&expr.right, Expr::ScalarFunction(f)
            if f.func.name() == As::Kept.marker());
        let planned = if expr.op == B::Spaceship && !decodes {
            casting(&expr.left, op, &expr.right, schema)
        } else {
            comparison(&expr.left, op, &expr.right, schema)
        };
        // A type that can't be told yet is not a `VARIANT` column's.
        Ok(match planned {
            Ok(Some(planned)) => PlannerResult::Planned(planned),
            // Snowflake's own error.
            Err(e @ DataFusionError::External(_)) => return Err(e),
            _ => PlannerResult::Original(expr),
        })
    }

    fn plan_scalar(
        &self,
        mut expr: RawScalarExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawScalarExpr>> {
        let name = expr.func.name().to_string();
        match (name.as_str(), expr.args.as_mut_slice()) {
            ("object_construct" | "object_construct_keep_null", args) => {
                if let Some(all) = every_column(args, schema) {
                    expr.args = all;
                }
            }
            ("hash", _) => {
                expr.args = columns_for_stars(std::mem::take(&mut expr.args), schema);
            }
            (crate::branches::CASE, [arg, ..]) => {
                if let Expr::Case(c) = arg {
                    let with_operand = c.expr.is_some();
                    *c = case(c.clone(), schema)?;
                    // Still a `CASE x WHEN`, which is not typed from the right.
                    if with_operand && c.expr.is_none() && expr.args.len() == 1 {
                        expr.args.push(lit(false));
                    }
                }
            }
            // The engine makes a boolean of two NULLs without a type, which Snowflake
            // leaves without one, as in `COALESCE`: so it is planned as that.
            ("nvl" | "ifnull", [a, b])
                if a.type_of(schema).is_ok_and(|t| t.is_null())
                    && b.type_of(schema).is_ok_and(|t| t.is_null()) =>
            {
                expr.func = datafusion::functions::core::coalesce();
            }
            ("coalesce" | "nvl" | "ifnull", args) => {
                conditional(&mut args.iter_mut().collect::<Vec<_>>(), schema)?;
            }
            ("greatest" | "least", args) => {
                extremes(args, schema)?;
                if of_one_kind(args, schema)? {
                    let pick = extreme::pick_call(name == "greatest", args.to_vec());
                    return Ok(PlannerResult::Planned(pick));
                }
            }
            (crate::iff::NAME | "nvl2", [_, results @ ..]) => {
                conditional(&mut results.iter_mut().collect::<Vec<_>>(), schema)?;
            }
            ("nullif", [value, other]) => {
                if let Some(equal) = comparison(value, Operator::Eq, other, schema)? {
                    let kept = Expr::Case(Case::new(
                        None,
                        vec![(Box::new(equal), Box::new(lit(ScalarValue::Null)))],
                        Some(Box::new(value.clone())),
                    ));
                    // A text is as long as one can be, as the one that it is compared
                    // with (recorded 2027-01-01, #1716).
                    let is_text = is_text(&value.type_of(schema)?);
                    let width = Width::Text(snowmock_sql::CAST_VARCHAR_LENGTH);
                    return Ok(PlannerResult::Planned(if is_text {
                        widths::tag(&Arc::new(widths::tag_function()), kept, Some(width))
                    } else {
                        kept
                    }));
                }
                null_if_mixed(value, other, schema)?;
            }
            // `NULLIF(value, 0)`; the engine crate's `zero_funcs` has the other types.
            ("nullifzero", [value]) => {
                if let Some(equal) = comparison(value, Operator::Eq, &lit(0_i64), schema)? {
                    let null = Box::new(lit(ScalarValue::Null));
                    let rest = Some(Box::new(value.clone()));
                    let case = Case::new(None, vec![(Box::new(equal), null)], rest);
                    return Ok(PlannerResult::Planned(Expr::Case(case)));
                }
            }
            (name, args) => {
                if matches!(name, "concat" | "concat_ws") && with_binary(args, schema) {
                    let name = name.to_ascii_uppercase();
                    return Err(mixed_bytes::no_such_arguments(&name, args, schema)?);
                }
                nulls_of_numbers(name, args, schema);
                for (place, arg) in args.iter_mut().enumerate() {
                    if let Some(how) = reads(name, place) {
                        read_variant(arg, how, schema);
                    }
                    if name == "atan2" && arg.type_of(schema).is_ok_and(|t| is_text(&t)) {
                        let text = std::mem::replace(arg, lit(ScalarValue::Null));
                        *arg = cast(text, DataType::Float64);
                    }
                }
            }
        }
        Ok(PlannerResult::Original(expr))
    }

    fn plan_substring(&self, mut args: Vec<Expr>) -> Result<PlannerResult<Vec<Expr>>> {
        if self.arguments.on() {
            wrap_first(&mut args, As::Text);
        }
        Ok(PlannerResult::Original(args))
    }

    fn plan_aggregate(
        &self,
        mut expr: RawAggregateExpr,
    ) -> Result<PlannerResult<RawAggregateExpr>> {
        self.wrap(expr.func.name(), &mut expr.args);
        Ok(PlannerResult::Original(expr))
    }

    fn plan_window(&self, mut expr: RawWindowExpr) -> Result<PlannerResult<RawWindowExpr>> {
        let name = expr.func_def.name().to_string();
        self.wrap(&name, &mut expr.args);
        Ok(PlannerResult::Original(expr))
    }
}

fn wrap_first(args: &mut [Expr], how: As) {
    if let Some(first) = args.first_mut() {
        let inner = std::mem::replace(first, lit(ScalarValue::Null));
        *first = argument_call(inner, how);
    }
}

/// The marker of an argument, which the pass takes away again: it has the type
/// that a `VARIANT` is to be read as, and any other type unchanged.
#[derive(Debug, PartialEq, Eq, Hash)]
struct Argument {
    how: As,
    signature: Signature,
}

fn argument_function(how: As) -> ScalarUDF {
    ScalarUDF::from(Argument {
        how,
        signature: Signature::any(1, Volatility::Immutable),
    })
}

fn argument_call(value: Expr, how: As) -> Expr {
    Arc::new(argument_function(how)).call(vec![value])
}

/// The markers, which [`second_text`] calls by name.
pub(super) fn markers() -> impl Iterator<Item = ScalarUDF> {
    As::ALL.into_iter().map(argument_function)
}

/// `expr` without its marker: to ask whether a value is there doesn't read it.
pub(super) fn unmarked(expr: &Expr) -> &Expr {
    match expr {
        Expr::ScalarFunction(f) if is_marker(f.func.name()) => f.args.first().unwrap_or(expr),
        _ => expr,
    }
}

/// Whether `name` is a marker's.
pub(super) fn is_marker(name: &str) -> bool {
    As::ALL.iter().any(|how| how.marker() == name)
}

/// Whether `name` is the marker of [`As::Kept`].
pub(crate) fn is_kept(name: &str) -> bool {
    name == As::Kept.marker()
}

/// `expr` without the marker of [`As::Kept`], for what reads a side of a
/// comparison before the markers are taken out.
pub(crate) fn unkept(expr: &Expr) -> &Expr {
    match expr {
        Expr::ScalarFunction(f) if f.func.name() == As::Kept.marker() => {
            f.args.first().unwrap_or(expr)
        }
        other => other,
    }
}

/// `sql` for a second try, with the markers in it.
pub(super) fn second_text(sql: &str) -> Option<String> {
    let markers = [As::Text, As::Boolean, As::Kept].map(As::marker);
    snowmock_sql::mark_arguments(sql, markers)
}

/// What `call`, a marker, stands for.
pub(super) fn argument(
    call: &datafusion::logical_expr::expr::ScalarFunction,
    schema: &DFSchema,
) -> Option<Expr> {
    let wrapper = call.func.inner().downcast_ref::<Argument>()?;
    let mut value = call.args.first()?.clone();
    read_variant(&mut value, wrapper.how, schema);
    Some(value)
}

impl ScalarUDFImpl for Argument {
    fn name(&self) -> &'static str {
        self.how.marker()
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        datafusion::common::internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let Some(field) = args.arg_fields.first() else {
            return datafusion::common::internal_err!("{} takes one value", self.name());
        };
        let read = self.how != As::Kept && Kind::of(field.data_type()) == Some(Kind::Variant);
        Ok(if read {
            let read = Field::new(self.name(), self.how.data_type(), true);
            Arc::new(if self.how == As::Ordered {
                read.with_metadata(variant_text())
            } else {
                read
            })
        } else {
            Arc::clone(field)
        })
    }

    fn invoke_with_args(&self, _args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        datafusion::common::internal_err!("{} is left in a plan", self.name())
    }
}

/// Whether `f` is `MIN` or `MAX`.
pub(super) fn is_extreme(f: &AggregateFunction) -> bool {
    matches!(f.func.name(), "min" | "max")
}
