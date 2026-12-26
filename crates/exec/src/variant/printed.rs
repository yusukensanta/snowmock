//! The dates, times, timestamps and bytes in a `VARIANT` as text in the session's
//! output formats.
//!
//! Such a value keeps its type until it becomes text: in a cast to `VARCHAR`,
//! in `TO_JSON`, as the argument of a function of strings, beside a string in
//! a comparison, and in the result that a client gets, also deep in an array
//! or object (recorded 2026-12-26). There it is replaced by the string in the
//! session's format before the function sees it. With the default formats
//! nothing is replaced, and [`Json`] prints the value itself.

use std::sync::Arc;

use arrow::array::timezone::Tz;
use arrow::array::{Array, ArrayRef, AsArray};
use arrow::datatypes::{DataType, FieldRef};
use datafusion::common::DFSchema;
use datafusion::error::Result;
use datafusion::logical_expr::expr::ScalarFunction;
use datafusion::logical_expr::{
    ColumnarValue, Expr, ExprSchemable, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF,
    ScalarUDFImpl, Signature, Volatility,
};
use snowmock_core::SfResult;

use super::json::{self, Json};
use super::typed::Typed;
use super::{Kind, arrays, functions, text_at};
use crate::encodings::to_base64;
use crate::format_funcs;
use crate::session_formats::SessionFormats;

impl Json {
    /// The value with the dates, times, timestamps and bytes in it that have an
    /// output format in `formats` as strings, a `TIMESTAMP_LTZ` in `zone`, the
    /// time zone of the session that reads it.
    pub(super) fn printed(mut self, formats: &SessionFormats, zone: Tz) -> SfResult<Self> {
        self.show_in(zone);
        self.formatted(formats)
    }

    fn formatted(self, formats: &SessionFormats) -> SfResult<Self> {
        Ok(match self {
            Self::Typed(Typed::Binary(bytes)) if formats.base64() => {
                Self::String(to_base64(&bytes))
            }
            Self::Typed(value) => match formats.output_typed(&value) {
                // The scale of the type that it came from isn't kept.
                Some(format) => Self::String(format_funcs::write_typed(&value, format, 9)?),
                None => Self::Typed(value),
            },
            Self::Array(items) => Self::Array(
                items
                    .into_iter()
                    .map(|v| v.formatted(formats))
                    .collect::<SfResult<_>>()?,
            ),
            Self::Object(pairs) => Self::Object(
                pairs
                    .into_iter()
                    .map(|(key, v)| Ok((key, v.formatted(formats)?)))
                    .collect::<SfResult<_>>()?,
            ),
            other => other,
        })
    }
}

/// `array` with its values [printed](Json::printed), if it is semi-structured.
pub(crate) fn printed_column(
    array: &ArrayRef,
    formats: &SessionFormats,
    zone: Tz,
) -> SfResult<ArrayRef> {
    let Some(kind) = Kind::of(array.data_type()).filter(|_| formats.writes()) else {
        return Ok(Arc::clone(array));
    };
    let column = array.as_struct();
    let texts = (0..array.len()).map(|i| {
        text_at(column, i)
            .map(|text| Ok(json::read(text)?.printed(formats, zone)?.stored()))
            .transpose()
    });
    Ok(kind.column(texts.collect::<SfResult<_>>()?))
}

/// Has the semi-structured arguments that `call` writes as text printed in
/// `formats` first, a `TIMESTAMP_LTZ` in `time_zone`, and the dates and times
/// among them `written` in the same.
/// Whether there are any.
pub(crate) fn print_arguments(
    call: &mut ScalarFunction,
    schema: &DFSchema,
    (formats, time_zone): (&SessionFormats, &str),
    written: impl Fn(&Expr) -> Result<Option<Expr>>,
) -> Result<bool> {
    let places: Vec<usize> = match call.func.name() {
        // The keys are the first array's.
        "array_to_string" => vec![0, 1],
        "arrays_to_object" => vec![0],
        name if functions::writes_text(name, &call.args) => vec![0],
        name => arrays::text_places(name).collect(),
    };
    let mut any = false;
    for place in places {
        let Some(arg) = call.args.get_mut(place) else {
            continue;
        };
        if Kind::of(&arg.get_type(schema)?).is_some() {
            let printed = ScalarUDF::from(Printed {
                formats: formats.clone(),
                time_zone: time_zone.to_string(),
                signature: Signature::any(1, Volatility::Immutable),
            });
            *arg = Arc::new(printed).call(vec![std::mem::take(arg)]);
            any = true;
        } else if let Some(text) = written(arg)? {
            *arg = text;
            any = true;
        }
    }
    Ok(any)
}

/// The engine function behind [`print_arguments`].
#[derive(Debug, PartialEq, Eq, Hash)]
struct Printed {
    formats: SessionFormats,
    time_zone: String,
    signature: Signature,
}

impl ScalarUDFImpl for Printed {
    fn name(&self) -> &'static str {
        "snowmock_variant_printed"
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, args: &[DataType]) -> Result<DataType> {
        Ok(args[0].clone())
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        Ok(Arc::clone(&args.arg_fields[0]))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let array = args.args[0].to_array(args.number_rows)?;
        let zone = crate::ltz::zone(&self.time_zone)?;
        printed_column(&array, &self.formats, zone)
            .map(ColumnarValue::Array)
            .map_err(functions::sf)
    }
}
