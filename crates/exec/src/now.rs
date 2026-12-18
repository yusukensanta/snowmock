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
//! - `CURRENT_TIME` (alias `LOCALTIME`): the wall-clock time of day in the
//!   session's time zone as `TIME`, with an optional precision like
//!   `CURRENT_TIMESTAMP`'s.
//! - `CURRENT_DATE`: the date in the session's time zone as `DATE`, no
//!   argument.
//!
//! Arrow timestamps and times carry no scale, so the scale rides in the
//! result field's metadata under [`SCALE`]; aliases and subqueries keep it.
//! Errors are [`SfError`]s wrapped in the engine's error, so the codes reach
//! the client unchanged.

use std::collections::BTreeMap;
use std::sync::Arc;

use arrow::array::timezone::Tz;
use arrow::datatypes::{DataType, Field, FieldRef, TimeUnit, TimestampNanosecondType};
use arrow::temporal_conversions::{as_datetime_with_timezone, time_to_time64ns};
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

/// Result-field metadata key holding a current-time function's scale, a
/// `TIME(n)` cast's ([`crate::time_scale`]) or a table column's declared one
/// ([`crate::widths`]).
pub(crate) const SCALE: &str = "snowmock.scale";

/// Result-field metadata key holding a cast to `TIMESTAMP_NTZ(n)`'s scale
/// ([`crate::timestamp_scale`]). It is separate from [`SCALE`] because the
/// engine copies metadata through a cast: `current_timestamp(3)::timestamp`
/// carries `SCALE` 3 but is `TIMESTAMP_NTZ(9)`.
pub(crate) const NTZ_SCALE: &str = "snowmock.ntz_scale";

/// The functions to register in an engine session whose time zone is
/// `time_zone` (a tz database name).
pub(crate) fn functions(time_zone: &str) -> Vec<ScalarUDF> {
    [
        Now::new(
            "current_timestamp",
            &["now", "localtimestamp"],
            Returns::Instant,
            true,
        ),
        Now::new("getdate", &[], Returns::Instant, false),
        Now::new("systimestamp", &[], Returns::Instant, false),
        Now::new("sysdate", &[], Returns::UtcWall, false),
        Now::new(
            "current_time",
            &["localtime"],
            Returns::LocalTime(Arc::from(time_zone)),
            true,
        ),
        Now::new(
            "current_date",
            &[],
            Returns::LocalDate(Arc::from(time_zone)),
            false,
        ),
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
/// Only `CURRENT_TIMESTAMP(p)`, `CURRENT_TIME(p)` and a cast to `TIME(p)` or
/// a timestamp type set one other than 9. The engine copies field metadata
/// through a cast, so the scale applies to the types of those results alone:
/// `current_timestamp(3)::timestamp` is `TIMESTAMP_NTZ(9)` on Snowflake, not
/// `(3)`, and a cast to a timestamp or `TIME` type sets its own scale
/// ([`crate::timestamp_scale`], [`crate::time_scale`]).
pub(crate) fn with_scale(ty: SfType, field: &Field) -> SfType {
    match (ty, field.metadata().get(SCALE).and_then(|s| s.parse().ok())) {
        (SfType::TimestampLtz { .. }, Some(scale)) => SfType::TimestampLtz { scale },
        (SfType::TimestampTz { .. }, Some(scale)) => SfType::TimestampTz { scale },
        (ty @ SfType::TimestampNtz { .. }, _) => {
            match field.metadata().get(NTZ_SCALE).and_then(|s| s.parse().ok()) {
                Some(scale) => SfType::TimestampNtz { scale },
                None => ty,
            }
        }
        (SfType::Time { .. }, Some(scale)) => SfType::Time { scale },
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

/// What a current-time function gives for the start instant.
#[derive(Debug, PartialEq, Eq, Hash)]
enum Returns {
    /// The instant, as `TIMESTAMP_LTZ` (an Arrow timestamp in UTC).
    Instant,
    /// The UTC wall-clock time, as `TIMESTAMP_NTZ`.
    UtcWall,
    /// The wall-clock time of day in this tz database zone, as `TIME`.
    LocalTime(Arc<str>),
    /// The date in this tz database zone, as `DATE`.
    LocalDate(Arc<str>),
}

impl Returns {
    fn data_type(&self) -> DataType {
        match self {
            Self::Instant => DataType::Timestamp(TimeUnit::Nanosecond, Some(Arc::from("UTC"))),
            Self::UtcWall => DataType::Timestamp(TimeUnit::Nanosecond, None),
            Self::LocalTime(_) => DataType::Time64(TimeUnit::Nanosecond),
            Self::LocalDate(_) => DataType::Date32,
        }
    }

    /// The value at `start`, in nanoseconds since the epoch (NULL when the
    /// instant does not fit).
    ///
    /// The zone of a local result is looked up here and when planning
    /// ([`Returns::zone`]).
    fn value(&self, start: Option<i64>) -> Result<ScalarValue, SfError> {
        Ok(match self {
            Self::Instant => ScalarValue::TimestampNanosecond(start, Some("UTC".into())),
            Self::UtcWall => ScalarValue::TimestampNanosecond(start, None),
            Self::LocalTime(zone) => {
                let tz = time_zone(zone)?;
                ScalarValue::Time64Nanosecond(
                    start
                        .and_then(|n| as_datetime_with_timezone::<TimestampNanosecondType>(n, tz))
                        .map(|local| time_to_time64ns(local.time())),
                )
            }
            Self::LocalDate(zone) => {
                let tz = time_zone(zone)?;
                ScalarValue::Date32(
                    start
                        .and_then(|n| as_datetime_with_timezone::<TimestampNanosecondType>(n, tz))
                        .and_then(|local| {
                            let days = local.naive_local().and_utc().timestamp().div_euclid(86_400);
                            i32::try_from(days).ok()
                        }),
                )
            }
        })
    }

    /// How a scale argument is named in errors: the function (the same for
    /// an alias, as in Snowflake), and the error for one outside 0-9.
    fn scale_error(&self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::Instant | Self::UtcWall => ("CURRENT_TIMESTAMP", "001813", "timestamp"),
            Self::LocalTime(_) => ("CURRENT_TIME", "001815", "time"),
            // Takes no argument, so this is never used.
            Self::LocalDate(_) => ("CURRENT_DATE", "001815", "date"),
        }
    }

    /// The session zone a local result is taken in.
    fn zone(&self) -> Option<&str> {
        match self {
            Self::LocalTime(zone) | Self::LocalDate(zone) => Some(zone),
            Self::Instant | Self::UtcWall => None,
        }
    }
}

/// The zone named `name`. Every session's `TIMEZONE` was checked against the
/// tz database when it was set, so failing here means the engine's copy of
/// the database lacks a name the catalog's has.
fn time_zone(name: &str) -> Result<Tz, SfError> {
    name.parse()
        .map_err(|e| SfError::internal(format!("time zone {name}: {e}")))
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Now {
    name: &'static str,
    aliases: Vec<String>,
    returns: Returns,
    /// Whether an optional precision argument is allowed.
    takes_scale: bool,
    signature: Signature,
}

impl Now {
    fn new(name: &'static str, aliases: &[&str], returns: Returns, takes_scale: bool) -> Self {
        Self {
            name,
            aliases: aliases.iter().map(ToString::to_string).collect(),
            returns,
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
            [arg] if self.takes_scale => scale_arg(*arg, &self.returns),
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
fn scale_arg(arg: Option<&ScalarValue>, returns: &Returns) -> Result<u8, SfError> {
    let (function, out_of_range, kind) = returns.scale_error();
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
        SfError::new(
            "001046",
            "22023",
            format!(
                "SQL compilation error:\nInvalid value for function '{function}', parameter 1: must be an integer constant"
            ),
        )
    })?;
    u8::try_from(whole)
        .ok()
        .filter(|s| *s <= 9)
        .ok_or_else(|| {
            SfError::new(
                out_of_range,
                "42601",
                format!(
                    "SQL compilation error: error line 0 at position 0\nInvalid {kind} scale: {whole}. Must be between 0 and 9."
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
        let scale = self.scale(args.scalar_arguments).map_err(external)?;
        if let Some(zone) = self.returns.zone() {
            // Fail at planning, before anything runs.
            time_zone(zone).map_err(external)?;
        }
        let field = Field::new(self.name, self.returns.data_type(), false);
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
            Some(Expr::Literal(v, _)) => scale_arg(Some(v), &self.returns).unwrap_or(9),
            _ => 9,
        };
        Ok(ExprSimplifyResult::Simplified(Expr::Literal(
            self.returns
                .value(start.timestamp_nanos_opt())
                .map_err(external)?,
            Some(Self::metadata(scale)),
        )))
    }
}

fn external(e: SfError) -> DataFusionError {
    DataFusionError::External(Box::new(e))
}
