//! The function that `snowmock-sql` wraps a `GROUP BY` key in to give it a name
//! of its own (#671): it gives its argument as it is, and the engine names it
//! with the casts in it.

use arrow::datatypes::{DataType, FieldRef};
use datafusion::common::{internal_err, plan_err};
use datafusion::error::Result;
use datafusion::logical_expr::{
    ColumnarValue, Expr, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    Volatility,
};
use snowmock_sql::NAMED_KEY;

pub(crate) fn function() -> ScalarUDF {
    ScalarUDF::from(NamedKey {
        signature: Signature::any(1, Volatility::Immutable),
    })
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct NamedKey {
    signature: Signature,
}

impl ScalarUDFImpl for NamedKey {
    fn name(&self) -> &'static str {
        NAMED_KEY
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn schema_name(&self, args: &[Expr]) -> Result<String> {
        let [arg] = args else {
            return plan_err!("{NAMED_KEY} takes one argument");
        };
        // The engine's name, which tells subqueries apart, and the text, which
        // has the casts.
        Ok(format!("{} {arg}", arg.schema_name()))
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        if let [field] = args.arg_fields {
            Ok(FieldRef::clone(field))
        } else {
            plan_err!("{NAMED_KEY} takes one argument")
        }
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        if let Ok([value]) = <[_; 1]>::try_from(args.args) {
            Ok(value)
        } else {
            internal_err!("{NAMED_KEY} takes one argument")
        }
    }
}
