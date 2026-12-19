//! The length of a string function's result.
//!
//! Snowflake computes a result's length from its arguments' (recorded on
//! Snowflake, #192; `n` is the first argument's length, and a `NULL` or
//! non-string argument counts as `VARCHAR(134217728)`):
//!
//! | Function | Length |
//! |---|---|
//! | `UPPER`, `INITCAP` | 3 times `n` |
//! | `LOWER`, `SUBSTR`, `LEFT`, `RIGHT`, `TRIM`, `LTRIM`, `RTRIM`, `REVERSE`, `SPLIT_PART` | `n` |
//! | `\|\|`, `CONCAT` | the sum of the arguments' |
//! | `GREATEST`, `LEAST` | the longest argument's, as a `COALESCE` ([`crate::branches`]) |
//! | `NULLIF` | the same, but `VARCHAR(0)` for a `NULL` first argument |
//! | `LPAD`, `RPAD`, `REPLACE`, `REPEAT`, `REGEXP_REPLACE`, `TRANSLATE` | 134217728 |
//!
//! No result is longer than 134217728. The engine's functions have no length,
//! so [`with_lengths`] wraps each such call that a projection returns or a
//! query groups by, at any depth, in the function that records it
//! ([`crate::widths::tag`]). A call keeps the name it had in the plan, as
//! [`crate::literal`] does for literals, and one inside an aggregate's
//! arguments, a filter or a sort stays as it is.

use std::sync::Arc;

use arrow::datatypes::DataType;
use datafusion::common::DFSchema;
use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::error::Result;
use datafusion::logical_expr::expr::Alias;
use datafusion::logical_expr::{
    Aggregate, Expr, ExprSchemable, LogicalPlan, Operator, Projection, ScalarUDF,
};

use crate::widths::{self, Rule, Width};

/// The length of a result Snowflake gives no narrower bound.
const UNBOUNDED: u32 = snowmock_sql::CAST_VARCHAR_LENGTH;

/// `plan` with each string function's result length recorded.
pub(crate) fn with_lengths(plan: LogicalPlan) -> Result<LogicalPlan> {
    // A recursive step may grow past the anchor's length (see `plan_widths`).
    if plan.exists(|node| Ok(matches!(node, LogicalPlan::RecursiveQuery(_))))? {
        return Ok(plan);
    }
    let tag = Arc::new(widths::tag_function());
    plan.transform_up(|node| {
        Ok(Transformed::yes(match node {
            LogicalPlan::Projection(p) => {
                let schema = Arc::clone(p.input.schema());
                let exprs = p
                    .expr
                    .into_iter()
                    .map(|e| sized(&tag, e, &schema))
                    .collect();
                LogicalPlan::Projection(Projection::try_new(exprs, p.input)?)
            }
            LogicalPlan::Aggregate(a) => {
                let schema = Arc::clone(a.input.schema());
                let groups = a
                    .group_expr
                    .into_iter()
                    .map(|e| sized(&tag, e, &schema))
                    .collect();
                LogicalPlan::Aggregate(Aggregate::try_new(a.input, groups, a.aggr_expr)?)
            }
            // A parent's schema is built from its inputs', so it is rebuilt
            // to carry the lengths up.
            other => other.recompute_schema()?,
        }))
    })
    .map(|t| t.data)
}

/// `expr` with each string function in it tagged, under the name it had.
fn sized(tag: &Arc<ScalarUDF>, expr: Expr, schema: &DFSchema) -> Expr {
    let rewrite = |e: Expr| {
        e.clone()
            .transform_up(|node| Ok(tagged(tag, node, schema)))
            .map_or((e, false), |t| (t.data, t.transformed))
    };
    match expr {
        // ROLLUP, CUBE and GROUPING SETS must stay a bare grouping set.
        Expr::GroupingSet(_) => expr,
        Expr::Alias(Alias {
            expr,
            relation,
            name,
            metadata,
        }) => Expr::Alias(Alias {
            expr: Box::new(rewrite(*expr).0),
            relation,
            name,
            metadata,
        }),
        other => {
            let name = other.schema_name().to_string();
            match rewrite(other) {
                (e, true) => e.alias(name),
                (e, false) => e,
            }
        }
    }
}

/// `node`, tagged with its length if it is a string function with one. A call
/// whose arguments can't be typed is left as it is.
fn tagged(tag: &Arc<ScalarUDF>, node: Expr, schema: &DFSchema) -> Transformed<Expr> {
    let Ok(Some(length)) = length_of(&node, schema) else {
        return Transformed::no(node);
    };
    let is_text = matches!(
        node.get_type(schema),
        Ok(DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View | DataType::Null)
    );
    if is_text {
        Transformed::yes(widths::tag(tag, node, Some(Width::Text(length))))
    } else {
        Transformed::no(node)
    }
}

/// The length of `expr`'s result, if `expr` is a string function with one.
fn length_of(expr: &Expr, schema: &DFSchema) -> Result<Option<u32>> {
    let (name, args): (&str, Vec<&Expr>) = match expr {
        Expr::ScalarFunction(f) => (f.name(), f.args.iter().collect()),
        Expr::BinaryExpr(b) if b.op == Operator::StringConcat => {
            ("concat", vec![&*b.left, &*b.right])
        }
        _ => return Ok(None),
    };
    let first = || {
        args.first()
            .map_or(Ok(UNBOUNDED), |a| text_length(a, schema))
    };
    let length = match name {
        "upper" | "initcap" => first()?.saturating_mul(3),
        "lower" | "substr" | "left" | "right" | "btrim" | "ltrim" | "rtrim" | "reverse"
        | "split_part" => first()?,
        "concat" | "snowmock_concat" => args.iter().try_fold(0_u32, |sum, a| {
            text_length(a, schema).map(|n| sum.saturating_add(n))
        })?,
        "lpad" | "rpad" | "repeat" | "replace" | "regexp_replace" | "translate" => UNBOUNDED,
        "greatest" | "least" | "nullif" => {
            let widths = args
                .iter()
                .map(|a| branch_width(a, schema))
                .collect::<Result<Vec<_>>>()?;
            if name == "nullif" && widths.first() == Some(&Width::Null) {
                return Ok(Some(0));
            }
            match widths::widest(&widths, Rule::Conditional) {
                Some(Width::Text(n)) => n,
                _ => return Ok(None),
            }
        }
        _ => return Ok(None),
    };
    Ok(Some(length.min(UNBOUNDED)))
}

/// Whether `expr` is a `NULL` literal of any type.
fn is_null(expr: &Expr) -> bool {
    matches!(expr, Expr::Literal(v, _) if v.is_null())
}

/// What `expr` contributes to a conditional-like function's result.
fn branch_width(expr: &Expr, schema: &DFSchema) -> Result<Width> {
    if is_null(expr) {
        return Ok(Width::Null);
    }
    Width::of_expr(expr, schema)
}

/// The length `expr` counts for as an argument: its own for a string, the
/// longest string for a `NULL` or anything else, which the engine has cast
/// to text.
fn text_length(expr: &Expr, schema: &DFSchema) -> Result<u32> {
    if is_null(expr) {
        return Ok(UNBOUNDED);
    }
    if let Expr::Cast(c) = expr
        && !matches!(
            c.expr.get_type(schema)?,
            DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
        )
    {
        return Ok(UNBOUNDED);
    }
    Ok(match Width::of_expr(expr, schema)? {
        Width::Text(n) => n,
        _ => UNBOUNDED,
    })
}

#[cfg(test)]
mod tests {
    use datafusion::common::ScalarValue;

    use super::*;

    #[test]
    fn null_literals_of_any_type_are_null() {
        assert!(is_null(&Expr::Literal(ScalarValue::Null, None)));
        assert!(is_null(&Expr::Literal(ScalarValue::Utf8(None), None)));
        assert!(!is_null(&Expr::Literal(
            ScalarValue::Utf8(Some(String::new())),
            None
        )));
    }
}
