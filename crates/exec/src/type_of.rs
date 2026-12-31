//! `SYSTEM$TYPEOF(<expr>)`: the type of an expression (#930).
//!
//! Snowflake writes behind the type how it stores the values, as in
//! `NUMBER(10,2)[SB2]`, and for a number that depends on the values it holds.
//! snowmock stores nothing the way Snowflake does, so it writes that only where
//! the type decides it there: `[LOB]` and `[DOUBLE]` (recorded 2026-12-27), and
//! the `[SBn]` of dates, times and timestamps (recorded 2026-12-30).

use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::ScalarValue;
use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::{
    ColumnarValue, Expr, ExprSchemable, LogicalPlan, ReturnFieldArgs, ScalarFunctionArgs,
    ScalarUDF, ScalarUDFImpl, Signature, Volatility, lit,
};
use snowmock_core::SfType;

use crate::{args, literal, now, outer_refs, sf_type_of, sized, whole_counts};

pub(crate) const NAME: &str = "system$typeof";

pub(crate) fn function() -> ScalarUDF {
    ScalarUDF::from(TypeOf {
        signature: Signature::variadic_any(Volatility::Immutable),
    })
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct TypeOf {
    signature: Signature,
}

/// `plan` with each call replaced by what it says. The argument's type is read
/// as a result column's is, with the length of a literal and the precision of a
/// count: the other steps record these for what a query returns, and a call can
/// stand anywhere. A call over two inputs, in the `ON` of a join, stays one.
pub(crate) fn mark(plan: LogicalPlan) -> Result<LogicalPlan> {
    outer_refs::transform_up(plan, |node| {
        let inputs = node.inputs();
        let [input] = inputs.as_slice() else {
            return Ok(Transformed::no(node));
        };
        let input = (*input).clone();
        let marked = node.map_expressions(|expr| {
            expr.transform_up(|e| {
                let answer = match &e {
                    Expr::ScalarFunction(f) if f.name() == NAME => answered(&f.args, &input)?,
                    _ => None,
                };
                Ok(match answer {
                    // Under the name of the call: what refers to it finds it.
                    Some(text) => {
                        let name = e.schema_name().to_string();
                        Transformed::yes(lit(text).alias(name))
                    }
                    None => Transformed::no(e),
                })
            })
        })?;
        if marked.transformed {
            marked.data.recompute_schema().map(Transformed::yes)
        } else {
            Ok(Transformed::no(marked.data))
        }
    })
    .map(|t| t.data)
}

/// What the call with these arguments over `input` says.
fn answered(args: &[Expr], input: &LogicalPlan) -> Result<Option<String>> {
    let [arg] = args else {
        return Ok(None);
    };
    let arg = match arg {
        Expr::Literal(value, None) => literal::tagged(value.clone()),
        other => other.clone(),
    };
    let (_, field) = arg.to_field(input.schema())?;
    if field.data_type().is_integer()
        && let Some(precision) = whole_counts::of(&arg, input)
    {
        let ty = SfType::Number {
            precision,
            scale: 0,
        };
        return Ok(Some(ty.to_string()));
    }
    named(&field).map(Some)
}

/// The type of the values of `field`, as the function says it.
fn named(field: &Field) -> Result<String> {
    if field.data_type() == &DataType::Null {
        return Ok("NULL[LOB]".to_string());
    }
    let ty = sf_type_of(field.data_type())
        .map(|ty| sized::with_length(now::with_scale(ty, field), field))
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    Ok(match ty {
        SfType::Float => format!("{ty}[DOUBLE]"),
        SfType::Varchar { .. }
        | SfType::Binary { .. }
        | SfType::Variant
        | SfType::Object
        | SfType::Array => format!("{ty}[LOB]"),
        // By the type and its scale alone, whatever the values (recorded 2026-12-30, #1362).
        SfType::Date => format!("{ty}[SB4]"),
        SfType::Time { scale } => format!("{ty}[SB{}]", if scale < 5 { 4 } else { 8 }),
        SfType::TimestampNtz { scale } | SfType::TimestampLtz { scale } => {
            format!("{ty}[SB{}]", if scale < 8 { 8 } else { 16 })
        }
        SfType::TimestampTz { scale } => format!("{ty}[SB{}]", if scale < 4 { 8 } else { 16 }),
        SfType::Uuid => format!("{ty}[SB16]"),
        _ => ty.to_string(),
    })
}

impl ScalarUDFImpl for TypeOf {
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
        if got != 1 {
            let error = args::arity(&NAME.to_ascii_uppercase(), 1, got);
            return Err(DataFusionError::External(Box::new(error)));
        }
        Ok(FieldRef::new(Field::new(NAME, DataType::Utf8, false)))
    }

    fn invoke_with_args(&self, call: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let Some(field) = call.arg_fields.first() else {
            return Err(DataFusionError::Internal(format!("{NAME} without a value")));
        };
        let name = named(field)?;
        Ok(ColumnarValue::Scalar(ScalarValue::from(name)))
    }
}
