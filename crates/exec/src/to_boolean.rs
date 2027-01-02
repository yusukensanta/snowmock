//! `TO_BOOLEAN` and `TRY_TO_BOOLEAN`.
//!
//! For a boolean, a number and a `VARIANT` they are the casts to `BOOLEAN`
//! (recorded on Snowflake 2026-12-26, #569): a `FLOAT`, a date, a time, a
//! timestamp and binary fail with `001007`, and `TRY_TO_BOOLEAN` takes a text
//! or a boolean only (`001065`). A text is read here, also for a cast, as the
//! engine's cast takes a part of a word too, such as `tr`.

use crate::typing::TypeOf as _;
use std::sync::Arc;

use arrow::array::{Array, ArrayRef, BooleanArray};
use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::{DFSchema, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawScalarExpr};
use datafusion::logical_expr::{
    Cast, ColumnarValue, Expr, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl,
    Signature, TryCast, Volatility,
};
use snowmock_core::SfError;

use crate::args::{self, Texts};
use crate::variant::Kind;
use crate::{cast, iff, mixed_bytes};

const TO: &str = "to_boolean";
const TRY: &str = "try_to_boolean";

/// The names, for [`Planner`] to replace.
pub(crate) fn functions() -> impl Iterator<Item = ScalarUDF> {
    [TO, TRY].into_iter().map(|name| {
        ScalarUDF::from(Named {
            name,
            signature: Signature::variadic_any(Volatility::Immutable),
        })
    })
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Named {
    name: &'static str,
    signature: Signature,
}

impl ScalarUDFImpl for Named {
    fn name(&self) -> &'static str {
        self.name
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        Ok(DataType::Boolean)
    }

    fn invoke_with_args(&self, _: ScalarFunctionArgs) -> Result<ColumnarValue> {
        internal_err!("{} is planned as a cast", self.name)
    }
}

/// The boolean that `text` says: one of these words in any case, with white
/// space around it.
fn word(text: &str) -> Option<bool> {
    let text = text.trim_matches(|c: char| c.is_ascii_whitespace());
    let is = |words: &[&str]| words.iter().any(|w| text.eq_ignore_ascii_case(w));
    if is(&["true", "t", "yes", "y", "on", "1"]) {
        Some(true)
    } else {
        is(&["false", "f", "no", "n", "off", "0"]).then_some(false)
    }
}

/// The two functions of a text.
#[derive(Debug, PartialEq, Eq, Hash)]
struct Words {
    /// Whether another text is NULL and no error.
    try_: bool,
    signature: Signature,
}

impl Words {
    fn new(try_: bool) -> Self {
        Self {
            try_,
            signature: Signature::any(1, Volatility::Immutable),
        }
    }
}

impl ScalarUDFImpl for Words {
    fn name(&self) -> &'static str {
        if self.try_ {
            "snowmock_try_to_boolean"
        } else {
            "snowmock_to_boolean"
        }
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        Ok(DataType::Boolean)
    }

    /// As a cast has it: nullable as the text is, with what is said about it.
    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let [text] = args.arg_fields else {
            return internal_err!("{} takes one argument", self.name());
        };
        let nullable = self.try_ || text.is_nullable();
        let field = Field::new(self.name(), DataType::Boolean, nullable);
        Ok(Arc::new(field.with_metadata(text.metadata().clone())))
    }

    fn invoke_with_args(&self, call: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let text = Texts::new(&call.args[0])?;
        args::result(&call.args, call.number_rows, |rows| {
            let values = (0..rows).map(|row| {
                let Some(text) = text.get(row) else {
                    return Ok(None);
                };
                let value = word(text);
                if value.is_none() && !self.try_ {
                    return Err(sf(cast::not_recognized("100037", "Boolean value", text)));
                }
                Ok(value)
            });
            Ok(Arc::new(values.collect::<Result<BooleanArray>>()?))
        })
    }
}

/// `TRY_CAST(value AS BOOLEAN)` of a text if `try_`, else the cast.
pub(crate) fn words(value: Expr, try_: bool) -> Expr {
    ScalarUDF::from(Words::new(try_)).call(vec![value])
}

/// [`words`] in place of a written or implied cast. A constant that is no boolean
/// fails also without a row, as the engine's cast does.
pub(crate) fn cast_words(value: Expr, try_: bool) -> Result<Expr> {
    if !try_
        && let Expr::Literal(constant, _) = &value
        && let Some(Some(text)) = constant.try_as_str()
        && word(text).is_none()
    {
        return Err(sf(cast::not_recognized("100037", "Boolean value", text)));
    }
    Ok(words(value, try_))
}

/// The texts of `array` as booleans, for a column: one that is none fails.
pub(crate) fn column(array: &ArrayRef) -> Result<ArrayRef> {
    let text = Texts::new(&ColumnarValue::Array(Arc::clone(array)))?;
    let values = (0..array.len()).map(|row| {
        let Some(text) = text.get(row) else {
            return Ok(None);
        };
        let error = || sf(cast::not_recognized("100037", "Boolean value", text));
        word(text).map(Some).ok_or_else(error)
    });
    Ok(Arc::new(values.collect::<Result<BooleanArray>>()?))
}

#[derive(Debug)]
pub(crate) struct Planner;

impl ExprPlanner for Planner {
    fn plan_scalar(
        &self,
        expr: RawScalarExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawScalarExpr>> {
        let name = expr.func.name();
        if name != TO && name != TRY {
            return Ok(PlannerResult::Original(expr));
        }
        let try_ = name == TRY;
        let called = name.to_ascii_uppercase();
        let got = expr.args.len();
        let (Some(value), 1) = (expr.args.into_iter().next(), got) else {
            return Err(sf(args::arity(&called, 1, got)));
        };
        Ok(PlannerResult::Planned(convert(
            &called, try_, value, schema,
        )?))
    }
}

/// The cast that `name` of `value` is.
fn convert(name: &str, try_: bool, value: Expr, schema: &DFSchema) -> Result<Expr> {
    let ty = value.type_of(schema)?;
    let number = ty.is_integer() || matches!(ty, DataType::Decimal128(..));
    // A value in a struct is a `VARIANT`, `OBJECT` or `ARRAY`.
    let semi = Kind::of(&ty).is_some();
    let takes = ty.is_string() || ty == DataType::Boolean || number || semi || ty == DataType::Null;
    // `TRY_TO_BOOLEAN` refuses these with the same code (recorded 2027-01-02, #1716).
    let collection = matches!(Kind::of(&ty), Some(Kind::Array | Kind::Object));
    if !takes || (try_ && collection) {
        return Err(sf(SfError::new(
            "001007",
            "22023",
            format!(
                "SQL compilation error:\ninvalid type [{name}({})] for parameter 'TO_BOOLEAN'",
                mixed_bytes::written(&value).to_ascii_uppercase()
            ),
        )));
    }
    if try_ && (number || semi || ty == DataType::Null) {
        let from = iff::type_name(&value, schema)?;
        return Err(sf(SfError::new(
            "001065",
            "22023",
            format!(
                "SQL compilation error:\nFunction TRY_CAST cannot be used with arguments of \
                 types {from} and BOOLEAN"
            ),
        )));
    }
    if ty.is_string() {
        return Ok(words(value, try_));
    }
    let value = Box::new(value);
    Ok(if try_ {
        Expr::TryCast(TryCast::new(value, DataType::Boolean))
    } else {
        Expr::Cast(Cast::new(value, DataType::Boolean))
    })
}

fn sf(error: SfError) -> DataFusionError {
    DataFusionError::External(Box::new(error))
}
