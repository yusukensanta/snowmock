//! `LEFT`, `RIGHT`, `REVERSE`, `LPAD`, `RPAD` and `SUBSTR` of a binary value.
//!
//! Snowflake counts bytes for a binary value and returns bytes. The engine's
//! functions know only strings, so they would take the bytes for characters.
//! [`register`] puts a function of the same name around each of them: it does
//! the work itself for bytes, and leaves everything else to the engine's.
//! Recorded on 2026-12-25 (#287,
//! `crates/service/tests/recorded/binary_functions.txt`).
//!
//! A pad has to be of the value's kind, and a binary value needs one;
//! [`crate::mixed_bytes`] refuses the rest. What the arguments mean beyond
//! that (a negative count, a position from the end) is
//! [`crate::int_args`]'s matter, as it is for strings.

use std::borrow::Cow;
use std::sync::Arc;

use arrow::array::{Array, ArrayRef, AsArray, BinaryArray, BinaryBuilder};
use arrow::datatypes::{DataType, Field, FieldRef, Int64Type};
use datafusion::error::{DataFusionError, Result};
use datafusion::functions::unicode;
use datafusion::logical_expr::type_coercion::functions::fields_with_udf;
use datafusion::logical_expr::{
    ColumnarValue, Documentation, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    Volatility,
};
use datafusion::prelude::SessionContext;
use datafusion::scalar::ScalarValue;
use snowmock_core::SfError;

/// The most bytes that an array holds: its offsets have 32 bits.
const ARRAY_BYTES: usize = i32::MAX as usize;

/// Registers the functions in place of the engine's.
pub(crate) fn register(ctx: &SessionContext) {
    for (inner, does) in [
        (unicode::left(), Does::Left),
        (unicode::right(), Does::Right),
        (unicode::reverse(), Does::Reverse),
        (unicode::lpad(), Does::Pad { left: true }),
        (unicode::rpad(), Does::Pad { left: false }),
        (unicode::substr(), Does::Substr),
    ] {
        ctx.register_udf(wrap(inner, does));
    }
}

/// `SUBSTR`, for the planner that calls it without the registry.
pub(crate) fn substr() -> ScalarUDF {
    wrap(unicode::substr(), Does::Substr)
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
    Pad { left: bool },
    Substr,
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
        let bytes = at.iter().filter(is(DataType::is_binary)).count();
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
            return self.inner.invoke_with_args(args);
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
                Does::Pad { left } => Cow::from(padded(value, count(number(1)), bytes(2), left)?),
            };
            room = room.checked_sub(result.len()).ok_or_else(|| {
                DataFusionError::External(Box::new(SfError::not_supported(
                    "a column of more than 2 GB of binary values",
                )))
            })?;
            out.append_value(result);
        }
        Ok(out.finish())
    }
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
