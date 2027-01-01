//! A `GROUP BY` key that names an aggregate is `000979`, but Snowflake reports a
//! column that isn't grouped first (recorded 2027-01-01, #1300). So
//! `snowmock-sql` puts a call in the key's place, which plans like any constant
//! key, and [`Refuse`] fails the plan that has it: that one has passed the
//! engine's check of its columns.

use arrow::datatypes::DataType;
use datafusion::common::ScalarValue;
use datafusion::common::config::ConfigOptions;
use datafusion::common::tree_node::TreeNodeRecursion;
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::{
    ColumnarValue, Expr, LogicalPlan, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    Volatility,
};
use datafusion::optimizer::AnalyzerRule;

/// The function that stands for the refused key.
#[derive(Debug, PartialEq, Eq, Hash)]
struct Key {
    signature: Signature,
}

pub(crate) fn function() -> ScalarUDF {
    ScalarUDF::new_from_impl(Key {
        signature: Signature::any(1, Volatility::Volatile),
    })
}

impl ScalarUDFImpl for Key {
    fn name(&self) -> &'static str {
        snowmock_sql::REFUSED_KEY
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        Ok(DataType::Boolean)
    }

    fn invoke_with_args(&self, _: ScalarFunctionArgs) -> Result<ColumnarValue> {
        // Not run: `Refuse` fails the plan.
        Ok(ColumnarValue::Scalar(ScalarValue::Boolean(None)))
    }
}

/// The text of the first refused key of `keys`.
fn refused(keys: &[Expr]) -> Option<&str> {
    keys.iter().find_map(|key| match key {
        Expr::ScalarFunction(f) if f.name() == snowmock_sql::REFUSED_KEY => {
            match f.args.first()? {
                Expr::Literal(value, _) => value.try_as_str()?,
                _ => None,
            }
        }
        _ => None,
    })
}

/// Fails a plan that groups by a refused key.
#[derive(Debug)]
pub(crate) struct Refuse;

impl AnalyzerRule for Refuse {
    fn name(&self) -> &'static str {
        "snowmock_refused_group_keys"
    }

    fn analyze(&self, plan: LogicalPlan, _config: &ConfigOptions) -> Result<LogicalPlan> {
        plan.apply_with_subqueries(|node| {
            if let LogicalPlan::Aggregate(aggregate) = node
                && let Some(shown) = refused(&aggregate.group_expr)
            {
                let error = snowmock_sql::not_a_group_key(shown);
                return Err(DataFusionError::External(Box::new(error)));
            }
            Ok(TreeNodeRecursion::Continue)
        })?;
        Ok(plan)
    }
}
