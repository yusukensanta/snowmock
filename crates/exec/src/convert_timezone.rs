//! `CONVERT_TIMEZONE`. Recorded on Snowflake 2026-12-26:
//!
//! - With three arguments, a wall clock in the first zone as the wall clock in the
//!   second, a `TIMESTAMP_NTZ(9)`. A `TIMESTAMP_LTZ` is its wall clock in the
//!   session's zone, and a string loses its offset. A `TIMESTAMP_TZ` is refused.
//! - With two, the instant with the offset of the zone, a `TIMESTAMP_TZ(9)`. A value
//!   without an offset is in the session's zone.
//! - A zone is a name of the tz database, in its case. Another one is `100094`, but
//!   only where a row has a timestamp.

use crate::typing::TypeOf as _;
use std::collections::BTreeMap;
use std::sync::Arc;

use arrow::array::timezone::Tz;
use arrow::array::{Array, ArrayRef, AsArray, StringArray, TimestampNanosecondArray};
use arrow::datatypes::{DataType, Field, FieldRef, TimeUnit, TimestampNanosecondType};
use datafusion::common::metadata::FieldMetadata;
use datafusion::common::{DFSchema, ScalarValue, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawScalarExpr};
use datafusion::logical_expr::{
    Cast, ColumnarValue, Expr, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl,
    Signature, TypeSignature, Volatility,
};
use snowmock_core::SfError;

use crate::date_trunc::{instant, local};
use crate::ltz::ltz_type;
use crate::mixed_bytes::{invalid_arguments, type_name, type_names};
use crate::now::SCALE;
use crate::timestamp_tz::{self, is_timestamp_tz};
use crate::variant;
use crate::week::sf;

const NAME: &str = "convert_timezone";
const MINUTE: i128 = 60_000_000_000;

/// The function to register in every engine session, so that the planner finds
/// it: it replaces every call.
pub(crate) fn function() -> ScalarUDF {
    let any_number = vec![TypeSignature::Nullary, TypeSignature::VariadicAny];
    udf(true, Signature::one_of(any_number, Volatility::Immutable))
}

fn udf(between: bool, signature: Signature) -> ScalarUDF {
    ScalarUDF::from(Convert { between, signature })
}

/// Plans the calls of `CONVERT_TIMEZONE`.
#[derive(Debug)]
pub(crate) struct Planner {
    /// `(from, to, TIMESTAMP_NTZ)`.
    between: Arc<ScalarUDF>,
    /// `(to, TIMESTAMP_LTZ or TIMESTAMP_TZ)`.
    into: Arc<ScalarUDF>,
}

impl Planner {
    pub(crate) fn new() -> Self {
        let fixed = |count| Signature::any(count, Volatility::Immutable);
        Self {
            between: Arc::new(udf(true, fixed(3))),
            into: Arc::new(udf(false, fixed(2))),
        }
    }
}

impl ExprPlanner for Planner {
    fn plan_scalar(
        &self,
        expr: RawScalarExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawScalarExpr>> {
        if expr.func.name() != NAME {
            return Ok(PlannerResult::Original(expr));
        }
        let mut args = expr.args;
        let between = match args.len() {
            2 => false,
            3 => true,
            got => return Err(wrong_number(got)),
        };
        let shown = type_names(&args, schema)?;
        let Some(value) = args.pop() else {
            return internal_err!("{NAME} without arguments");
        };
        let from = value.type_of(schema)?;
        let ntz = DataType::Timestamp(TimeUnit::Nanosecond, None);
        let (to, name) = if between {
            (ntz, "TIMESTAMP_NTZ(9)")
        } else {
            (ltz_type(), "TIMESTAMP_TZ(9)")
        };
        let value = match &from {
            DataType::Time64(_) => {
                let message = format!(
                    "SQL compilation error:\nincompatible types: [{}] and [{name}]",
                    type_name(&value, schema)?
                );
                return Err(sf(SfError::new("001010", "42846", message)));
            }
            ty if is_timestamp_tz(ty) && !between => value,
            ty if ty.is_null()
                || ty.is_string()
                || matches!(ty, DataType::Date32 | DataType::Timestamp(..))
                || variant::Kind::of(ty) == Some(variant::Kind::Variant) =>
            {
                Expr::Cast(Cast::new(Box::new(value), to))
            }
            _ => return Err(invalid_arguments("CONVERT_TIMEZONE", &shown)),
        };
        // A number is read as the name of a zone, too.
        let mut args = args
            .into_iter()
            .map(|zone| {
                Ok(if zone.type_of(schema)?.is_string() {
                    zone
                } else {
                    Expr::Cast(Cast::new(Box::new(zone), DataType::Utf8))
                })
            })
            .collect::<Result<Vec<_>>>()?;
        args.push(value);
        let udf = if between { &self.between } else { &self.into };
        Ok(PlannerResult::Planned(udf.call(args)))
    }
}

/// `000938` or `000939`: two or three arguments are right.
fn wrong_number(got: usize) -> DataFusionError {
    let (code, message) = if got < 2 {
        (
            "000938",
            format!("not enough arguments for function [CONVERT_TIMEZONE], expected 2, got {got}"),
        )
    } else {
        (
            "000939",
            format!("too many arguments for function [CONVERT_TIMEZONE] expected 3, got {got}"),
        )
    };
    sf(SfError::new(
        code,
        "22023",
        format!("SQL compilation error: error line 0 at position 0\n{message}"),
    ))
}

/// The zones named in a column, each looked up once while it stays the same.
struct Zones<'a> {
    names: &'a StringArray,
    last: Option<(&'a str, Tz)>,
}

impl<'a> Zones<'a> {
    fn new(names: &'a StringArray) -> Self {
        Self { names, last: None }
    }

    /// The zone of `row`, if it has a name.
    fn at(&mut self, row: usize) -> Result<Option<Tz>> {
        if self.names.is_null(row) {
            return Ok(None);
        }
        let name = self.names.value(row);
        if let Some((last, zone)) = self.last
            && last == name
        {
            return Ok(Some(zone));
        }
        // The engine's zones can be offsets as well.
        let zone = name
            .starts_with(|c: char| c.is_ascii_alphabetic())
            .then(|| name.parse::<Tz>().ok())
            .flatten()
            .ok_or_else(|| {
                sf(SfError::new(
                    "100094",
                    "22000",
                    format!("Unknown timezone: '{name}'"),
                ))
            })?;
        self.last = Some((name, zone));
        Ok(Some(zone))
    }
}

fn overflow() -> DataFusionError {
    sf(SfError::not_supported("a timestamp this far from 1970"))
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Convert {
    /// From one zone to another, and not from an instant.
    between: bool,
    signature: Signature,
}

impl ScalarUDFImpl for Convert {
    fn name(&self) -> &'static str {
        NAME
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        Ok(if self.between {
            DataType::Timestamp(TimeUnit::Nanosecond, None)
        } else {
            timestamp_tz::struct_type()
        })
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let nullable = args.arg_fields.iter().any(|f| f.is_nullable());
        let field = Field::new(self.name(), self.return_type(&[])?, nullable);
        let metadata: FieldMetadata = BTreeMap::from([(SCALE.to_string(), "9".to_string())]).into();
        Ok(Arc::new(metadata.add_to_field(field)))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let is_scalar = args
            .args
            .iter()
            .all(|a| matches!(a, ColumnarValue::Scalar(_)));
        let rows = if is_scalar { 1 } else { args.number_rows };
        let arrays = args
            .args
            .iter()
            .map(|a| a.to_array(rows))
            .collect::<Result<Vec<_>>>()?;
        let out = match (arrays.as_slice(), self.between) {
            ([from, to, value], true) => between(from, to, value)?,
            ([to, value], false) => into(to, value)?,
            _ => return internal_err!("{NAME} with {} arguments", arrays.len()),
        };
        Ok(if is_scalar {
            ColumnarValue::Scalar(ScalarValue::try_from_array(&out, 0)?)
        } else {
            ColumnarValue::Array(out)
        })
    }
}

/// The wall clocks of `values` in the zones `from`, as those in the zones `to`.
fn between(from: &ArrayRef, to: &ArrayRef, values: &ArrayRef) -> Result<ArrayRef> {
    let names = [text(from)?, text(to)?];
    let (mut from, mut to) = (Zones::new(&names[0]), Zones::new(&names[1]));
    let out = values
        .as_primitive::<TimestampNanosecondType>()
        .iter()
        .enumerate()
        .map(|(row, wall)| {
            let Some(wall) = wall else { return Ok(None) };
            // A NULL zone beside an unknown one gives NULL (recorded).
            if names.iter().any(|names| names.is_null(row)) {
                return Ok(None);
            }
            let (Some(from), Some(to)) = (from.at(row)?, to.at(row)?) else {
                return Ok(None);
            };
            let at = instant(wall.into(), Some(&from)).and_then(|at| i64::try_from(at).ok());
            let wall = at.and_then(|at| i64::try_from(local(at, Some(&to))?).ok());
            wall.ok_or_else(overflow).map(Some)
        })
        .collect::<Result<TimestampNanosecondArray>>()?;
    Ok(Arc::new(out))
}

/// The instants of `values` with their offsets in the zones `to`.
fn into(to: &ArrayRef, values: &ArrayRef) -> Result<ArrayRef> {
    let names = text(to)?;
    let mut to = Zones::new(&names);
    let instants = if is_timestamp_tz(values.data_type()) {
        values.as_struct().column(0)
    } else {
        values
    };
    let instants = instants.as_primitive::<TimestampNanosecondType>();
    let mut out = Vec::with_capacity(values.len());
    let mut offsets = Vec::with_capacity(values.len());
    for row in 0..values.len() {
        let zone = if values.is_valid(row) && instants.is_valid(row) {
            to.at(row)?
        } else {
            None
        };
        let Some(zone) = zone else {
            out.push(None);
            offsets.push(None);
            continue;
        };
        let at = instants.value(row);
        let wall = local(at, Some(&zone)).ok_or_else(overflow)?;
        out.push(Some(at));
        offsets.push(i16::try_from((wall - i128::from(at)) / MINUTE).ok());
    }
    timestamp_tz::column(out, offsets)
}

fn text(array: &ArrayRef) -> Result<StringArray> {
    let text = arrow::compute::cast(array, &DataType::Utf8)?;
    Ok(text.as_string::<i32>().clone())
}
