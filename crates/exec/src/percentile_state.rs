//! The state that `APPROX_PERCENTILE_ACCUMULATE` and `_COMBINE` give, an
//! `OBJECT` of values each with its weight, and `APPROX_PERCENTILE_ESTIMATE`,
//! which reads one (recorded on Snowflake 2026-12-28, #1199). snowmock keeps
//! every value, with the weight 1: Snowflake's t-digest merges values when
//! there are many.

use arrow::array::{Array, AsArray, Float64Array, StringArray};
use arrow::datatypes::DataType;
use datafusion::common::{ScalarValue, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::{
    ColumnarValue, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, Volatility,
};
use snowmock_core::SfError;

use crate::bitwise;
use crate::summaries::{between, fraction};
use crate::variant::Kind as Semi;
use crate::variant::json::{self, Json, Number};

pub(crate) const ESTIMATE: &str = "approx_percentile_estimate";

/// The state of `values`, which are in order.
pub(crate) fn state(values: &[f64]) -> Result<ScalarValue> {
    let pairs = values.iter().flat_map(|v| {
        let number = |v| Json::Number(Number::Double(v));
        [number(*v), number(1.0)]
    });
    let object = Json::Object(vec![
        ("state".to_string(), Json::Array(pairs.collect())),
        ("type".to_string(), Json::String("tdigest".to_string())),
        (
            "version".to_string(),
            Json::Number(Number::Fixed {
                unscaled: 1,
                scale: 0,
            }),
        ),
    ]);
    let column = Semi::Object.column(StringArray::from(vec![object.stored()]));
    ScalarValue::try_from_array(&column, 0)
}

/// `100050`: a value that is no state.
fn no_state() -> DataFusionError {
    let message = "First argument of the function must be an object which maps the key 'state' \
                   to an array";
    DataFusionError::External(Box::new(SfError::new("100050", "22023", message)))
}

fn number(value: &Json) -> Result<f64> {
    match value {
        Json::Number(Number::Double(v)) => Ok(*v),
        #[allow(clippy::cast_precision_loss)]
        Json::Number(Number::Fixed { unscaled, scale }) => {
            Ok(*unscaled as f64 / 10f64.powi(i32::from(*scale)))
        }
        _ => Err(no_state()),
    }
}

/// The values of the state that is written as `text`.
pub(crate) fn values(text: &str) -> Result<Vec<f64>> {
    let entries = match json::read(text).map_err(crate::int_args::sf)? {
        // As SQL NULL: a state of no values.
        Json::Null => return Ok(Vec::new()),
        Json::Object(entries) => entries,
        _ => return Err(no_state()),
    };
    let Some((_, Json::Array(pairs))) = entries.iter().find(|(key, _)| key == "state") else {
        return Err(no_state());
    };
    let (pairs, rest) = pairs.as_chunks::<2>();
    if !rest.is_empty() {
        return Err(no_state());
    }
    pairs
        .iter()
        .map(|[value, weight]| {
            // A weight other than 1 is in states of Snowflake's alone, and its
            // estimate from them isn't known.
            #[allow(clippy::float_cmp)]
            if number(weight)? != 1.0 {
                let what = "a percentile state with a weight other than 1";
                return Err(crate::int_args::sf(SfError::not_supported(what)));
            }
            number(value)
        })
        .collect()
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Estimate {
    signature: Signature,
}

/// `APPROX_PERCENTILE_ESTIMATE`, to register.
pub(crate) fn function() -> ScalarUDF {
    ScalarUDF::from(Estimate {
        signature: Signature::user_defined(Volatility::Immutable),
    })
}

impl ScalarUDFImpl for Estimate {
    fn name(&self) -> &'static str {
        ESTIMATE
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn coerce_types(&self, types: &[DataType]) -> Result<Vec<DataType>> {
        Ok(types.to_vec())
    }

    fn return_type(&self, types: &[DataType]) -> Result<DataType> {
        let name = ESTIMATE.to_ascii_uppercase();
        let [state, at] = types else {
            return Err(crate::int_args::sf(crate::args::arity(
                &name,
                2,
                types.len(),
            )));
        };
        let reads = matches!(Semi::of(state), Some(Semi::Object | Semi::Variant))
            || *state == DataType::Null;
        if reads && (bitwise::is_number(at) || *at == DataType::Null) {
            return Ok(DataType::Float64);
        }
        let types: Vec<_> = types
            .iter()
            .map(|t| crate::sf_type_of(t).map_or_else(|_| t.to_string(), |t| t.to_string()))
            .collect();
        let message = format!(
            "SQL compilation error: error line 0 at position 0\nInvalid argument types for \
             function '{name}': ({})",
            types.join(", ")
        );
        Err(DataFusionError::External(Box::new(SfError::new(
            "001044", "42P13", message,
        ))))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let [state, at] = args.args.as_slice() else {
            return internal_err!("{ESTIMATE} takes two arguments");
        };
        let name = ESTIMATE.to_ascii_uppercase();
        let ColumnarValue::Scalar(at) = at else {
            let found = args.arg_fields[1].name().to_ascii_uppercase();
            let message = format!(
                "SQL compilation error:\nargument 2 to function {name} needs to be constant, \
                 found '{found}'"
            );
            return Err(DataFusionError::External(Box::new(SfError::new(
                "001015", "22023", message,
            ))));
        };
        let at = fraction(at, &name)?;
        let states = state.to_array(args.number_rows)?;
        let mut estimates = Vec::with_capacity(states.len());
        for row in 0..states.len() {
            estimates.push(
                if states.is_null(row) || *states.data_type() == DataType::Null {
                    None
                } else if let Some(texts) = states.as_struct_opt() {
                    let text = texts.column(0).as_string::<i32>().value(row);
                    between(&values(text)?, at)
                } else {
                    return internal_err!("{ESTIMATE} of {}", states.data_type());
                },
            );
        }
        Ok(ColumnarValue::Array(std::sync::Arc::new(
            Float64Array::from(estimates),
        )))
    }
}
