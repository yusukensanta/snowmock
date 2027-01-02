//! A `BOOLEAN` where a number or a text is asked for (#762).
//!
//! To a `NUMBER` it is 1 or 0, which the engine doesn't cast; `TRY_CAST` of one
//! is `001065`, and there is no cast to a `FLOAT` (`001007`), which the engine
//! has (recorded on Snowflake 2026-12-26,
//! `crates/service/tests/it/number_conversions.rs`).
//!
//! `LIKE` and `ILIKE` read one as `'true'` or `'false'`, and a number as
//! `::VARCHAR` writes it (#1271).

use crate::typing::TypeOf as _;
use arrow::datatypes::DataType;
use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::expr::Cast;
use datafusion::logical_expr::expr_rewriter::NamePreserver;
use datafusion::logical_expr::{Expr, LogicalPlan};
use snowmock_core::SfError;

use crate::ltz::input_schema;
use crate::mixed_bytes;

fn compilation(code: &str, message: &str) -> DataFusionError {
    let message = format!("SQL compilation error:\n{message}");
    DataFusionError::External(Box::new(SfError::new(code, "22023", message)))
}

/// `plan` with each written cast of a `BOOLEAN` to a number done or refused as
/// Snowflake does, and each `BOOLEAN` or number that is matched read as text.
/// It comes before the engine adds casts of its own.
pub(crate) fn rewrite(plan: LogicalPlan) -> Result<LogicalPlan> {
    plan.transform_up_with_subqueries(|node| {
        let schema = input_schema(&node)?;
        let names = NamePreserver::new(&node);
        let node = node.map_expressions(|expr| {
            let name = names.save(&expr);
            let done = expr.transform_up(|mut e| {
                if let Expr::Like(like) = &mut e {
                    let mut read = false;
                    for side in [&mut like.expr, &mut like.pattern] {
                        let ty = side.type_of(&schema)?;
                        // A date or a time as its usual text (recorded 2027-01-02, #1716).
                        let read_as_text = matches!(ty, DataType::Date32 | DataType::Time64(_));
                        if ty == DataType::Boolean || ty.is_numeric() || read_as_text {
                            let text = Cast::new(side.clone(), DataType::Utf8);
                            **side = Expr::Cast(text);
                            read = true;
                        }
                    }
                    return Ok(if read {
                        Transformed::yes(e)
                    } else {
                        Transformed::no(e)
                    });
                }
                let (value, to, try_) = match &e {
                    Expr::Cast(c) => (&c.expr, c.field.data_type(), false),
                    Expr::TryCast(c) => (&c.expr, c.field.data_type(), true),
                    _ => return Ok(Transformed::no(e)),
                };
                let float = to.is_floating();
                let fixed = matches!(to, DataType::Decimal128(..));
                if !(float || fixed) || value.type_of(&schema)? != DataType::Boolean {
                    return Ok(Transformed::no(e));
                }
                let written = mixed_bytes::written(value).to_ascii_uppercase();
                if float {
                    let cast = if try_ {
                        format!("TRY_CAST({written})")
                    } else {
                        format!("CAST({written} AS FLOAT)")
                    };
                    let message = format!("invalid type [{cast}] for parameter 'TO_DOUBLE'");
                    return Err(compilation("001007", &message));
                }
                if let (true, DataType::Decimal128(p, s)) = (try_, to) {
                    let message = format!(
                        "Function TRY_CAST cannot be used with arguments of types BOOLEAN and \
                         NUMBER({p},{s})"
                    );
                    return Err(compilation("001065", &message));
                }
                let number = Cast::new(value.clone(), DataType::Int8);
                let number = Box::new(Expr::Cast(number));
                Ok(Transformed::yes(Expr::Cast(Cast::new(number, to.clone()))))
            })?;
            Ok(if done.transformed {
                done.update_data(|e| name.restore(e))
            } else {
                done
            })
        })?;
        Ok(if node.transformed {
            Transformed::yes(node.data.recompute_schema()?)
        } else {
            Transformed::no(node.data)
        })
    })
    .map(|t| t.data)
}
