//! `GETBIT`, `BITMAP_BUCKET_NUMBER`, `BITMAP_BIT_POSITION`, `REGR_VALX` and
//! `REGR_VALY` (#1204).
//!
//! What Snowflake does (recorded 2026-12-28):
//!
//! - A number, a string or a `VARIANT` is a whole number, rounded half away
//!   from zero, as for `BITAND` ([`crate::bitwise`]). `GETBIT` counts the bits
//!   of 128-bit two's complement, the lowest as 0.
//! - A bitmap holds 32768 values. The first of the positive values, 1, is bit 0
//!   of bucket 1; 0 and the negative ones count down from bit 0 of bucket 0.
//! - `REGR_VALX(y, x)` is `x` as a `FLOAT` where `y` is not NULL, and
//!   `REGR_VALY(y, x)` is `y` where `x` is not.

use std::sync::Arc;

use arrow::array::{Array, ArrayRef, AsArray, Decimal128Array, Float64Array};
use arrow::compute::cast;
use arrow::datatypes::{DataType, Field, FieldRef, Float64Type};
use datafusion::common::cast::as_primitive_array;
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::{
    ColumnarValue, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    Volatility,
};
use snowmock_core::SfError;

use crate::args;
use crate::bitwise::{counted, is_number, literal, wholes};

/// The values a bitmap holds.
const BITS: u128 = 32_768;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Op {
    GetBit,
    Bucket,
    Position,
    ValX,
    ValY,
}

const NAMES: [(Op, &str); 5] = [
    (Op::GetBit, "getbit"),
    (Op::Bucket, "bitmap_bucket_number"),
    (Op::Position, "bitmap_bit_position"),
    (Op::ValX, "regr_valx"),
    (Op::ValY, "regr_valy"),
];

/// The functions, to register.
pub(crate) fn functions() -> impl Iterator<Item = ScalarUDF> {
    NAMES.into_iter().map(|(op, name)| {
        ScalarUDF::from(Function {
            op,
            name,
            signature: Signature::user_defined(Volatility::Immutable),
            computed: 0,
        })
    })
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Function {
    op: Op,
    name: &'static str,
    signature: Signature,
    /// As [`crate::bitwise::Widths`] says.
    computed: u8,
}

/// `udf`, if it is a function here, with `computed` arguments.
pub(crate) fn marked(udf: &dyn ScalarUDFImpl, computed: u8) -> Option<ScalarUDF> {
    let function = udf.downcast_ref::<Function>()?;
    Some(ScalarUDF::from(Function {
        computed,
        signature: function.signature.clone(),
        ..*function
    }))
}

fn failed(error: SfError) -> DataFusionError {
    DataFusionError::External(Box::new(error))
}

/// The first number that a `NUMBER(18,0)` does not hold.
const LIMIT: u128 = 1_000_000_000_000_000_000;

#[allow(clippy::cast_precision_loss)] // Snowflake prints six digits.
fn too_large(value: i128) -> DataFusionError {
    let message = format!(
        "Number out of representable range: type FIXED[SB8](18,0){{not null}}, value {}",
        crate::arith::general(value as f64)
    );
    failed(SfError::new("100046", "22003", message))
}

/// A string as a `FLOAT`.
fn float(text: &str) -> Result<f64> {
    text.trim()
        .parse()
        .map_err(|_| failed(crate::cast::numeric_not_recognized(text)))
}

/// The bit of `value` at `index`, the lowest being 0.
fn bit(value: i128, index: i128) -> Result<i128> {
    if !(0..128).contains(&index) {
        let message = format!("Bit index {index} out of range; Should be between 0 and 127");
        return Err(failed(SfError::new("100326", "22023", message)));
    }
    Ok((value >> index) & 1)
}

/// The bitmap that holds `value`.
fn bucket(value: i128) -> i128 {
    let size = BITS.cast_signed();
    if value > 0 {
        (value - 1) / size + 1
    } else {
        value / size
    }
}

/// Where `value` is in its bitmap.
fn position(value: i128) -> i128 {
    let from_first = if value > 0 {
        value.unsigned_abs() - 1
    } else {
        value.unsigned_abs()
    };
    (from_first % BITS).cast_signed()
}

impl Function {
    /// `x` where `other` is not NULL.
    fn regression(&self, call: &ScalarFunctionArgs, rows: usize) -> Result<ArrayRef> {
        let (value, other) = if self.op == Op::ValX { (1, 0) } else { (0, 1) };
        let other = call.args[other].to_array(rows)?;
        let other = other.logical_nulls();
        let valid = |row| other.as_ref().is_none_or(|n| n.is_valid(row));
        let value = call.args[value].to_array(rows)?;
        let out: Float64Array = if value.data_type().is_string() {
            // Only a value that is kept is read.
            let texts = cast(&value, &DataType::Utf8)?;
            let texts = texts.as_string::<i32>().iter().enumerate();
            texts
                .map(|(row, text)| text.filter(|_| valid(row)).map(float).transpose())
                .collect::<Result<_>>()?
        } else {
            let value = cast(&value, &DataType::Float64)?;
            let value = as_primitive_array::<Float64Type>(&value)?.iter();
            let kept = value.enumerate().map(|(row, v)| v.filter(|_| valid(row)));
            kept.collect()
        };
        Ok(Arc::new(out))
    }

    fn numbers(&self, call: &ScalarFunctionArgs, rows: usize) -> Result<ArrayRef> {
        let DataType::Decimal128(precision, _) = call.return_field.data_type() else {
            return datafusion::common::internal_err!("{} gives a number", self.name);
        };
        let read = |at: usize| wholes(&call.args[at].to_array(rows)?);
        let first = read(0)?;
        // A FLOAT, a VARIANT or a string from a column is a NUMBER(18,0).
        let inexact = call.args[0].data_type().is_floating()
            || matches!(&call.args[0], ColumnarValue::Array(a) if a.data_type().is_string());
        let mut values = first.iter().flatten();
        if let Some(value) = values.find(|v| inexact && v.unsigned_abs() >= LIMIT) {
            return Err(too_large(*value));
        }
        let first = first.into_iter();
        let out: Vec<Option<i128>> = match self.op {
            Op::GetBit => first
                .zip(read(1)?)
                .map(|(value, index)| match (value, index) {
                    (Some(value), Some(index)) => bit(value, index).map(Some),
                    _ => Ok(None),
                })
                .collect::<Result<_>>()?,
            Op::Bucket => first.map(|v| v.map(bucket)).collect(),
            _ => first.map(|v| v.map(position)).collect(),
        };
        let out: Decimal128Array = out.into_iter().collect();
        Ok(Arc::new(out.with_precision_and_scale(*precision, 0)?))
    }
}

impl ScalarUDFImpl for Function {
    fn name(&self) -> &str {
        self.name
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn coerce_types(&self, types: &[DataType]) -> Result<Vec<DataType>> {
        Ok(types.to_vec())
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        datafusion::common::internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let name = self.name.to_ascii_uppercase();
        let got = args.arg_fields.len();
        let expected = match self.op {
            Op::Bucket | Op::Position => 1,
            _ => 2,
        };
        if got != expected {
            return Err(failed(args::arity(&name, expected, got)));
        }
        let regression = matches!(self.op, Op::ValX | Op::ValY);
        let nullable = regression || args.arg_fields.iter().any(|f| f.is_nullable());
        let ty = if regression {
            let value = &args.arg_fields[usize::from(self.op == Op::ValX)];
            let ty = value.data_type();
            if !(is_number(ty) || ty.is_integer()) {
                // Snowflake's message holds its own rewrite of the call.
                let ty = match ty {
                    // A semi-structured value, whose field names its type.
                    DataType::Struct(fields) => {
                        fields.first().map(|f| f.name().to_ascii_uppercase())
                    }
                    ty => crate::sf_type_of(ty).ok().map(|t| t.to_string()),
                };
                let ty = ty.unwrap_or_default();
                let message = format!(
                    "SQL compilation error:\ninvalid type [{ty}] for parameter 'TO_DOUBLE'"
                );
                return Err(failed(SfError::new("001007", "22023", message)));
            }
            DataType::Float64
        } else {
            if !args.arg_fields.iter().all(|f| is_number(f.data_type())) {
                return Err(failed(crate::variant::invalid_types(&name, &args)));
            }
            // The digits of the longest argument, 2 at least.
            let longest = args
                .arg_fields
                .iter()
                .enumerate()
                .map(|(at, field)| {
                    let constant = literal(&args, at, self.computed);
                    counted(field.data_type(), constant, false)
                })
                .max()
                .unwrap_or(0);
            let first = args.arg_fields[0].data_type();
            let constant = literal(&args, 0, self.computed);
            // What is read as a NUMBER(18,0) can have as many digits.
            let inexact = first.is_floating() || (first.is_string() && constant.is_none());
            let precision = match self.op {
                Op::Position => 5,
                Op::Bucket if inexact => 18,
                _ => longest.clamp(2, 38),
            };
            DataType::Decimal128(precision, 0)
        };
        Ok(Arc::new(Field::new(self.name, ty, nullable)))
    }

    fn invoke_with_args(&self, call: ScalarFunctionArgs) -> Result<ColumnarValue> {
        args::result(&call.args, call.number_rows, |rows| {
            if call.return_field.data_type() == &DataType::Float64 {
                self.regression(&call, rows)
            } else {
                self.numbers(&call, rows)
            }
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use snowmock_core::{Timestamp, Value};
    use snowmock_storage::PartitionStore;

    fn query(sql: &str) -> Result<Vec<Vec<Value>>, String> {
        let engine = crate::Engine::new(PartitionStore::in_memory());
        let at = Timestamp::from_micros(0);
        let result = engine.query(sql, vec![], at);
        result.map(|r| r.rows).map_err(|e| e.to_string())
    }

    fn number(unscaled: i128) -> Value {
        Value::Number { unscaled, scale: 0 }
    }

    /// Recorded on Snowflake 2026-12-28.
    #[test]
    fn a_value_has_a_bucket_and_a_position() {
        for (value, bucket, position) in [
            (-65537, -2, 1),
            (-32769, -1, 1),
            (-32768, -1, 0),
            (-32767, 0, 32767),
            (-1, 0, 1),
            (0, 0, 0),
            (1, 1, 0),
            (32768, 1, 32767),
            (32769, 2, 0),
            (65537, 3, 0),
        ] {
            let sql = format!("select bitmap_bucket_number({value}), bitmap_bit_position({value})");
            let expected = vec![vec![number(bucket), number(position)]];
            assert_eq!(query(&sql), Ok(expected), "{value}");
        }
    }

    /// Recorded on Snowflake 2026-12-28.
    #[test]
    fn a_bit_of_a_value() {
        let sql = "select getbit(11, 0), getbit(11, 2), getbit(-1, 127), getbit(4, 1.5), \
                   getbit('5', '2'), getbit(null, 1), getbit(1, null)";
        let mut expected: Vec<_> = [1, 0, 1, 1, 1].map(number).into();
        expected.extend([Value::Null, Value::Null]);
        assert_eq!(query(sql), Ok(vec![expected]));
        for (sql, code) in [
            ("select getbit(1, 128)", "100326"),
            ("select getbit(1, -1)", "100326"),
            ("select getbit('a', 1)", "100038"),
            ("select getbit(true, 0)", "001044"),
            ("select getbit(1)", "000938"),
            ("select bitmap_bucket_number(true)", "001044"),
            ("select regr_valy(true, 1)", "001007"),
        ] {
            let error = query(sql).unwrap_err();
            assert!(error.contains(code), "{sql}: {error}");
        }
    }

    /// Recorded on Snowflake 2026-12-28.
    #[test]
    fn a_string_that_is_kept_has_to_be_a_number() {
        for sql in [
            "select regr_valx(1, 'abc')",
            "select regr_valy('abc', 1)",
            "select regr_valx(1, '')",
        ] {
            let error = query(sql).unwrap_err();
            assert!(error.contains("100038"), "{sql}: {error}");
        }
        let sql = "select regr_valx(null, 'abc'), regr_valx(1, ' 7 ')";
        let expected = vec![vec![Value::Null, Value::Float(7.0)]];
        assert_eq!(query(sql), Ok(expected));
    }

    /// Recorded on Snowflake 2026-12-28.
    #[test]
    fn a_float_is_read_as_eighteen_digits() {
        let sql = "select bitmap_bucket_number(f) from (values (1e17::double)) t(f)";
        assert_eq!(query(sql), Ok(vec![vec![number(3_051_757_812_500)]]));
        for sql in [
            "select bitmap_bucket_number(1e20::double)",
            "select getbit(1e20::double, 1)",
        ] {
            let error = query(sql).unwrap_err();
            assert!(
                error.contains("100046") && error.contains("value 1e+20"),
                "{sql}: {error}"
            );
        }
    }

    /// Recorded on Snowflake 2026-12-28.
    #[test]
    fn a_value_is_dropped_where_its_partner_is_null() {
        let sql = "select regr_valy(y, x), regr_valx(y, x) from (values (1, 2), (null, 3), \
                   (4, null)) t(y, x)";
        let float = Value::Float;
        let expected = vec![
            vec![float(1.0), float(2.0)],
            vec![Value::Null, Value::Null],
            vec![Value::Null, Value::Null],
        ];
        assert_eq!(query(sql), Ok(expected));
        // Only whether the partner is NULL counts.
        let sql = "select regr_valx('a', '3')";
        assert_eq!(query(sql), Ok(vec![vec![float(3.0)]]));
        // A JSON null as the number is NULL.
        let sql = "select regr_valx(1, parse_json('2')), regr_valy(parse_json('null'), 1)";
        assert_eq!(query(sql), Ok(vec![vec![float(2.0), Value::Null]]));
        let error = query("select regr_valx(1, date '2026-01-01')").unwrap_err();
        assert!(error.contains("[DATE]"), "{error}");
    }
}
