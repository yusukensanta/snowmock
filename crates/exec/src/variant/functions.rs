//! The engine functions over semi-structured values.
//!
//! | Function | Result |
//! | --- | --- |
//! | `parse_json(text [, 'd' or 's'])` | the `VARIANT` the JSON text describes |
//! | `to_variant(x)` | `x` as a `VARIANT` (also `x::VARIANT`) |
//! | `to_object(x)` | the `OBJECT` inside `x` (also `x::OBJECT`) |
//! | `to_array(x)` | the `ARRAY` inside `x`, or `x` as its one element (also `x::ARRAY`) |
//! | `to_json(v)` | the value's JSON text |
//! | `snowmock_variant_scalar(v, target)` | the value as text that the engine's cast to `target` reads ([`super::rewrite`]) |

use std::sync::Arc;

use arrow::array::{Array, ArrayRef, AsArray, StringArray, StringBuilder};
use arrow::compute::cast;
use arrow::datatypes::{
    DataType, Decimal128Type, Field, FieldRef, Float32Type, Float64Type, Int8Type, Int16Type,
    Int32Type, Int64Type, UInt8Type, UInt16Type, UInt32Type, UInt64Type,
};
use datafusion::common::ScalarValue;
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::{
    ColumnarValue, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    TypeSignature, Volatility,
};
use snowmock_core::{SfError, SfResult};

use super::json::{self, Duplicates, Json, Number};
use super::{Kind, failed_cast, text_at};

pub(super) const PARSE_JSON: &str = "parse_json";
pub(super) const TO_VARIANT: &str = "to_variant";
pub(super) const TO_OBJECT: &str = "to_object";
pub(super) const TO_ARRAY: &str = "to_array";
pub(super) const TO_JSON: &str = "to_json";
pub(super) const SCALAR: &str = "snowmock_variant_scalar";
/// `to_variant` under the name the service gives each value of an
/// `INSERT … VALUES` that goes to a semi-structured column.
pub(super) const CELL: &str = "snowmock_cell";

/// The functions that take or return a semi-structured value.
pub(super) const NAMES: [&str; 6] = [PARSE_JSON, TO_VARIANT, TO_OBJECT, TO_ARRAY, TO_JSON, SCALAR];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Which {
    ParseJson,
    To(Kind),
    Cell,
    ToJson,
    Scalar,
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Function {
    which: Which,
    signature: Signature,
}

/// Any number of arguments of any type: [`Function::check`] fails the calls
/// that the function can't answer, with Snowflake's errors.
fn signature() -> Signature {
    Signature::one_of(
        vec![TypeSignature::VariadicAny, TypeSignature::Nullary],
        Volatility::Immutable,
    )
}

/// The functions to register in every engine session.
pub(crate) fn functions() -> Vec<ScalarUDF> {
    [
        Which::ParseJson,
        Which::To(Kind::Variant),
        Which::To(Kind::Object),
        Which::To(Kind::Array),
        Which::ToJson,
        Which::Scalar,
        Which::Cell,
    ]
    .into_iter()
    .map(|which| {
        ScalarUDF::from(Function {
            which,
            signature: signature(),
        })
    })
    .collect()
}

/// A call of `snowmock_variant_scalar` over `value` for a cast to `target`.
pub(super) fn scalar_call(
    value: datafusion::logical_expr::Expr,
    target: &str,
) -> datafusion::logical_expr::Expr {
    let function = Arc::new(ScalarUDF::from(Function {
        which: Which::Scalar,
        signature: signature(),
    }));
    function.call(vec![value, datafusion::prelude::lit(target)])
}

fn sf(e: SfError) -> DataFusionError {
    DataFusionError::External(Box::new(e))
}

fn is_text(t: &DataType) -> bool {
    matches!(t, DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View)
}

/// Snowflake's error for a call with the wrong number of arguments.
fn arity(name: &str, expected: usize, got: usize) -> DataFusionError {
    let (code, what) = if got < expected {
        ("000938", "not enough")
    } else {
        ("000939", "too many")
    };
    sf(SfError::new(
        code,
        "22023",
        format!(
            "SQL compilation error: error line 0 at position 0\n{what} arguments for function [{}], expected {expected}, got {got}",
            name.to_ascii_uppercase()
        ),
    ))
}

/// The constant text of an option argument.
fn constant_text(value: Option<&ScalarValue>) -> Option<&str> {
    match value {
        Some(
            ScalarValue::Utf8(Some(t))
            | ScalarValue::LargeUtf8(Some(t))
            | ScalarValue::Utf8View(Some(t)),
        ) => Some(t),
        _ => None,
    }
}

/// `PARSE_JSON`'s second argument.
fn duplicates(mode: Option<&ScalarValue>) -> Result<Duplicates> {
    match constant_text(mode) {
        Some("s") => Ok(Duplicates::Reject),
        Some("d") => Ok(Duplicates::KeepLast),
        _ => Err(sf(SfError::not_supported(
            "a second argument of PARSE_JSON other than the constants 'd' and 's'",
        ))),
    }
}

/// A value of an engine type as the semi-structured value `TO_VARIANT` makes
/// of it, row by row.
pub(super) fn values(array: &ArrayRef) -> SfResult<Vec<Option<Json>>> {
    let n = array.len();
    let each = |f: &dyn Fn(usize) -> SfResult<Json>| -> SfResult<Vec<Option<Json>>> {
        (0..n)
            .map(|i| array.is_valid(i).then(|| f(i)).transpose())
            .collect()
    };
    let whole = |v: i128| {
        Json::Number(Number::Fixed {
            unscaled: v,
            scale: 0,
        })
    };
    let double = |v: f64| {
        if v.is_finite() {
            Ok(Json::Number(Number::Double(v)))
        } else {
            Err(SfError::not_supported(
                "a FLOAT that is NaN or infinite as a VARIANT",
            ))
        }
    };
    if Kind::of(array.data_type()).is_some() {
        let column = array.as_struct();
        return (0..n)
            .map(|i| text_at(column, i).map(json::read).transpose())
            .collect();
    }
    match array.data_type() {
        DataType::Null => Ok(vec![None; n]),
        DataType::Boolean => each(&|i| Ok(Json::Bool(array.as_boolean().value(i)))),
        DataType::Int8 => each(&|i| Ok(whole(array.as_primitive::<Int8Type>().value(i).into()))),
        DataType::Int16 => each(&|i| Ok(whole(array.as_primitive::<Int16Type>().value(i).into()))),
        DataType::Int32 => each(&|i| Ok(whole(array.as_primitive::<Int32Type>().value(i).into()))),
        DataType::Int64 => each(&|i| Ok(whole(array.as_primitive::<Int64Type>().value(i).into()))),
        DataType::UInt8 => each(&|i| Ok(whole(array.as_primitive::<UInt8Type>().value(i).into()))),
        DataType::UInt16 => {
            each(&|i| Ok(whole(array.as_primitive::<UInt16Type>().value(i).into())))
        }
        DataType::UInt32 => {
            each(&|i| Ok(whole(array.as_primitive::<UInt32Type>().value(i).into())))
        }
        DataType::UInt64 => {
            each(&|i| Ok(whole(array.as_primitive::<UInt64Type>().value(i).into())))
        }
        DataType::Decimal128(_, scale) => {
            let scale = u8::try_from(*scale)
                .map_err(|_| SfError::internal("a NUMBER with a negative scale"))?;
            each(&|i| {
                Ok(Json::Number(Number::fixed(
                    array.as_primitive::<Decimal128Type>().value(i),
                    scale,
                )))
            })
        }
        DataType::Float32 => each(&|i| double(array.as_primitive::<Float32Type>().value(i).into())),
        DataType::Float64 => each(&|i| double(array.as_primitive::<Float64Type>().value(i))),
        t if is_text(t) => {
            let text = cast(array, &DataType::Utf8)
                .map_err(|e| SfError::internal(format!("text: {e}")))?;
            let text = text.as_string::<i32>();
            Ok((0..n)
                .map(|i| text.is_valid(i).then(|| Json::String(text.value(i).into())))
                .collect())
        }
        other => Err(unconvertible(other)),
    }
}

/// The types `TO_VARIANT` takes on Snowflake and not here: a date, time,
/// timestamp or binary value inside a `VARIANT` keeps its type there, which
/// JSON text cannot say.
fn unconvertible(t: &DataType) -> SfError {
    SfError::not_supported(format!(
        "a value of the engine type {t} as a VARIANT, OBJECT or ARRAY"
    ))
}

/// Whether [`values`] reads this type.
pub(super) fn convertible(t: &DataType) -> bool {
    Kind::of(t).is_some()
        || is_text(t)
        || t.is_integer()
        || matches!(
            t,
            DataType::Null
                | DataType::Boolean
                | DataType::Decimal128(..)
                | DataType::Float32
                | DataType::Float64
        )
}

/// `from` as a column of `kind`: `TO_VARIANT`, `TO_OBJECT` or `TO_ARRAY`.
pub(super) fn convert(kind: Kind, from: &ArrayRef) -> SfResult<ArrayRef> {
    let source = Kind::of(from.data_type());
    if source == Some(kind) {
        return Ok(Arc::clone(from));
    }
    // A column of NULLs has whatever type the engine gave it.
    if from.logical_null_count() == from.len() {
        return Ok(kind.column(StringArray::new_null(from.len())));
    }
    if kind == Kind::Object && source.is_none() && *from.data_type() != DataType::Null {
        return Err(SfError::not_supported(format!(
            "a value of the engine type {} as an OBJECT",
            from.data_type()
        )));
    }
    if !convertible(from.data_type()) {
        return Err(unconvertible(from.data_type()));
    }
    let mut out = StringBuilder::new();
    for value in values(from)? {
        let value = match (kind, value) {
            (_, None) | (Kind::Object | Kind::Array, Some(Json::Null)) => None,
            (Kind::Variant, Some(v)) => Some(v),
            (Kind::Object, Some(v)) if matches!(v, Json::Object(_)) => Some(v),
            (Kind::Object, Some(v)) => return Err(failed_cast(&v, "OBJECT")),
            (Kind::Array, Some(v)) if matches!(v, Json::Array(_)) => Some(v),
            (Kind::Array, Some(v)) if v.depth() >= json::MAX_DEPTH => {
                return Err(SfError::not_supported(
                    "an array around a value that is nested 1,000 levels deep",
                ));
            }
            (Kind::Array, Some(v)) => Some(Json::Array(vec![v])),
        };
        out.append_option(value.map(|v| v.stored()));
    }
    Ok(kind.column(out.finish()))
}

/// A double in plain digits, which the engine's cast from text to a number
/// reads.
fn plain(v: f64) -> String {
    format!("{v}")
}

/// The text of `value` for a cast to `target` (`None`: SQL NULL).
fn scalar(value: Json, target: &str) -> SfResult<Option<String>> {
    let temporal = matches!(target, "DATE" | "TIME" | "TIMESTAMP_NTZ" | "TIMESTAMP_LTZ");
    let refuse = |what: &str| {
        Err(SfError::not_supported(format!(
            "a cast of a VARIANT that holds {what} to {target}"
        )))
    };
    Ok(Some(match (target, value) {
        (_, Json::Null) => return Ok(None),
        ("VARCHAR", Json::String(s)) => s,
        ("VARCHAR", Json::Number(Number::Double(v))) => crate::as_text::float(v),
        ("VARCHAR", v) => v.compact(),
        (_, Json::String(s)) => s,
        ("FIXED" | "REAL", Json::Number(Number::Double(v))) => plain(v),
        ("FIXED" | "REAL", Json::Number(n)) => n.text(),
        ("BOOLEAN", Json::Bool(b)) => b.to_string(),
        ("BOOLEAN", Json::Number(n)) => {
            let zero = match n {
                Number::Fixed { unscaled, .. } => unscaled == 0,
                Number::Double(v) => v == 0.0,
            };
            (!zero).to_string()
        }
        ("FIXED" | "REAL", Json::Bool(_)) => return refuse("a boolean"),
        (_, Json::Number(_)) if temporal => return refuse("a number"),
        (_, v) => return Err(failed_cast(&v, target)),
    }))
}

impl Function {
    const fn name_of(which: Which) -> &'static str {
        match which {
            Which::ParseJson => PARSE_JSON,
            Which::To(Kind::Variant) => TO_VARIANT,
            Which::To(Kind::Object) => TO_OBJECT,
            Which::To(Kind::Array) => TO_ARRAY,
            Which::Cell => CELL,
            Which::ToJson => TO_JSON,
            Which::Scalar => SCALAR,
        }
    }

    /// Fails a call that the function can't answer, from its arguments' types.
    fn check(&self, types: &[&DataType]) -> Result<()> {
        let name = Self::name_of(self.which);
        let (least, most) = match self.which {
            Which::ParseJson => (1, 2),
            Which::Scalar => (2, 2),
            _ => (1, 1),
        };
        if types.len() < least {
            return Err(arity(name, least, types.len()));
        }
        if types.len() > most {
            return Err(arity(name, most, types.len()));
        }
        let first = types[0];
        let known = match self.which {
            Which::ParseJson => is_text(first) || *first == DataType::Null,
            Which::To(Kind::Object) | Which::ToJson | Which::Scalar => {
                Kind::of(first).is_some() || *first == DataType::Null
            }
            Which::To(_) | Which::Cell => convertible(first),
        };
        if known {
            Ok(())
        } else {
            Err(sf(SfError::not_supported(format!(
                "{} of a value of the engine type {first}",
                name.to_ascii_uppercase()
            ))))
        }
    }
}

impl ScalarUDFImpl for Function {
    fn name(&self) -> &'static str {
        Self::name_of(self.which)
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        datafusion::common::internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let types: Vec<&DataType> = args.arg_fields.iter().map(|f| f.data_type()).collect();
        self.check(&types)?;
        if self.which == Which::ParseJson && types.len() == 2 {
            duplicates(args.scalar_arguments.get(1).copied().flatten())?;
        }
        let ty = match self.which {
            Which::ParseJson | Which::Cell => Kind::Variant.data_type(),
            Which::To(kind) => kind.data_type(),
            Which::ToJson | Which::Scalar => DataType::Utf8,
        };
        Ok(Arc::new(Field::new(self.name(), ty, true)))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let option = match args.args.get(1) {
            Some(ColumnarValue::Scalar(s)) => Some(s.clone()),
            Some(ColumnarValue::Array(_)) => {
                return Err(sf(SfError::not_supported(format!(
                    "{} with an option that is not a constant",
                    self.name().to_ascii_uppercase()
                ))));
            }
            None => None,
        };
        let Some(first) = args.args.first() else {
            return Err(arity(self.name(), 1, 0));
        };
        let array = first.to_array(args.number_rows)?;
        let out: ArrayRef = match self.which {
            Which::ParseJson => {
                let mode = match &option {
                    Some(mode) => duplicates(Some(mode))?,
                    None => Duplicates::Reject,
                };
                parse_column(&array, mode).map_err(sf)?
            }
            Which::To(kind) => convert(kind, &array).map_err(sf)?,
            Which::Cell => convert(Kind::Variant, &array).map_err(sf)?,
            Which::ToJson => {
                Arc::new(texts(&array, |v| Ok(Some(v.compact()))).map_err(sf)?) as ArrayRef
            }
            Which::Scalar => {
                let Some(target) = constant_text(option.as_ref()) else {
                    return datafusion::common::internal_err!("{SCALAR} takes a constant target");
                };
                Arc::new(texts(&array, |v| scalar(v, target)).map_err(sf)?)
            }
        };
        Ok(ColumnarValue::Array(out))
    }
}

/// `PARSE_JSON` over a column of text. Empty text, or only white space, is
/// NULL.
fn parse_column(array: &ArrayRef, mode: Duplicates) -> SfResult<ArrayRef> {
    if *array.data_type() == DataType::Null {
        return Ok(Kind::Variant.column(StringArray::new_null(array.len())));
    }
    let text = cast(array, &DataType::Utf8).map_err(|e| SfError::internal(format!("text: {e}")))?;
    let text = text.as_string::<i32>();
    let mut out = StringBuilder::new();
    for i in 0..text.len() {
        // Only JSON's own white space counts.
        if text.is_null(i)
            || text
                .value(i)
                .trim_matches([' ', '\t', '\n', '\r'])
                .is_empty()
        {
            out.append_null();
        } else {
            out.append_value(json::parse(text.value(i), mode)?.stored());
        }
    }
    Ok(Kind::Variant.column(out.finish()))
}

/// `f` of each value of a semi-structured column, as a column of text.
fn texts(array: &ArrayRef, f: impl Fn(Json) -> SfResult<Option<String>>) -> SfResult<StringArray> {
    if *array.data_type() == DataType::Null {
        return Ok(StringArray::new_null(array.len()));
    }
    let column = array.as_struct();
    let mut out = StringBuilder::new();
    for i in 0..column.len() {
        match text_at(column, i) {
            Some(text) => out.append_option(f(json::read(text)?)?),
            None => out.append_null(),
        }
    }
    Ok(out.finish())
}
