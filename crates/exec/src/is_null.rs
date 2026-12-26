//! `IS [NOT] NULL` of what can fail.
//!
//! The engine answers it for an expression that is declared NOT NULL without
//! computing the expression, so a bad pattern, number or text failed nothing
//! over NOT NULL columns (#599). Snowflake fails, also for a column of a
//! subquery that holds such an expression (recorded 2026-12-26).

use std::sync::Arc;

use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::common::{Column, internal_err};
use datafusion::error::Result;
use datafusion::logical_expr::{
    ColumnarValue, Expr, ExprSchemable, LogicalPlan, ReturnFieldArgs, ScalarFunctionArgs,
    ScalarUDF, ScalarUDFImpl, Signature, Volatility,
};

use crate::{guard, ltz, outer_refs};

/// `plan` with each such expression declared nullable.
pub(crate) fn rewrite(plan: LogicalPlan) -> Result<LogicalPlan> {
    let kept = Arc::new(ScalarUDF::from(Kept {
        signature: Signature::any(1, Volatility::Immutable),
    }));
    outer_refs::transform_up(plan, |node| {
        let node_as_it_is = node.clone();
        ltz::map_named(node, |e| {
            e.transform_up(|e| Ok(rewritten(e, &node_as_it_is, &kept)))
        })
    })
    .map(|t| t.data)
}

fn rewritten(expr: Expr, node: &LogicalPlan, kept: &Arc<ScalarUDF>) -> Transformed<Expr> {
    let (Expr::IsNull(value) | Expr::IsNotNull(value)) = &expr else {
        return Transformed::no(expr);
    };
    let Ok(schema) = ltz::input_schema(node) else {
        return Transformed::no(expr);
    };
    // What has no type here, the engine refuses itself.
    let folded = value.nullable(&schema).is_ok_and(|nullable| !nullable);
    let fails = match value.as_ref() {
        Expr::Column(column) => node
            .inputs()
            .iter()
            .any(|input| made_to_fail(column, input)),
        value => !guard::never_fails(value, &schema),
    };
    if !folded || !fails {
        return Transformed::no(expr);
    }
    let wrap = |value: Box<Expr>| Box::new(kept.call(vec![*value]));
    match expr {
        Expr::IsNull(value) => Transformed::yes(Expr::IsNull(wrap(value))),
        Expr::IsNotNull(value) => Transformed::yes(Expr::IsNotNull(wrap(value))),
        expr => Transformed::no(expr),
    }
}

/// Whether `column` of `plan` is an expression that can fail, further down.
fn made_to_fail(column: &Column, plan: &LogicalPlan) -> bool {
    let Some(at) = plan.schema().maybe_index_of_column(column) else {
        return false;
    };
    at_place(at, plan)
}

/// [`made_to_fail`] for the column at `at`.
fn at_place(at: usize, plan: &LogicalPlan) -> bool {
    let through = |expr: &Expr, input: &LogicalPlan| {
        let mut expr = expr;
        while let Expr::Alias(alias) = expr {
            expr = &alias.expr;
        }
        match expr {
            Expr::Column(column) => made_to_fail(column, input),
            expr => !guard::never_fails(expr, input.schema()),
        }
    };
    match plan {
        LogicalPlan::Projection(p) => p.expr.get(at).is_some_and(|e| through(e, &p.input)),
        LogicalPlan::Aggregate(a) => a.group_expr.get(at).is_some_and(|e| through(e, &a.input)),
        LogicalPlan::SubqueryAlias(a) => at_place(at, &a.input),
        LogicalPlan::Union(u) => u.inputs.iter().any(|input| at_place(at, input)),
        // The columns are those of the inputs, one after the other.
        plan => {
            let column = Column::from(plan.schema().qualified_field(at));
            plan.inputs()
                .iter()
                .any(|input| made_to_fail(&column, input))
        }
    }
}

/// Its argument, declared nullable, under the argument's name, so that `GROUPING` and
/// the like still find the expression.
#[derive(Debug, PartialEq, Eq, Hash)]
struct Kept {
    signature: Signature,
}

impl ScalarUDFImpl for Kept {
    fn name(&self) -> &'static str {
        "snowmock_kept"
    }

    fn schema_name(&self, args: &[Expr]) -> Result<String> {
        let [value] = args else {
            return internal_err!("snowmock_kept takes one value");
        };
        Ok(value.schema_name().to_string())
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let [input] = args.arg_fields else {
            return internal_err!("snowmock_kept takes one value");
        };
        let field = Field::new(self.name(), input.data_type().clone(), true);
        Ok(Arc::new(field.with_metadata(input.metadata().clone())))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let Some(value) = args.args.into_iter().next() else {
            return internal_err!("snowmock_kept takes one value");
        };
        Ok(value)
    }
}
