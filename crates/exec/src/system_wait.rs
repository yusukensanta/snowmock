//! `SYSTEM$WAIT(<amount> [, <unit>])`: waits, and says how long (#1360).
//!
//! Recorded on Snowflake 2026-12-30: the unit is `SECONDS` unless given, one of those in
//! [`UNITS`] in upper case; a negative amount waits for nothing; a NULL fails with an
//! internal error, and an amount that isn't a whole number with `001015`.
//!
//! An async function, so that a cancel or a timeout drops the wait where it sleeps.

use std::sync::Arc;
use std::time::Duration;

use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::ScalarValue;
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::async_udf::{AsyncScalarUDF, AsyncScalarUDFImpl};
use datafusion::logical_expr::{
    ColumnarValue, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    TypeSignature, Volatility,
};
use snowmock_core::SfError;

use crate::args;

const NAME: &str = "system$wait";

/// Each unit and its nanoseconds.
const UNITS: [(&str, u64); 7] = [
    ("DAYS", 86_400_000_000_000),
    ("HOURS", 3_600_000_000_000),
    ("MINUTES", 60_000_000_000),
    ("SECONDS", 1_000_000_000),
    ("MILLISECONDS", 1_000_000),
    ("MICROSECONDS", 1_000),
    ("NANOSECONDS", 1),
];

pub(crate) fn function() -> ScalarUDF {
    AsyncScalarUDF::new(Arc::new(SystemWait {
        // Any count and type: what is wrong with them is said by the function itself.
        signature: Signature::one_of(
            vec![TypeSignature::Nullary, TypeSignature::VariadicAny],
            Volatility::Volatile,
        ),
    }))
    .into_scalar_udf()
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct SystemWait {
    signature: Signature,
}

fn failed(error: SfError) -> DataFusionError {
    DataFusionError::External(Box::new(error))
}

/// The text of the argument, which is the same for every row.
fn text(argument: &ColumnarValue) -> Result<String> {
    let value = match argument {
        ColumnarValue::Scalar(value) => value.clone(),
        ColumnarValue::Array(array) => ScalarValue::try_from_array(array, 0)?,
    };
    if value.is_null() {
        let error = SfError::new("000005", "XX000", "inputs may not be null");
        return Err(failed(error));
    }
    Ok(value.to_string())
}

/// The whole number that `written` is, as `1`, `-5`, `0.0` or `'1'` are.
fn whole(written: &str, is_text: bool) -> Result<i64> {
    let (integer, fraction) = written.split_once('.').unwrap_or((written, ""));
    match integer.parse() {
        Ok(n) if fraction.bytes().all(|b| b == b'0') => Ok(n),
        _ => {
            let found = if is_text {
                format!("TO_NUMBER('{written}', 18, 0)")
            } else {
                format!("CAST({written} AS NUMBER(18,0))")
            };
            Err(failed(SfError::new(
                "001015",
                "22023",
                format!(
                    "SQL compilation error:\nargument 0 to function SYSTEM$WAIT needs to be \
                     constant, found '{found}'"
                ),
            )))
        }
    }
}

impl ScalarUDFImpl for SystemWait {
    fn name(&self) -> &'static str {
        NAME
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        Ok(DataType::Utf8)
    }

    fn return_field_from_args(&self, call: ReturnFieldArgs) -> Result<FieldRef> {
        let got = call.arg_fields.len();
        if !(1..=2).contains(&got) {
            let expected = got.clamp(1, 2);
            return Err(failed(args::arity("SYSTEM$WAIT", expected, got)));
        }
        Ok(Arc::new(Field::new(NAME, DataType::Utf8, false)))
    }

    fn invoke_with_args(&self, _: ScalarFunctionArgs) -> Result<ColumnarValue> {
        Err(failed(SfError::not_supported("SYSTEM$WAIT here")))
    }
}

#[async_trait::async_trait]
impl AsyncScalarUDFImpl for SystemWait {
    async fn invoke_async_with_args(&self, call: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let Some(amount) = call.args.first() else {
            return Err(failed(args::arity("SYSTEM$WAIT", 1, 0)));
        };
        let is_text = amount.data_type().is_string();
        let unit = call.args.get(1).map(text).transpose()?;
        let amount = whole(&text(amount)?, is_text)?;
        let unit = unit.as_deref().unwrap_or("SECONDS");
        let Some((_, nanos)) = UNITS.iter().find(|(name, _)| *name == unit) else {
            // The message as Snowflake sends it, its unfilled places included.
            let message = format!(
                "SQL compilation error: error line {unit} at position {{1}}\n\nInvalid unit of \
                 time '{{2}}'.\nUse one of DAYS, HOURS, MINUTES, SECONDS, MILLISECONDS, \
                 MICROSECONDS, NANOSECONDS."
            );
            return Err(failed(SfError::new("002107", "42601", message)));
        };
        let wait = u64::try_from(amount).unwrap_or(0).saturating_mul(*nanos);
        tokio::time::sleep(Duration::from_nanos(wait)).await;
        let said = format!("waited {amount} {}", unit.to_ascii_lowercase());
        Ok(ColumnarValue::Scalar(ScalarValue::from(said)))
    }
}
