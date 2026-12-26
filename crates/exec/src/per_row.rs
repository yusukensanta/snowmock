//! `TABLE(GETNEXTVAL(<sequence>))`: one value for each row left of it (#561).
//!
//! `snowmock-sql` writes it as a lateral subquery of one value around
//! [`PER_ROW`]. The engine would compute such a subquery once and join its row
//! to every other one, so the join becomes a projection here: the rows of the
//! left side, each with a value of its own, which every reference to the
//! column then reads.

use std::sync::Arc;

use arrow::datatypes::DataType;
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{Column, not_impl_err};
use datafusion::error::Result;
use datafusion::logical_expr::utils::conjunction;
use datafusion::logical_expr::{
    ColumnarValue, Expr, Filter, JoinType, LogicalPlan, Projection, ScalarFunctionArgs, ScalarUDF,
    ScalarUDFImpl, Signature, Volatility,
};
use datafusion::optimizer::optimizer::ApplyOrder;
use datafusion::optimizer::{OptimizerConfig, OptimizerRule};
use datafusion::prelude::SessionContext;
use snowmock_sql::PER_ROW;

/// Registers the function in a statement's session.
pub(crate) fn register(ctx: &SessionContext) {
    ctx.register_udf(function());
}

/// The function that gives its argument and is volatile, so that the engine
/// computes nothing from a constant in it before the rows are read.
pub(crate) fn function() -> ScalarUDF {
    ScalarUDF::from(Marker {
        signature: Signature::any(1, Volatility::Volatile),
    })
}

/// Gives its argument: it says where a value belongs.
#[derive(Debug, PartialEq, Eq, Hash)]
struct Marker {
    signature: Signature,
}

impl ScalarUDFImpl for Marker {
    fn name(&self) -> &'static str {
        PER_ROW
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, types: &[DataType]) -> Result<DataType> {
        Ok(types.first().cloned().unwrap_or(DataType::Null))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        if let Some(value) = args.args.into_iter().next() {
            Ok(value)
        } else {
            not_impl_err!("{PER_ROW} without a value")
        }
    }
}

/// Whether `expr` calls [`PER_ROW`].
fn marked(expr: &Expr) -> bool {
    let mut found = false;
    let _ = expr.apply(|e| {
        found |= matches!(e, Expr::ScalarFunction(f) if f.func.name() == PER_ROW);
        Ok(TreeNodeRecursion::Continue)
    });
    found
}

/// The one value that `plan` has, if it is such a subquery: through its alias,
/// its list of column names and the engine's wrapper of a lateral one.
fn value_of(plan: &LogicalPlan) -> Option<Expr> {
    match plan {
        LogicalPlan::Subquery(subquery) => value_of(&subquery.subquery),
        LogicalPlan::SubqueryAlias(alias) => value_of(&alias.input),
        LogicalPlan::Projection(projection) => {
            let [only] = projection.expr.as_slice() else {
                return None;
            };
            if marked(only) {
                matches!(*projection.input, LogicalPlan::EmptyRelation(_))
                    .then(|| only.clone().unalias())
            } else {
                matches!(only.clone().unalias(), Expr::Column(_))
                    .then(|| value_of(&projection.input))
                    .flatten()
            }
        }
        _ => None,
    }
}

/// Turns a join with such a subquery into a column of the other side.
#[derive(Debug)]
pub(crate) struct ValuePerRow;

impl OptimizerRule for ValuePerRow {
    fn name(&self) -> &'static str {
        "snowmock_value_per_row"
    }

    // The engine calls the rule on the nodes of nested subqueries too.
    fn apply_order(&self) -> Option<ApplyOrder> {
        Some(ApplyOrder::BottomUp)
    }

    fn rewrite(
        &self,
        plan: LogicalPlan,
        _config: &dyn OptimizerConfig,
    ) -> Result<Transformed<LogicalPlan>> {
        let LogicalPlan::Join(join) = &plan else {
            return Ok(Transformed::no(plan));
        };
        let Some(value) = value_of(&join.right) else {
            return Ok(Transformed::no(plan));
        };
        if join.join_type != JoinType::Inner {
            return not_impl_err!("an outer join with TABLE(GETNEXTVAL(…))");
        }
        let right = join.right.schema();
        let (qualifier, field) = right.qualified_field(0);
        let mut columns: Vec<Expr> = join
            .left
            .schema()
            .iter()
            .map(|field| Expr::Column(Column::from(field)))
            .collect();
        columns.push(value.alias_qualified(qualifier.cloned(), field.name()));
        let mut out =
            LogicalPlan::Projection(Projection::try_new(columns, Arc::clone(&join.left))?);
        let equal = join.on.iter().map(|(l, r)| l.clone().eq(r.clone()));
        if let Some(condition) = conjunction(equal.chain(join.filter.clone())) {
            out = LogicalPlan::Filter(Filter::try_new(condition, Arc::new(out))?);
        }
        Ok(Transformed::yes(out))
    }
}
