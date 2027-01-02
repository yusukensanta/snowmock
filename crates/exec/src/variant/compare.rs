//! Comparing, ordering and grouping semi-structured values.
//!
//! `snowmock_variant_key(x)` gives each value a string of bytes. Two values
//! are equal where Snowflake says so exactly when their bytes are, and the
//! bytes order as Snowflake orders the values, so the engine compares, sorts,
//! joins and groups by the key ([`super::rewrite`]). Snowflake's order,
//! recorded 2026-12-25:
//!
//! - By kind first: booleans, numbers, timestamps (`LTZ`, `NTZ`, `TZ`),
//!   times, dates, strings, binary, objects, arrays, JSON `null`, `UUID`s. So values of
//!   two kinds are never equal, also two timestamps of one moment.
//! - Numbers by value, whether exact or double, NaN last. A double counts as
//!   the shortest decimal number that reads back as it.
//! - Strings by code point.
//! - Arrays element by element, the shorter first where one starts the other. An
//!   `undefined` element is below every value.
//! - Objects attribute by attribute in the order they are printed in, the
//!   shorter first. Of two attributes with different names, the one whose name
//!   is *later* comes first; with the same name, the values decide.
//!
//! `snowmock_variant_count_key` is the key that `COUNT` counts, with `DISTINCT`
//! or without: JSON `null` has none.

use std::sync::Arc;

use arrow::array::{ArrayRef, BinaryBuilder};
use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::{
    ColumnarValue, Expr, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    Volatility,
};
use snowmock_core::{SfError, SfResult};

use super::functions::{convertible, values};
use super::json::{Json, Number};
use super::typed::Typed;

pub(super) const KEY: &str = "snowmock_variant_key";
pub(super) const COUNT_KEY: &str = "snowmock_variant_count_key";

/// Ends an array, an object and the digits of a number: less than whatever
/// can follow.
const END: u8 = 0;

/// The bytes of `text` and an end that orders before any more of them.
fn string_key(out: &mut Vec<u8>, text: &[u8]) {
    for b in text {
        out.push(*b);
        if *b == 0 {
            out.push(0xFF);
        }
    }
    out.extend([0, 0]);
}

/// A number as `0.digits * 10^exponent`, from digits with the point `scale`
/// places from their end.
fn number_key(out: &mut Vec<u8>, negative: bool, digits: &str, scale: i32) {
    let digits = digits.trim_start_matches('0');
    if digits.is_empty() {
        out.push(3);
        return;
    }
    let length = i32::try_from(digits.len()).unwrap_or(i32::MAX);
    let exponent = length.saturating_sub(scale);
    out.push(if negative { 2 } else { 4 });
    let start = out.len();
    // Doubles and 38 digits stay well inside this range.
    let biased = u16::try_from(exponent.saturating_add(0x4000)).unwrap_or_default();
    out.extend(biased.to_be_bytes());
    out.extend(digits.trim_end_matches('0').bytes());
    out.push(END);
    if negative {
        for b in &mut out[start..] {
            *b = !*b;
        }
    }
}

fn double_key(out: &mut Vec<u8>, v: f64) {
    if v.is_nan() {
        return out.push(6);
    }
    if v.is_infinite() {
        return out.push(if v < 0.0 { 1 } else { 5 });
    }
    let text = format!("{:e}", v.abs());
    let (mantissa, exponent) = text.split_once('e').unwrap_or((&text, "0"));
    let (whole, places) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let exponent: i32 = exponent.parse().unwrap_or_default();
    let scale = i32::try_from(places.len()).unwrap_or_default() - exponent;
    number_key(out, v < 0.0, &format!("{whole}{places}"), scale);
}

fn write(out: &mut Vec<u8>, value: &Json) {
    match value {
        Json::Bool(b) => out.extend([1, 1 + u8::from(*b)]),
        Json::Number(n) => {
            out.push(2);
            match n {
                Number::Fixed { unscaled, scale } => number_key(
                    out,
                    *unscaled < 0,
                    &unscaled.unsigned_abs().to_string(),
                    i32::from(*scale),
                ),
                Number::Double(v) => double_key(out, *v),
            }
        }
        Json::String(s) => {
            out.push(8);
            string_key(out, s.as_bytes());
        }
        Json::Typed(v) => {
            let (kind, at) = match v {
                Typed::Ltz(instant, ..) => (3, *instant),
                Typed::Ntz(wall, _) => (4, *wall),
                Typed::Tz(instant, ..) => (5, *instant),
                Typed::Time(nanos, _) => (6, i128::from(*nanos)),
                Typed::Date(days) => (7, i128::from(*days)),
                Typed::Binary(bytes) => {
                    out.push(9);
                    return string_key(out, bytes);
                }
                // After JSON `null` and a missing element (recorded 2026-12-31).
                Typed::Uuid(bytes) => {
                    out.push(14);
                    return out.extend(bytes);
                }
            };
            out.push(kind);
            // The sign bit turned over orders the bytes like the numbers.
            out.extend((at ^ i128::MIN).to_be_bytes());
        }
        Json::Object(pairs) => {
            out.push(10);
            for (name, value) in pairs {
                out.push(1);
                let start = out.len();
                string_key(out, name.as_bytes());
                // A later name comes first.
                for b in &mut out[start..] {
                    *b = !*b;
                }
                write(out, value);
            }
            out.push(END);
        }
        Json::Array(items) => {
            out.push(11);
            for item in items {
                match item {
                    // Below every value in an array, and above its end (recorded
                    // 2027-01-02, #1808).
                    Json::Undefined => out.extend([1, 0]),
                    item => write(out, item),
                }
            }
            out.push(END);
        }
        Json::Null => out.push(12),
        Json::Undefined => out.push(13),
    }
}

/// The key of `value`.
pub(super) fn key(value: &Json) -> Vec<u8> {
    let mut out = Vec::new();
    write(&mut out, value);
    out
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Function {
    /// Whether JSON `null` has no key.
    count: bool,
    signature: Signature,
}

fn function(count: bool) -> ScalarUDF {
    ScalarUDF::from(Function {
        count,
        signature: Signature::any(1, Volatility::Immutable),
    })
}

/// The functions to register in every engine session.
pub(super) fn functions() -> [ScalarUDF; 2] {
    [function(false), function(true)]
}

/// The key of a value of any type that a `VARIANT` can hold.
pub(super) fn key_call(value: Expr) -> Expr {
    Arc::new(function(false)).call(vec![value])
}

/// The key that `COUNT` counts.
pub(super) fn count_key_call(value: Expr) -> Expr {
    Arc::new(function(true)).call(vec![value])
}

/// The key of each value of a column.
pub(super) fn keys(column: &ArrayRef) -> SfResult<ArrayRef> {
    keys_of(column, false)
}

fn keys_of(column: &ArrayRef, count: bool) -> SfResult<ArrayRef> {
    let mut out = BinaryBuilder::new();
    for value in &values(column)? {
        let value = value
            .as_ref()
            .filter(|v| !count || !matches!(v, Json::Null));
        out.append_option(value.map(key));
    }
    Ok(Arc::new(out.finish()))
}

impl ScalarUDFImpl for Function {
    fn name(&self) -> &'static str {
        if self.count { COUNT_KEY } else { KEY }
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        Ok(DataType::Binary)
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        if let Some(field) = args.arg_fields.first()
            && !convertible(field.data_type())
        {
            return Err(DataFusionError::External(Box::new(SfError::not_supported(
                format!(
                    "comparing a VARIANT, OBJECT or ARRAY with a value of the engine type {}",
                    field.data_type()
                ),
            ))));
        }
        Ok(Arc::new(Field::new(self.name(), DataType::Binary, true)))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let [value] = args.args.as_slice() else {
            return datafusion::common::internal_err!("{} takes one value", self.name());
        };
        // A constant's key is made once, and stays a constant.
        let constant = matches!(value, ColumnarValue::Scalar(_));
        let rows = if constant { 1 } else { args.number_rows };
        let out = keys_of(&value.to_array(rows)?, self.count)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        Ok(if constant {
            ColumnarValue::Scalar(datafusion::common::ScalarValue::try_from_array(&out, 0)?)
        } else {
            ColumnarValue::Array(out)
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::super::json::read;
    use super::*;

    fn of(text: &str) -> Vec<u8> {
        key(&read(text).unwrap())
    }

    /// Each list is in the order that Snowflake's `ORDER BY` gave (recorded
    /// 2026-12-25).
    #[test]
    fn keys_order_as_snowflake_orders_values() {
        for ordered in [
            &[
                "false",
                "true",
                "1.5",
                "2",
                "3",
                "1e1",
                "@l5/0",
                "@n-7",
                "@n5",
                "@z5/60",
                "@t9",
                "@d-1",
                "@d1",
                "\"10\"",
                "\"9\"",
                "\"Abc\"",
                "\"abc\"",
                "@b00FF",
                "{\"a\":0}",
                "{\"a\":1}",
                "[1,5]",
                "[2]",
                "null",
            ][..],
            &[
                "[]",
                "[undefined]",
                "[undefined,1]",
                "[false]",
                "[true]",
                "[1]",
                "[1,0]",
                "[1,1]",
                "[1,null]",
                "[2]",
                "[\"a\"]",
                "[{}]",
                "[[1]]",
                "[null]",
            ],
            &[
                "{}",
                "{b:0}",
                "{ab:0}",
                "{a:1}",
                "{a:1,c:1}",
                "{a:1,b:1}",
                "{a:2}",
                "{a:\"x\"}",
                "{a:[1]}",
                "{a:null}",
                "{B:5}",
            ],
            &[
                "\"\"",
                "\"1\"",
                "\"10\"",
                "\"B\"",
                "\"Z\"",
                "\"a\"",
                "\"a b\"",
                "\"ab\"",
                "\"b\"",
                "\"z\"",
                "\"~\"",
                "\"é\"",
                "\"日本\"",
            ],
            &[
                "-Infinity",
                "-1e300",
                "-10",
                "-1.5",
                "-1",
                "0",
                "0.00001",
                "0.5",
                "99.9",
                "100",
                "1e300",
                "Infinity",
                "NaN",
            ],
        ] {
            for pair in ordered.windows(2) {
                assert!(of(pair[0]) < of(pair[1]), "{} < {}", pair[0], pair[1]);
            }
        }
    }

    #[test]
    fn equal_values_have_one_key() {
        for (a, b) in [
            ("1", "1.0e0"),
            ("0", "-0.0e0"),
            ("0.1", "0.1e0"),
            ("0.00001", "1e-5"),
            ("100", "1e2"),
            ("-1.5", "-1.5e0"),
            ("NaN", "NaN"),
            ("@z5/60", "@z5/0"),
            ("[1,{\"a\":2}]", "[1e0,{\"a\":2e0}]"),
        ] {
            assert_eq!(of(a), of(b), "{a} {b}");
        }
        for (a, b) in [
            ("0.3", "0.30000000000000004e0"),
            ("1", "\"1\""),
            ("[1]", "1"),
            ("\"a\"", "\"a\\0\""),
        ] {
            assert_ne!(of(a), of(b), "{a} {b}");
        }
    }
}
