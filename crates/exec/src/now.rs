//! Snowflake's current-time functions, as engine functions.
//!
//! Every one is the statement's start instant (one value per statement, like
//! the engine's own `now()`), folded to a literal at planning. What differs is
//! the type:
//!
//! - `CURRENT_TIMESTAMP` (alias `LOCALTIMESTAMP`, and the engine's `now`):
//!   `TIMESTAMP_LTZ`, with an optional fractional-seconds precision 0-9 that
//!   must be an integer constant. The precision is the type's only: Snowflake
//!   keeps the value and the column's scale decides how many digits a client
//!   sees.
//! - `GETDATE`, `SYSTIMESTAMP`: `TIMESTAMP_LTZ(9)`, no argument.
//! - `SYSDATE`: the UTC wall time as `TIMESTAMP_NTZ(9)`, no argument.
//!
//! Arrow timestamps carry no scale, so the scale rides in the result
//! field's metadata under [`SCALE`]; aliases and subqueries keep it.
//! Errors are [`SfError`]s wrapped in the engine's error, so the codes reach
//! the client unchanged.

use std::collections::BTreeMap;
use std::sync::Arc;

use arrow::datatypes::{DataType, Field, FieldRef, TimeUnit};
use datafusion::common::ScalarValue;
use datafusion::common::internal_err;
use datafusion::common::metadata::FieldMetadata;
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::simplify::{ExprSimplifyResult, SimplifyContext};
use datafusion::logical_expr::{
    ColumnarValue, Expr, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    TypeSignature, Volatility,
};
use snowmock_core::{SfError, SfType};

/// Result-field metadata key holding a current-time function's scale.
const SCALE: &str = "snowmock.scale";

/// The functions to register in every engine session.
pub(crate) fn functions() -> Vec<ScalarUDF> {
    let utc: Option<Arc<str>> = Some(Arc::from("UTC"));
    [
        Now::new(
            "current_timestamp",
            &["now", "localtimestamp"],
            utc.clone(),
            true,
        ),
        Now::new("getdate", &[], utc.clone(), false),
        Now::new("systimestamp", &[], utc, false),
        Now::new("sysdate", &[], None, false),
    ]
    .into_iter()
    .map(ScalarUDF::from)
    .collect()
}

/// Whether `field` is (derived from) a current-time function's result.
pub(crate) fn is_current_time(field: &Field) -> bool {
    field.metadata().contains_key(SCALE)
}

/// `ty` with the scale `field`'s metadata records, if it has one.
///
/// Only `CURRENT_TIMESTAMP(p)` sets one other than 9, and its result is
/// `TIMESTAMP_LTZ`.
/// The engine copies field metadata through a cast, so the scale applies to
/// `TIMESTAMP_LTZ` alone: `current_timestamp(3)::timestamp` is
/// `TIMESTAMP_NTZ(9)` on Snowflake, not `(3)`.
pub(crate) fn with_scale(ty: SfType, field: &Field) -> SfType {
    match (ty, field.metadata().get(SCALE).and_then(|s| s.parse().ok())) {
        (SfType::TimestampLtz { .. }, Some(scale)) => SfType::TimestampLtz { scale },
        (other, _) => other,
    }
}

/// The [`SfError`] behind an engine error, if one of our functions raised it.
pub(crate) fn sf_cause(e: &DataFusionError) -> Option<&SfError> {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(e);
    while let Some(err) = cur {
        if let Some(sf) = err.downcast_ref::<SfError>() {
            return Some(sf);
        }
        cur = err.source();
    }
    None
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Now {
    name: &'static str,
    aliases: Vec<String>,
    /// `Some("UTC")` for an instant (`TIMESTAMP_LTZ`), `None` for UTC wall
    /// time (`TIMESTAMP_NTZ`).
    zone: Option<Arc<str>>,
    /// Whether an optional precision argument is allowed.
    takes_scale: bool,
    signature: Signature,
}

impl Now {
    fn new(
        name: &'static str,
        aliases: &[&str],
        zone: Option<Arc<str>>,
        takes_scale: bool,
    ) -> Self {
        Self {
            name,
            aliases: aliases.iter().map(ToString::to_string).collect(),
            zone,
            takes_scale,
            // Arity and argument checks happen in `return_field_from_args`,
            // so they fail with Snowflake's codes.
            signature: Signature::one_of(
                vec![TypeSignature::Nullary, TypeSignature::VariadicAny],
                Volatility::Stable,
            ),
        }
    }

    /// The scale a call with these arguments has.
    fn scale(&self, args: &[Option<&ScalarValue>]) -> Result<u8, SfError> {
        match args {
            [] => Ok(9),
            [arg] if self.takes_scale => scale_arg(*arg),
            _ => Err(SfError::new(
                "000939",
                "22023",
                format!(
                    "SQL compilation error: error line 0 at position 0\ntoo many arguments for function [{}] expected {}, got {}",
                    self.name.to_ascii_uppercase(),
                    u8::from(self.takes_scale),
                    args.len()
                ),
            )),
        }
    }

    /// Every result carries its scale, 9 included, so it is never taken for
    /// a table column of the same name and type.
    fn metadata(scale: u8) -> FieldMetadata {
        BTreeMap::from([(SCALE.to_string(), scale.to_string())]).into()
    }
}

/// The precision argument: an integer constant from 0 to 9. A whole number
/// written as a decimal (`3.0`) counts, as in Snowflake.
fn scale_arg(arg: Option<&ScalarValue>) -> Result<u8, SfError> {
    // Whole if it survives a round trip through a 38-digit integer, so
    // `3.0` counts and `3.5` does not.
    let whole = arg
        .filter(|v| v.data_type().is_numeric() && !v.is_null())
        .and_then(|v| {
            let int = v.cast_to(&DataType::Decimal128(38, 0)).ok()?;
            (int.cast_to(&v.data_type()).ok()? == *v).then_some(int)
        })
        .and_then(|int| match int {
            ScalarValue::Decimal128(Some(i), _, _) => Some(i),
            _ => None,
        });
    let whole = whole.ok_or_else(|| {
            // Named CURRENT_TIMESTAMP for its alias too, as in Snowflake.
            SfError::new(
                "001046",
                "22023",
                "SQL compilation error:\nInvalid value for function 'CURRENT_TIMESTAMP', parameter 1: must be an integer constant",
            )
        })?;
    u8::try_from(whole)
        .ok()
        .filter(|s| *s <= 9)
        .ok_or_else(|| {
            SfError::new(
                "001813",
                "42601",
                format!(
                    "SQL compilation error: error line 0 at position 0\nInvalid timestamp scale: {whole}. Must be between 0 and 9."
                ),
            )
        })
}

impl ScalarUDFImpl for Now {
    fn name(&self) -> &str {
        self.name
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn aliases(&self) -> &[String] {
        &self.aliases
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let scale = self
            .scale(args.scalar_arguments)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let field = Field::new(
            self.name,
            DataType::Timestamp(TimeUnit::Nanosecond, self.zone.clone()),
            false,
        );
        Ok(Arc::new(Self::metadata(scale).add_to_field(field)))
    }

    fn invoke_with_args(&self, _args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        internal_err!("{} is folded to a literal at planning", self.name)
    }

    fn simplify(&self, args: Vec<Expr>, info: &SimplifyContext) -> Result<ExprSimplifyResult> {
        let Some(start) = info.query_execution_start_time() else {
            return Ok(ExprSimplifyResult::Original(args));
        };
        // Arguments were checked at planning; the literal keeps the scale so
        // the plan's schema does not change.
        let scale = match args.first() {
            Some(Expr::Literal(v, _)) => scale_arg(Some(v)).unwrap_or(9),
            _ => 9,
        };
        Ok(ExprSimplifyResult::Simplified(Expr::Literal(
            ScalarValue::TimestampNanosecond(start.timestamp_nanos_opt(), self.zone.clone()),
            Some(Self::metadata(scale)),
        )))
    }
}
