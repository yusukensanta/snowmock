//! Casts to sized string and binary types, as engine functions.
//!
//! The engine's own casts to text and bytes have no length, so the query
//! rewrite (`snowmock_sql`) turns `x::VARCHAR(n)` into
//! `snowmock_cast_varchar(x, n, try)` and `x::BINARY(n)` into
//! `snowmock_cast_binary(x, n, try)`; `try` is true for `TRY_CAST`.
//!
//! - A string longer than `n` characters fails with `100078`; a binary value
//!   longer than `n` bytes with `100145`. `TRY_CAST` gives NULL instead.
//! - A string cast to BINARY is read as hex (the default
//!   `BINARY_INPUT_FORMAT`); one that isn't fails with `100115`. Snowflake
//!   doesn't check its length, and neither does this.
//!
//! The length rides in the result field's metadata under [`LENGTH`], as a
//! current-time function's scale does ([`crate::now`]).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;

use arrow::array::{Array, ArrayRef, AsArray, BinaryBuilder, StringBuilder};
use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::ScalarValue;
use datafusion::common::internal_err;
use datafusion::common::metadata::FieldMetadata;
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::{
    ColumnarValue, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    Volatility,
};
use snowmock_core::{SfError, SfType};

/// Result-field metadata key holding a sized cast's length.
pub(crate) const LENGTH: &str = "snowmock.length";

/// The functions to register in every engine session.
pub(crate) fn functions() -> Vec<ScalarUDF> {
    vec![
        ScalarUDF::from(Sized::new(Kind::Varchar)),
        ScalarUDF::from(Sized::new(Kind::Binary)),
    ]
}

/// `snowmock_cast_varchar`, for planners that size a result.
pub(crate) fn varchar_cast() -> ScalarUDF {
    ScalarUDF::from(Sized::new(Kind::Varchar))
}

/// `snowmock_cast_binary`, for planners that size a result.
pub(crate) fn binary_cast() -> ScalarUDF {
    ScalarUDF::from(Sized::new(Kind::Binary))
}

/// Whether `field` is (derived from) a sized cast's result.
pub(crate) fn is_sized(field: &Field) -> bool {
    field.metadata().contains_key(LENGTH)
}

/// `ty` with the length `field`'s metadata records, if it has one. The engine
/// copies field metadata through a cast, so the length applies only to a
/// result that is still text or bytes.
pub(crate) fn with_length(ty: SfType, field: &Field) -> SfType {
    match (
        ty,
        field.metadata().get(LENGTH).and_then(|s| s.parse().ok()),
    ) {
        (SfType::Varchar { .. }, Some(length)) => SfType::Varchar { length },
        (SfType::Binary { .. }, Some(length)) => SfType::Binary { length },
        (other, _) => other,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Kind {
    Varchar,
    Binary,
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Sized {
    kind: Kind,
    signature: Signature,
}

impl Sized {
    fn new(kind: Kind) -> Self {
        Self {
            kind,
            signature: Signature::any(3, Volatility::Immutable),
        }
    }

    fn data_type(&self) -> DataType {
        match self.kind {
            Kind::Varchar => DataType::Utf8,
            Kind::Binary => DataType::Binary,
        }
    }
}

/// The length and `try` arguments, which the rewrite writes as literals.
fn options(length: Option<&ScalarValue>, try_: Option<&ScalarValue>) -> Result<(usize, bool)> {
    let length = match length {
        Some(ScalarValue::Int64(Some(n))) => usize::try_from(*n).ok(),
        _ => None,
    };
    let try_ = match try_ {
        Some(ScalarValue::Boolean(Some(b))) => Some(*b),
        _ => None,
    };
    let (Some(length), Some(try_)) = (length, try_) else {
        return internal_err!("a sized cast takes a constant length and a constant try flag");
    };
    Ok((length, try_))
}

fn sf(e: SfError) -> DataFusionError {
    DataFusionError::External(Box::new(e))
}

impl ScalarUDFImpl for Sized {
    fn name(&self) -> &str {
        match self.kind {
            Kind::Varchar => "snowmock_cast_varchar",
            Kind::Binary => "snowmock_cast_binary",
        }
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let (length, try_) = options(
            args.scalar_arguments.get(1).copied().flatten(),
            args.scalar_arguments.get(2).copied().flatten(),
        )?;
        let nullable = try_ || args.arg_fields.first().is_none_or(|f| f.is_nullable());
        let metadata: FieldMetadata =
            BTreeMap::from([(LENGTH.to_string(), length.to_string())]).into();
        Ok(Arc::new(metadata.add_to_field(Field::new(
            self.name(),
            self.data_type(),
            nullable,
        ))))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let [value, length, try_] = args.args.as_slice() else {
            return internal_err!("{} takes three arguments", self.name());
        };
        let scalar = |v: &ColumnarValue| match v {
            ColumnarValue::Scalar(s) => Some(s.clone()),
            ColumnarValue::Array(_) => None,
        };
        let (length, try_) = options(scalar(length).as_ref(), scalar(try_).as_ref())?;
        let is_scalar = matches!(value, ColumnarValue::Scalar(_));
        let array = value.to_array(args.number_rows)?;
        let out = match self.kind {
            Kind::Varchar => varchar(&array, length, try_)?,
            Kind::Binary => binary(&array, length, try_)?,
        };
        Ok(if is_scalar {
            ColumnarValue::Scalar(ScalarValue::try_from_array(&out, 0)?)
        } else {
            ColumnarValue::Array(out)
        })
    }
}

/// Text no longer than `length` characters. Bytes are written as hex (the
/// default `BINARY_OUTPUT_FORMAT`); other types as [`crate::as_text`] does.
fn varchar(array: &ArrayRef, length: usize, try_: bool) -> Result<ArrayRef> {
    let text: ArrayRef = if matches!(
        array.data_type(),
        DataType::Binary | DataType::LargeBinary | DataType::BinaryView
    ) {
        let bytes = arrow::compute::cast(array, &DataType::Binary)?;
        Arc::new(
            bytes
                .as_binary::<i32>()
                .iter()
                .map(|b| b.map(to_hex))
                .collect::<arrow::array::StringArray>(),
        )
    } else {
        crate::as_text::to_text(array)?
    };
    let text = text.as_string::<i32>();
    let mut out = StringBuilder::with_capacity(text.len(), text.value_data().len());
    for s in text {
        match s {
            Some(s) if s.chars().count() > length => {
                if !try_ {
                    return Err(sf(SfError::new(
                        "100078",
                        "22000",
                        format!("String '{s}' is too long and would be truncated"),
                    )));
                }
                out.append_null();
            }
            other => out.append_option(other),
        }
    }
    Ok(Arc::new(out.finish()))
}

/// Bytes: text is read as hex, and bytes must be no longer than `length`.
fn binary(array: &ArrayRef, length: usize, try_: bool) -> Result<ArrayRef> {
    let mut out = BinaryBuilder::new();
    if matches!(
        array.data_type(),
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
    ) {
        let text = arrow::compute::cast(array, &DataType::Utf8)?;
        for s in text.as_string::<i32>() {
            match s.map(|s| (s, from_hex(s))) {
                None => out.append_null(),
                Some((_, Some(bytes))) => out.append_value(bytes),
                Some((_, None)) if try_ => out.append_null(),
                Some((s, None)) => {
                    return Err(sf(SfError::new(
                        "100115",
                        "22000",
                        format!("The following string is not a legal hex-encoded value: '{s}'"),
                    )));
                }
            }
        }
        return Ok(Arc::new(out.finish()));
    }
    let bytes = arrow::compute::cast(array, &DataType::Binary)?;
    for b in bytes.as_binary::<i32>() {
        match b {
            Some(b) if b.len() > length => {
                if !try_ {
                    return Err(sf(SfError::new(
                        "100145",
                        "22000",
                        format!(
                            "Binary value '{}' is too long and would be truncated",
                            to_hex(b)
                        ),
                    )));
                }
                out.append_null();
            }
            other => out.append_option(other),
        }
    }
    Ok(Arc::new(out.finish()))
}

/// `array` as a `BINARY(length)` column stores it. Unlike a cast, writing to a
/// column checks the length of bytes that were text, too (recorded).
pub(crate) fn column_bytes(array: &ArrayRef, length: usize) -> Result<ArrayRef> {
    let bytes = binary(array, length, false)?;
    binary(&bytes, length, false)
}

/// The bytes that hexadecimal text of either case stands for.
pub(crate) fn from_hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    s.as_bytes()
        .chunks(2)
        .map(|pair| {
            let digit = |c: u8| char::from(c).to_digit(16);
            u8::try_from(digit(pair[0])? * 16 + digit(pair[1])?).ok()
        })
        .collect()
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02X}");
        s
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use arrow::array::{BinaryArray, Int64Array, StringArray};

    fn code(e: &DataFusionError) -> String {
        crate::now::sf_cause(e).unwrap().code.clone()
    }

    #[test]
    fn text_longer_than_its_length_fails_or_is_null() {
        let a: ArrayRef = Arc::new(StringArray::from(vec![Some("éé"), None, Some("ééé")]));
        let e = varchar(&a, 2, false).unwrap_err();
        assert_eq!(code(&e), "100078");
        let out = varchar(&a, 2, true).unwrap();
        assert_eq!(
            out.as_string::<i32>().iter().collect::<Vec<_>>(),
            [Some("éé"), None, None]
        );
        let b: ArrayRef = Arc::new(BinaryArray::from(vec![&b"A\xab"[..]]));
        let hex = varchar(&b, 4, false).unwrap();
        assert_eq!(hex.as_string::<i32>().value(0), "41AB");
        let n: ArrayRef = Arc::new(Int64Array::from(vec![123, 123_456]));
        assert_eq!(code(&varchar(&n, 3, false).unwrap_err()), "100078");
    }

    #[test]
    fn text_casts_to_binary_as_hex() {
        let a: ArrayRef = Arc::new(StringArray::from(vec!["4142", "6a6B", ""]));
        let out = binary(&a, 1, false).unwrap();
        let out: Vec<_> = out.as_binary::<i32>().iter().flatten().collect();
        assert_eq!(out, [&b"AB"[..], b"jk", b""]);
        let bad: ArrayRef = Arc::new(StringArray::from(vec!["abc"]));
        assert_eq!(code(&binary(&bad, 9, false).unwrap_err()), "100115");
        assert!(binary(&bad, 9, true).unwrap().is_null(0));
        assert_eq!(from_hex("zz"), None);
    }

    #[test]
    fn bytes_longer_than_their_length_fail() {
        let a: ArrayRef = Arc::new(BinaryArray::from(vec![&b"ABCD"[..]]));
        let e = binary(&a, 2, false).unwrap_err();
        assert_eq!(
            crate::now::sf_cause(&e).unwrap().message,
            "Binary value '41424344' is too long and would be truncated"
        );
        assert_eq!(binary(&a, 4, false).unwrap().len(), 1);
    }
}
