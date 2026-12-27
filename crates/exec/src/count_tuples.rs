//! `COUNT(DISTINCT a, b, …)`, which the engine doesn't have: it counts one
//! struct of the arguments, and none for a row with a NULL among them. Recorded
//! on Snowflake on 2026-12-26 (#720): a row with JSON `null` is left out too
//! (`variant/rewrite.rs` has given it no key by now), `1` and `1.0` in a
//! `VARIANT` are one value, and so are `0` and `-0` in a `FLOAT`, which also has
//! one NaN, whatever the number of arguments.

use crate::typing::TypeOf as _;
use arrow::datatypes::DataType;
use datafusion::common::DFSchema;
use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::error::Result;
use datafusion::functions::core::expr_fn::named_struct;
use datafusion::functions::math::expr_fn::isnan;
use datafusion::logical_expr::expr::Cast;
use datafusion::logical_expr::{Expr, LogicalPlan, lit, when};

use crate::instants::ltz_type;
use crate::ltz::map_named;
use crate::timestamp_tz::is_timestamp_tz;

/// `plan` with each such count over one argument, and its floats as Snowflake
/// tells them apart.
pub(crate) fn rewrite(plan: LogicalPlan) -> Result<LogicalPlan> {
    plan.transform_up_with_subqueries(|node| {
        if !matches!(node, LogicalPlan::Aggregate(_)) {
            return Ok(Transformed::no(node));
        }
        let mut schema = DFSchema::empty();
        for input in node.inputs() {
            schema.merge(input.schema());
        }
        let node = map_named(node, |e| e.transform_up(|e| one_argument(e, &schema)))?;
        if node.transformed {
            node.map_data(LogicalPlan::recompute_schema)
        } else {
            Ok(node)
        }
    })
    .map(|t| t.data)
}

fn one_argument(expr: Expr, schema: &DFSchema) -> Result<Transformed<Expr>> {
    let unchanged = |call| Ok(Transformed::no(Expr::AggregateFunction(call)));
    let Expr::AggregateFunction(mut call) = expr else {
        return Ok(Transformed::no(expr));
    };
    if call.func.name() != "count" || !call.params.distinct {
        return unchanged(call);
    }
    let types = call.params.args.iter().map(|a| a.type_of(schema));
    let mut types = types.collect::<Result<Vec<_>>>()?;
    let one = types.len() == 1;
    // A `TIMESTAMP_TZ` counts by its instant (recorded 2026-12-27, #918). One
    // argument alone is read so by `tz_compare`.
    if !one {
        for (arg, ty) in call.params.args.iter_mut().zip(&mut types) {
            if is_timestamp_tz(ty) {
                *ty = ltz_type();
                *arg = Expr::Cast(Cast::new(Box::new(std::mem::take(arg)), ltz_type()));
            }
        }
    }
    let floats = types.iter().any(DataType::is_floating);
    // A `TIMESTAMP_TZ` is a struct, whose offsets would tell instants apart. An
    // argument that changes each time it is read can't be read twice.
    if one && !floats
        || types.iter().any(DataType::is_nested)
        || call.params.args.iter().any(Expr::is_volatile)
    {
        return unchanged(call);
    }
    let mut args = Vec::with_capacity(types.len());
    for (arg, ty) in std::mem::take(&mut call.params.args)
        .into_iter()
        .zip(&types)
    {
        args.push(if ty.is_floating() {
            // One NaN whatever its sign, and -0 + 0 is 0.
            when(isnan(arg.clone()), lit(f64::NAN)).otherwise(arg + lit(0.0_f64))?
        } else {
            arg
        });
    }
    if one {
        call.params.args = args;
    } else {
        let mut known: Option<Expr> = None;
        let mut fields = Vec::new();
        for (i, arg) in args.into_iter().enumerate() {
            let is_known = arg.clone().is_not_null();
            known = Some(match known {
                Some(all) => all.and(is_known),
                None => is_known,
            });
            fields.extend([lit(format!("c{i}")), arg]);
        }
        let known = known.unwrap_or_else(|| lit(true));
        call.params.args = vec![when(known, named_struct(fields)).end()?];
    }
    Ok(Transformed::yes(Expr::AggregateFunction(call)))
}
