//! PROTOTYPE for the ADR on wide timestamps (#973), `TIMESTAMP_NTZ` only: nanoseconds as
//! 16 bytes, most significant first and with the sign bit flipped, so that bytes compare as
//! the numbers do.
#![allow(clippy::pedantic, missing_docs)]

use std::collections::BTreeMap;
use std::sync::Arc;

use arrow::array::{Array, ArrayRef, AsArray, FixedSizeBinaryArray, FixedSizeBinaryBuilder};
use arrow::compute::cast;
use arrow::datatypes::{DataType, Date32Type, Field, FieldRef, TimeUnit, TimestampNanosecondType};
use datafusion::common::metadata::FieldMetadata;
use datafusion::common::{ScalarValue, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::{
    ColumnarValue, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    Volatility,
};
use snowmock_core::SfError;
pub(crate) use snowmock_storage::wide::{decode, encode};

use crate::detect;
use crate::now::{NTZ_SCALE, SCALE};

pub(crate) const NTZ: DataType = DataType::FixedSizeBinary(16);

pub(crate) fn column(values: impl Iterator<Item = Option<i128>>) -> ArrayRef {
    let mut out = FixedSizeBinaryBuilder::new(16);
    for v in values {
        match v {
            Some(v) => out.append_value(encode(v)).unwrap_or(()),
            None => out.append_null(),
        }
    }
    Arc::new(out.finish())
}

pub(crate) fn value(array: &FixedSizeBinaryArray, i: usize) -> i128 {
    decode(array.value(i))
}

/// Text, dates and timestamps of 64 bits as the wide type, cut to `step` nanoseconds.
pub(crate) fn from_array(array: &ArrayRef, step: i128) -> Result<ArrayRef> {
    let cut = |v: i128| v.div_euclid(step) * step;
    Ok(match array.data_type() {
        t if *t == NTZ && step == 1 => Arc::clone(array),
        t if *t == NTZ => {
            let a = array.as_fixed_size_binary();
            column(a.iter().map(|v| v.map(|v| cut(decode(v)))))
        }
        DataType::Date32 => column(
            array
                .as_primitive::<Date32Type>()
                .iter()
                .map(|d| d.map(|d| i128::from(d) * 86_400_000_000_000)),
        ),
        DataType::Timestamp(TimeUnit::Nanosecond, None) => column(
            array
                .as_primitive::<TimestampNanosecondType>()
                .iter()
                .map(|v| v.map(|v| cut(v.into()))),
        ),
        DataType::Null => column((0..array.len()).map(|_| None)),
        t if t.is_string() => {
            let text = cast(array, &DataType::Utf8)?;
            let read = text
                .as_string::<i32>()
                .iter()
                .map(|t| {
                    t.map(|t| {
                        detect::timestamp(t).map(|(v, _)| cut(v)).ok_or_else(|| {
                            DataFusionError::External(Box::new(SfError::new(
                                "100035",
                                "22007",
                                format!("Timestamp '{t}' is not recognized"),
                            )))
                        })
                    })
                    .transpose()
                })
                .collect::<Result<Vec<_>>>()?;
            column(read.into_iter())
        }
        other => {
            return Err(DataFusionError::External(Box::new(SfError::not_supported(
                format!("prototype: a cast of {other} to a wide timestamp"),
            ))));
        }
    })
}

pub(crate) fn function() -> ScalarUDF {
    ScalarUDF::from(Wide {
        signature: Signature::any(2, Volatility::Immutable),
    })
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Wide {
    signature: Signature,
}

fn scale(arg: Option<&ScalarValue>) -> Result<u32> {
    match arg {
        Some(ScalarValue::Int64(Some(n))) => Ok(u32::try_from(*n).unwrap_or(9).min(9)),
        _ => internal_err!("a constant scale"),
    }
}

impl ScalarUDFImpl for Wide {
    fn name(&self) -> &str {
        "snowmock_wide_ntz"
    }
    fn signature(&self) -> &Signature {
        &self.signature
    }
    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        Ok(NTZ)
    }
    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let scale = scale(args.scalar_arguments.get(1).copied().flatten())?.to_string();
        let metadata: FieldMetadata = BTreeMap::from([
            (SCALE.to_string(), scale.clone()),
            (NTZ_SCALE.to_string(), scale),
        ])
        .into();
        let nullable = args.arg_fields[0].is_nullable();
        Ok(Arc::new(metadata.add_to_field(Field::new(
            self.name(),
            NTZ,
            nullable,
        ))))
    }
    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let ColumnarValue::Scalar(n) = &args.args[1] else {
            return internal_err!("a constant scale");
        };
        let step = 10_i128.pow(9 - scale(Some(n))?);
        let is_scalar = matches!(args.args[0], ColumnarValue::Scalar(_));
        let array = args.args[0].to_array(if is_scalar { 1 } else { args.number_rows })?;
        let out = from_array(&array, step)?;
        Ok(if is_scalar {
            ColumnarValue::Scalar(ScalarValue::try_from_array(&out, 0)?)
        } else {
            ColumnarValue::Array(out)
        })
    }
}

/// `DataType::is_binary` without the timestamps, which are bytes to the engine.
pub(crate) trait Bytes {
    fn is_bytes(&self) -> bool;
}

impl Bytes for DataType {
    fn is_bytes(&self) -> bool {
        self.is_binary() && *self != NTZ
    }
}

/// Refuses each cast of a timestamp to bytes, which the engine adds where it takes one
/// for a `BINARY`.
#[derive(Debug)]
pub(crate) struct NoBytes;

impl datafusion::optimizer::AnalyzerRule for NoBytes {
    fn name(&self) -> &str {
        "snowmock_no_timestamp_as_bytes"
    }
    fn analyze(
        &self,
        plan: datafusion::logical_expr::LogicalPlan,
        _: &datafusion::common::config::ConfigOptions,
    ) -> Result<datafusion::logical_expr::LogicalPlan> {
        use crate::typing::TypeOf as _;
        use datafusion::common::tree_node::{TreeNode, TreeNodeRecursion};
        use datafusion::logical_expr::Expr;
        plan.apply_with_subqueries(|node| {
            let schema = crate::ltz::input_schema(node)?;
            node.apply_expressions(|e| {
                e.apply(|e| {
                    let (from, to) = match e {
                        Expr::Cast(c) => (&c.expr, c.field.data_type()),
                        Expr::TryCast(c) => (&c.expr, c.field.data_type()),
                        _ => return Ok(TreeNodeRecursion::Continue),
                    };
                    if to.is_bytes() && from.type_of(&schema)? == NTZ {
                        return Err(DataFusionError::External(Box::new(SfError::not_supported(
                            "a timestamp as a BINARY",
                        ))));
                    }
                    Ok(TreeNodeRecursion::Continue)
                })
            })
        })?;
        Ok(plan)
    }
}
