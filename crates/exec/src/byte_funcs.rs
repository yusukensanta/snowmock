//! `LEFT`, `RIGHT`, `REVERSE`, `LPAD`, `RPAD` and `SUBSTR` of a binary value.
//!
//! Snowflake counts bytes for a binary value and returns bytes. The engine's
//! functions know only strings, so they would take the bytes for characters.
//! [`register`] puts a function of the same name around each of them: it does
//! the work itself for bytes, and leaves everything else to the engine's.
//! Recorded on 2026-12-25 (#287,
//! `crates/service/tests/recorded/binary_functions.txt`).
//!
//! `REPEAT` takes no binary value and is here only for what follows.
//!
//! For strings, the engine's functions copy a constant once for each row and
//! panic when a batch needs more than an array holds, so they get the rows in
//! parts ([`parts`], #489).
//!
//! A pad has to be of the value's kind, and a binary value needs one;
//! [`crate::mixed_bytes`] refuses the rest. What the arguments mean beyond
//! that (a negative count, a position from the end) is
//! [`crate::int_args`]'s matter, as it is for strings.

use crate::typing::IsBytes as _;
use std::borrow::Cow;
use std::ops::Range;
use std::sync::Arc;

use arrow::array::{Array, ArrayRef, AsArray, BinaryArray, BinaryBuilder};
use arrow::datatypes::{DataType, Field, FieldRef, Int64Type};
use datafusion::common::internal_err;
use datafusion::error::{DataFusionError, Result};
use datafusion::functions::{string, unicode};
use datafusion::logical_expr::type_coercion::functions::fields_with_udf;
use datafusion::logical_expr::{
    ColumnarValue, Documentation, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    Volatility,
};
use datafusion::prelude::SessionContext;
use datafusion::scalar::ScalarValue;
use snowmock_core::SfError;

/// The most bytes that an array holds: its offsets have 32 bits.
pub(crate) const ARRAY_BYTES: usize = i32::MAX as usize;

/// How many bytes of text the engine's functions get or make at a time, apart
/// from a single row that has more.
const PART_BYTES: usize = 1 << 28;

/// Registers the functions in place of the engine's.
pub(crate) fn register(ctx: &SessionContext) {
    for (inner, does) in [
        (unicode::left(), Does::Left),
        (unicode::right(), Does::Right),
        (unicode::reverse(), Does::Reverse),
        (unicode::lpad(), Does::Pad { left: true }),
        (unicode::rpad(), Does::Pad { left: false }),
        (unicode::substr(), Does::Substr),
        (string::repeat(), Does::Repeat),
    ] {
        ctx.register_udf(wrap(inner, does));
    }
}

/// `SUBSTR`, for the planner that calls it without the registry.
pub(crate) fn substr() -> ScalarUDF {
    wrap(unicode::substr(), Does::Substr)
}

/// `LPAD`, for the planner that calls it without the registry.
pub(crate) fn lpad() -> ScalarUDF {
    wrap(unicode::lpad(), Does::Pad { left: true })
}

fn wrap(inner: Arc<ScalarUDF>, does: Does) -> ScalarUDF {
    ScalarUDF::from(ByteFunction {
        aliases: inner.aliases().to_vec(),
        inner,
        does,
        signature: Signature::user_defined(Volatility::Immutable),
    })
}

/// What a function does with bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Does {
    Left,
    Right,
    Reverse,
    Pad {
        left: bool,
    },
    Substr,
    /// Not for bytes: [`crate::mixed_bytes`] refuses them.
    Repeat,
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct ByteFunction {
    /// The engine's function, for strings.
    inner: Arc<ScalarUDF>,
    does: Does,
    aliases: Vec<String>,
    signature: Signature,
}

impl ByteFunction {
    /// The positions of the arguments that are bytes, if this is a call for
    /// bytes: none of them is anything but bytes or NULL, and the others are
    /// whole numbers, which [`crate::int_args`] makes of every number.
    fn bytes_at(&self, types: &[DataType]) -> Option<&'static [usize]> {
        let at: &[usize] = match (self.does, types.len()) {
            (Does::Reverse, 1) | (Does::Left | Does::Right, 2) | (Does::Substr, 2 | 3) => &[0],
            (Does::Pad { .. }, 3) => &[0, 2],
            _ => return None,
        };
        let is = |f: fn(&DataType) -> bool| move |i: &&usize| f(&types[**i]);
        let bytes = at.iter().filter(is(DataType::is_bytes)).count();
        let nulls = at.iter().filter(is(DataType::is_null)).count();
        let counts = (0..types.len())
            .filter(|i| !at.contains(i))
            .all(|i| types[i].is_integer() || types[i].is_null());
        (bytes > 0 && bytes + nulls == at.len() && counts).then_some(at)
    }
}

impl ScalarUDFImpl for ByteFunction {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn aliases(&self) -> &[String] {
        &self.aliases
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn coerce_types(&self, types: &[DataType]) -> Result<Vec<DataType>> {
        if let Some(at) = self.bytes_at(types) {
            return Ok((0..types.len())
                .map(|i| {
                    if at.contains(&i) {
                        DataType::Binary
                    } else {
                        DataType::Int64
                    }
                })
                .collect());
        }
        let fields: Vec<FieldRef> = types
            .iter()
            .map(|t| Arc::new(Field::new("", t.clone(), true)))
            .collect();
        Ok(fields_with_udf(&fields, self.inner.as_ref())?
            .iter()
            .map(|f| f.data_type().clone())
            .collect())
    }

    fn return_type(&self, types: &[DataType]) -> Result<DataType> {
        if self.bytes_at(types).is_some() {
            return Ok(DataType::Binary);
        }
        self.inner.return_type(types)
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let types: Vec<_> = args.args.iter().map(ColumnarValue::data_type).collect();
        if self.bytes_at(&types).is_none() {
            return self.text(args, PART_BYTES, ARRAY_BYTES);
        }
        let scalar = args
            .args
            .iter()
            .all(|a| matches!(a, ColumnarValue::Scalar(_)));
        let rows = if scalar { 1 } else { args.number_rows };
        let arrays = args
            .args
            .iter()
            .map(|a| match a {
                // Once, not for each row: a constant can be long.
                ColumnarValue::Scalar(_) => a.to_array(1),
                ColumnarValue::Array(_) => a.to_array(rows),
            })
            .collect::<Result<Vec<_>>>()?;
        let out: ArrayRef = Arc::new(self.bytes(&arrays, rows, ARRAY_BYTES)?);
        Ok(if scalar {
            ColumnarValue::Scalar(ScalarValue::try_from_array(&out, 0)?)
        } else {
            ColumnarValue::Array(out)
        })
    }

    fn documentation(&self) -> Option<&Documentation> {
        self.inner.documentation()
    }
}

impl ByteFunction {
    /// The engine's function over strings, for rows of about `part` bytes at a
    /// time. The results may have `room` bytes together.
    fn text(
        &self,
        mut args: ScalarFunctionArgs,
        part: usize,
        room: usize,
    ) -> Result<ColumnarValue> {
        if let (Does::Pad { .. }, Some(length)) = (self.does, args.args.get_mut(1)) {
            not_negative(length);
        }
        let is_scalar = |a: &ColumnarValue| matches!(a, ColumnarValue::Scalar(_));
        if args.args.iter().all(is_scalar) {
            return self.inner.invoke_with_args(args);
        }
        let constants = args.args.iter().map(constant_bytes).sum();
        let grows = matches!(self.does, Does::Pad { .. } | Does::Repeat);
        let counts = match args.args.get(1) {
            Some(count) if grows && count.data_type() == DataType::Int64 => {
                Some(count.to_array(args.number_rows)?)
            }
            _ => None,
        };
        // The strings that are repeated, unless it is a constant.
        let strings = match args.args.first() {
            Some(ColumnarValue::Array(strings)) if self.does == Does::Repeat => {
                Some(arrow::compute::cast(strings, &DataType::LargeUtf8)?)
            }
            _ => None,
        };
        let parts = parts(args.number_rows, part, |row| {
            let times = counts.as_ref().map_or(0, |counts| {
                count(counts.as_primitive::<Int64Type>().value(row))
            });
            let one = match self.does {
                Does::Repeat => strings.as_ref().map_or(constants, |s| {
                    usize::try_from(s.as_string::<i64>().value_length(row)).unwrap_or_default()
                }),
                // A character of padding has up to 4 bytes.
                _ => 4,
            };
            times.saturating_mul(one).saturating_add(constants)
        });
        if parts.len() < 2 {
            return self.inner.invoke_with_args(args);
        }
        let mut room = room;
        let mut results = Vec::with_capacity(parts.len());
        for rows in parts {
            let values = args
                .args
                .iter()
                .map(|a| match a {
                    ColumnarValue::Array(a) => {
                        ColumnarValue::Array(a.slice(rows.start, rows.len()))
                    }
                    scalar @ ColumnarValue::Scalar(_) => scalar.clone(),
                })
                .collect();
            let result = self
                .inner
                .invoke_with_args(ScalarFunctionArgs {
                    args: values,
                    arg_fields: args.arg_fields.clone(),
                    number_rows: rows.len(),
                    return_field: Arc::clone(&args.return_field),
                    config_options: Arc::clone(&args.config_options),
                })?
                .into_array(rows.len())?;
            // The other types of text hold more.
            if let Some(text) = result.as_string_opt::<i32>() {
                room = room
                    .checked_sub(text.value_data().len())
                    .ok_or_else(|| too_much("text"))?;
            }
            results.push(result);
        }
        let results: Vec<_> = results.iter().map(AsRef::as_ref).collect();
        Ok(ColumnarValue::Array(arrow::compute::concat(&results)?))
    }

    /// The results for each of `rows`, which may have `room` bytes together. An
    /// argument with one value has it for all rows.
    fn bytes(&self, args: &[ArrayRef], rows: usize, mut room: usize) -> Result<BinaryArray> {
        let mut out = BinaryBuilder::new();
        for row in 0..rows {
            let at = |i: usize| if args[i].len() == 1 { 0 } else { row };
            if (0..args.len()).any(|i| args[i].is_null(at(i))) {
                out.append_null();
                continue;
            }
            let bytes = |i: usize| args[i].as_binary::<i32>().value(at(i));
            let number = |i: usize| args[i].as_primitive::<Int64Type>().value(at(i));
            let value = bytes(0);
            let result = match self.does {
                Does::Left => Cow::from(&value[..count(number(1)).min(value.len())]),
                Does::Right => Cow::from(&value[value.len().saturating_sub(count(number(1)))..]),
                Does::Reverse => value.iter().rev().copied().collect(),
                Does::Substr => {
                    // Positions count from 1. One before that uses up some of the count.
                    let start = number(1).saturating_sub(1);
                    let end = match args.len() {
                        3 => start.saturating_add(number(2).max(0)),
                        _ => i64::MAX,
                    };
                    let (start, end) = (count(start), count(end).min(value.len()));
                    Cow::from(value.get(start..end).unwrap_or_default())
                }
                Does::Repeat => return internal_err!("REPEAT takes no bytes"),
                Does::Pad { left } => Cow::from(padded(value, count(number(1)), bytes(2), left)?),
            };
            room = room
                .checked_sub(result.len())
                .ok_or_else(|| too_much("binary values"))?;
            out.append_value(result);
        }
        Ok(out.finish())
    }
}

/// Makes a length below zero 0. The engine's `LPAD` and `RPAD` do so for a constant
/// alone, and ask for more memory than there is for one in a column.
fn not_negative(length: &mut ColumnarValue) {
    match length {
        ColumnarValue::Scalar(ScalarValue::Int64(Some(n))) => *n = (*n).max(0),
        ColumnarValue::Array(array) => {
            if let Some(numbers) = array.as_primitive_opt::<Int64Type>() {
                *array = Arc::new(numbers.unary::<_, Int64Type>(|n| n.max(0)));
            }
        }
        ColumnarValue::Scalar(_) => {}
    }
}

/// How many bytes of text the engine copies for each row, because `value` is a
/// constant.
fn constant_bytes(value: &ColumnarValue) -> usize {
    match value {
        ColumnarValue::Scalar(
            ScalarValue::Utf8(Some(t))
            | ScalarValue::LargeUtf8(Some(t))
            | ScalarValue::Utf8View(Some(t)),
        ) => t.len(),
        _ => 0,
    }
}

/// `rows` in parts of up to `part` bytes, of which a row needs `bytes`. One that
/// needs more is a part of its own.
fn parts(rows: usize, part: usize, bytes: impl Fn(usize) -> usize) -> Vec<Range<usize>> {
    let mut parts = Vec::new();
    let (mut start, mut sum) = (0, 0_usize);
    for row in 0..rows {
        let needs = bytes(row);
        if row > start && sum.saturating_add(needs) > part {
            parts.push(start..row);
            (start, sum) = (row, 0);
        }
        sum = sum.saturating_add(needs);
    }
    parts.push(start..rows);
    parts
}

pub(crate) fn too_much(what: &str) -> DataFusionError {
    DataFusionError::External(Box::new(more_than_2_gb(what)))
}

pub(crate) fn more_than_2_gb(what: &str) -> SfError {
    SfError::not_supported(format!("a batch of rows with more than 2 GB of {what}"))
}

/// `n` as a number of bytes; none for a negative one.
fn count(n: i64) -> usize {
    usize::try_from(n.max(0)).unwrap_or(usize::MAX)
}

/// `value` cut or filled up to `length` bytes. An empty pad fills nothing.
fn padded(value: &[u8], length: usize, pad: &[u8], left: bool) -> Result<Vec<u8>> {
    if u32::try_from(length).map_or(true, |n| n > snowmock_sql::CAST_BINARY_LENGTH) {
        return Err(DataFusionError::External(Box::new(SfError::new(
            "100078",
            "22000",
            "String '(padded string)' is too long and would be truncated",
        ))));
    }
    if length <= value.len() {
        return Ok(value[..length].to_vec());
    }
    let fill = pad.iter().copied().cycle().take(length - value.len());
    Ok(if left {
        fill.chain(value.iter().copied()).collect()
    } else {
        value.iter().copied().chain(fill).collect()
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn more_than_an_array_holds_is_an_error() {
        let function = ByteFunction {
            inner: unicode::lpad(),
            does: Does::Pad { left: true },
            aliases: vec![],
            signature: Signature::user_defined(Volatility::Immutable),
        };
        let args: [ArrayRef; 3] = [
            Arc::new(BinaryArray::from(vec![&b"a"[..], b"a"])),
            Arc::new(arrow::array::Int64Array::from(vec![3, 3])),
            // A constant.
            Arc::new(BinaryArray::from(vec![&b"b"[..]])),
        ];
        let padded = function.bytes(&args, 2, 6).unwrap();
        assert_eq!(padded.iter().collect::<Vec<_>>(), [Some(&b"bba"[..]); 2]);
        assert!(function.bytes(&args, 2, 5).is_err());
    }

    #[test]
    fn rows_are_cut_into_parts() {
        let of = |needs: &[usize]| {
            let parts = parts(needs.len(), 10, |row| needs[row]);
            parts.iter().map(|p| (p.start, p.end)).collect::<Vec<_>>()
        };
        assert_eq!(of(&[]), [(0, 0)]);
        assert_eq!(of(&[4, 6]), [(0, 2)]);
        assert_eq!(of(&[4, 7, 3, 1]), [(0, 1), (1, 3), (3, 4)]);
        assert_eq!(
            of(&[99, 1, usize::MAX, 1]),
            [(0, 1), (1, 2), (2, 3), (3, 4)]
        );
    }

    #[test]
    fn text_in_parts_is_the_same() {
        use arrow::array::{Int64Array, StringArray};
        let lpad = ByteFunction {
            inner: unicode::lpad(),
            does: Does::Pad { left: true },
            aliases: vec![],
            signature: Signature::user_defined(Volatility::Immutable),
        };
        let run = |part, room| {
            let args = vec![
                ColumnarValue::Array(Arc::new(StringArray::from(vec![
                    Some("a"),
                    None,
                    Some("é"),
                    Some("abc"),
                ]))),
                ColumnarValue::Array(Arc::new(Int64Array::from(vec![
                    Some(3),
                    Some(3),
                    None,
                    Some(2),
                ]))),
                ColumnarValue::Scalar(ScalarValue::from("xy")),
            ];
            let field = |t| Arc::new(Field::new("", t, true));
            lpad.text(
                ScalarFunctionArgs {
                    args,
                    arg_fields: vec![
                        field(DataType::Utf8),
                        field(DataType::Int64),
                        field(DataType::Utf8),
                    ],
                    number_rows: 4,
                    return_field: field(DataType::Utf8),
                    config_options: Arc::default(),
                },
                part,
                room,
            )
        };
        for part in [1, 20, 1000] {
            let out = run(part, 5).unwrap().into_array(4).unwrap();
            let out: Vec<_> = out.as_string::<i32>().iter().collect();
            assert_eq!(out, [Some("xya"), None, None, Some("ab")], "{part}");
        }
        assert!(run(1, 4).is_err());
    }

    #[test]
    fn a_repeated_string_counts_with_its_length() {
        use arrow::array::{Int64Array, StringArray};
        let repeat = ByteFunction {
            inner: string::repeat(),
            does: Does::Repeat,
            aliases: vec![],
            signature: Signature::user_defined(Volatility::Immutable),
        };
        let strings = StringArray::from(vec![Some("ab"), None, Some("é"), Some("abc")]);
        let field = |t| Arc::new(Field::new("", t, true));
        let run = |string: ColumnarValue, part, room| {
            let args = ScalarFunctionArgs {
                args: vec![
                    string,
                    ColumnarValue::Array(Arc::new(Int64Array::from(vec![2, 9, 1, -1]))),
                ],
                arg_fields: vec![field(DataType::Utf8), field(DataType::Int64)],
                number_rows: 4,
                return_field: field(DataType::Utf8),
                config_options: Arc::default(),
            };
            let out = repeat.text(args, part, room)?.into_array(4)?;
            let out = out.as_string::<i32>().iter();
            Ok::<_, DataFusionError>(out.map(|t| t.map(str::to_string)).collect::<Vec<_>>())
        };
        let text = |t: &str| Some(t.to_string());
        let column = || ColumnarValue::Array(Arc::new(strings.clone()));
        for part in [1, 4, 1000] {
            let out = run(column(), part, 6).unwrap();
            assert_eq!(out, [text("abab"), None, text("é"), text("")], "{part}");
        }
        assert!(run(column(), 1, 5).is_err());
        let constant = || ColumnarValue::Scalar(ScalarValue::from("x"));
        let out = run(constant(), 3, 12).unwrap();
        assert_eq!(out, [text("xx"), text("xxxxxxxxx"), text("x"), text("")]);
        assert!(run(constant(), 3, 11).is_err());
    }

    #[test]
    fn a_count_is_a_whole_number() {
        let substr = substr();
        let of = |count| substr.coerce_types(&[DataType::Binary, count]);
        assert_eq!(
            of(DataType::Null).unwrap(),
            [DataType::Binary, DataType::Int64]
        );
        assert!(of(DataType::Boolean).is_err());
        assert!(of(DataType::Date32).is_err());
    }
}
