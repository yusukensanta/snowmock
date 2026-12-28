//! That a timestamp has no cast to a `NUMBER`, a `FLOAT`, a `BOOLEAN` or a `BINARY`, which
//! is `001007` (recorded 2026-12-27). The engine casts one to its nanoseconds since 1970.

use arrow::datatypes::DataType;
use datafusion::common::DFSchema;
use datafusion::common::tree_node::{TreeNode, TreeNodeRecursion};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::{Expr, LogicalPlan};
use snowmock_core::{SfError, SfType};
use snowmock_sql::CAST_BINARY_LENGTH;

use crate::instants::Stamp;
use crate::ltz::{STAMP_CAST, input_schema};
use crate::typing::{IsBytes as _, TypeOf as _};
use crate::{mixed_bytes, sf_type_of, sized, timestamp_scale, timestamp_tz};

/// The functions that conversions to a timestamp are in a plan.
const CONVERSIONS: [&str; 6] = [
    timestamp_scale::NAME,
    timestamp_tz::NAME,
    "snowmock_to_ltz",
    "snowmock_ltz_cast",
    "snowmock_width",
    STAMP_CAST,
];

/// `value`, a timestamp, as an error writes it: a conversion is a call of `TO_TIMESTAMP_…`.
fn written(value: &Expr, schema: &DFSchema) -> Result<String> {
    let mut read = value;
    loop {
        read = match read {
            Expr::ScalarFunction(f) if CONVERSIONS.contains(&f.func.name()) => {
                match f.args.first() {
                    Some(first) => first,
                    None => break,
                }
            }
            Expr::Cast(c) => &c.expr,
            _ => break,
        };
    }
    let mut inner = mixed_bytes::written(read);
    if !matches!(read, Expr::Column(_) | Expr::Literal(..)) {
        inner = inner.to_ascii_uppercase();
    }
    if std::ptr::eq(read, value) {
        return Ok(inner);
    }
    let function = match Stamp::of(&value.type_of(schema)?) {
        Some(Stamp::Ntz) => "TO_TIMESTAMP_NTZ",
        Some(Stamp::Ltz) => "TO_TIMESTAMP_LTZ",
        _ => "TO_TIMESTAMP_TZ",
    };
    Ok(format!("{function}({inner})"))
}

/// Refuses each written cast of a timestamp to a type that Snowflake has no cast to.
/// It comes before the engine adds casts of its own.
pub(crate) fn check_casts(plan: LogicalPlan) -> Result<LogicalPlan> {
    let binary = sized::binary_cast();
    plan.apply_with_subqueries(|node| {
        let schema = input_schema(node)?;
        node.apply_expressions(|expr| {
            expr.apply(|e| {
                let (value, to, try_) = match e {
                    Expr::Cast(c) => (c.expr.as_ref(), c.field.data_type().clone(), false),
                    Expr::TryCast(c) => (c.expr.as_ref(), c.field.data_type().clone(), true),
                    Expr::ScalarFunction(f) if f.func.name() == binary.name() => {
                        let [value, _, try_] = f.args.as_slice() else {
                            return Ok(TreeNodeRecursion::Continue);
                        };
                        let try_ = *try_ == datafusion::logical_expr::lit(true);
                        (value, DataType::Binary, try_)
                    }
                    _ => return Ok(TreeNodeRecursion::Continue),
                };
                let function = match &to {
                    DataType::Boolean => "TO_BOOLEAN",
                    ty if ty.is_floating() => "TO_DOUBLE",
                    ty if ty.is_numeric() => "TO_NUMBER",
                    ty if ty.is_bytes() => "TO_BINARY",
                    _ => return Ok(TreeNodeRecursion::Continue),
                };
                if Stamp::of(&value.type_of(&schema)?).is_none() {
                    return Ok(TreeNodeRecursion::Continue);
                }
                let written = written(value, &schema)?;
                let cast = if try_ {
                    format!("TRY_CAST({written})")
                } else {
                    let to = match sf_type_of(&to) {
                        Ok(SfType::Binary { .. }) => format!("BINARY({CAST_BINARY_LENGTH})"),
                        Ok(to) => to.to_string(),
                        Err(e) => return Err(DataFusionError::External(Box::new(e))),
                    };
                    format!("CAST({written} AS {to})")
                };
                let message = format!(
                    "SQL compilation error:\ninvalid type [{cast}] for parameter '{function}'"
                );
                let error = SfError::new("001007", "22023", message);
                Err(DataFusionError::External(Box::new(error)))
            })
        })
    })?;
    Ok(plan)
}
