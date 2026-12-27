//! The arguments of snowmock's own scalar functions, row by row.

use crate::instants::is_ntz;
use arrow::array::{Array, ArrayRef, AsArray, Int64Array, StringArray};
use arrow::datatypes::{DataType, Int64Type};
use datafusion::common::ScalarValue;
use datafusion::error::Result;
use datafusion::logical_expr::ColumnarValue;
use snowmock_core::SfError;

/// The type in which a function that takes a string reads an argument of type
/// `ty`. The engine casts the others to it, and [`crate::as_text`] gives those casts
/// the text of `::VARCHAR`. `None` for types that the caller rejects: the engine's
/// text of a timestamp with a zone isn't Snowflake's.
pub(crate) fn text_type(ty: &DataType) -> Option<DataType> {
    match ty {
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => Some(ty.clone()),
        DataType::Null | DataType::Boolean | DataType::Decimal128(..) | DataType::Date32 => {
            Some(DataType::Utf8)
        }
        DataType::Time64(_) => Some(DataType::Utf8),
        ty if ty.is_integer() || ty.is_floating() || is_ntz(ty) => Some(DataType::Utf8),
        _ => None,
    }
}

/// `000938` or `000939`: a call of `name` with `got` arguments, where the fewest or
/// most that it takes are `expected`.
pub(crate) fn arity(name: &str, expected: usize, got: usize) -> SfError {
    let (code, message) = if got < expected {
        let what = format!("not enough arguments for function [{name}], expected");
        ("000938", what)
    } else {
        let what = format!("too many arguments for function [{name}] expected");
        ("000939", what)
    };
    let message = format!(
        "SQL compilation error: error line 0 at position 0\n{message} {expected}, got {got}"
    );
    SfError::new(code, "22023", message)
}

/// A string argument.
#[derive(Debug)]
pub(crate) enum Texts {
    /// The same for every row.
    One(Option<String>),
    Many(StringArray),
}

impl Texts {
    pub(crate) fn new(value: &ColumnarValue) -> Result<Self> {
        let is_scalar = matches!(value, ColumnarValue::Scalar(_));
        let array = arrow::compute::cast(&value.to_array(1)?, &DataType::Utf8)?;
        let texts = array.as_string::<i32>();
        Ok(if is_scalar {
            Self::One(texts.is_valid(0).then(|| texts.value(0).to_string()))
        } else {
            Self::Many(texts.clone())
        })
    }

    pub(crate) fn get(&self, row: usize) -> Option<&str> {
        match self {
            Self::One(text) => text.as_deref(),
            Self::Many(texts) => texts.is_valid(row).then(|| texts.value(row)),
        }
    }
}

/// An integer argument, as [`crate::int_args`] passes it on.
#[derive(Debug)]
pub(crate) enum Integers {
    /// The same for every row.
    One(Option<i64>),
    Many(Int64Array),
}

impl Integers {
    pub(crate) fn new(value: &ColumnarValue) -> Result<Self> {
        let is_scalar = matches!(value, ColumnarValue::Scalar(_));
        let array = arrow::compute::cast(&value.to_array(1)?, &DataType::Int64)?;
        let integers = array.as_primitive::<Int64Type>();
        Ok(if is_scalar {
            Self::One(integers.is_valid(0).then(|| integers.value(0)))
        } else {
            Self::Many(integers.clone())
        })
    }

    pub(crate) fn get(&self, row: usize) -> Option<i64> {
        match self {
            Self::One(integer) => *integer,
            Self::Many(integers) => integers.is_valid(row).then(|| integers.value(row)),
        }
    }
}

/// The result that `build` makes for a number of rows: one if all arguments are
/// constants, which gives a constant.
pub(crate) fn result(
    args: &[ColumnarValue],
    rows: usize,
    build: impl FnOnce(usize) -> Result<ArrayRef>,
) -> Result<ColumnarValue> {
    if args.iter().all(|a| matches!(a, ColumnarValue::Scalar(_))) {
        let array = build(1)?;
        return Ok(ColumnarValue::Scalar(ScalarValue::try_from_array(
            &array, 0,
        )?));
    }
    Ok(ColumnarValue::Array(build(rows)?))
}
