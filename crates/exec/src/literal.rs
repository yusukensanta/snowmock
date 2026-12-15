//! Lengths of string and binary literals in query results.
//!
//! Snowflake types a string literal by its length: `'abc'` is `VARCHAR(3)`,
//! `x'4142'` is `BINARY(2)`, an empty one has length 1, and a bare `NULL` is
//! `VARCHAR(0)`. The engine's text and byte types have no length, so
//! [`with_lengths`] records it in the field metadata of every literal that a
//! projection returns as it is (aliased or not) or that a query groups by,
//! under the key a sized cast uses ([`crate::sized`]). The metadata follows
//! the column through subqueries; a literal inside a larger expression keeps
//! the engine's type, and so does a UNION of literals or a query with a
//! recursive CTE.

use std::collections::BTreeMap;

use datafusion::common::ScalarValue;
use datafusion::common::metadata::FieldMetadata;
use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::error::Result;
use datafusion::logical_expr::expr::Alias;
use datafusion::logical_expr::{Aggregate, Expr, LogicalPlan, Projection};

use crate::sized;

/// `plan` with each projected literal's length in its field metadata.
pub(crate) fn with_lengths(plan: LogicalPlan) -> Result<LogicalPlan> {
    // A recursive query's columns take the anchor's fields, but later rows
    // may grow past an anchor literal's length, so such a plan is left as is.
    if plan.exists(|node| Ok(matches!(node, LogicalPlan::RecursiveQuery(_))))? {
        return Ok(plan);
    }
    plan.transform_up(|node| {
        Ok(Transformed::yes(match node {
            LogicalPlan::Projection(p) => LogicalPlan::Projection(Projection::try_new(
                p.expr.into_iter().map(sized_literal).collect(),
                p.input,
            )?),
            // `GROUP BY 1` over a literal groups by the literal itself.
            LogicalPlan::Aggregate(a) => LogicalPlan::Aggregate(Aggregate::try_new(
                a.input,
                a.group_expr.into_iter().map(sized_literal).collect(),
                a.aggr_expr,
            )?),
            // A parent's schema is built from its inputs', so it is rebuilt
            // to carry the new metadata up.
            other => other.recompute_schema()?,
        }))
    })
    .map(|t| t.data)
}

/// `expr`, with its length recorded if it is a literal with one. Metadata is
/// part of a literal's name in the plan, so a bare literal is aliased to the
/// name it had: whatever refers to it by that name still finds it.
fn sized_literal(expr: Expr) -> Expr {
    match expr {
        Expr::Alias(Alias {
            expr,
            relation,
            name,
            metadata,
        }) => Expr::Alias(Alias {
            expr: Box::new(match *expr {
                Expr::Literal(value, None) => tagged(value),
                other => other,
            }),
            relation,
            name,
            metadata,
        }),
        Expr::Literal(value, None) if length(&value).is_some() => {
            let name = Expr::Literal(value.clone(), None).schema_name().to_string();
            tagged(value).alias(name)
        }
        other => other,
    }
}

/// The literal `value`, with its length in its metadata if it has one.
fn tagged(value: ScalarValue) -> Expr {
    let metadata = length(&value)
        .map(|n| FieldMetadata::from(BTreeMap::from([(sized::LENGTH.to_string(), n.to_string())])));
    Expr::Literal(value, metadata)
}

/// Snowflake's length for a literal: characters for text, bytes for binary,
/// at least 1; 0 for an untyped `NULL`. `None` when the type has no length.
pub(crate) fn length(value: &ScalarValue) -> Option<usize> {
    match value {
        ScalarValue::Null => Some(0),
        ScalarValue::Utf8(Some(s))
        | ScalarValue::LargeUtf8(Some(s))
        | ScalarValue::Utf8View(Some(s)) => Some(s.chars().count().max(1)),
        ScalarValue::Binary(Some(b))
        | ScalarValue::LargeBinary(Some(b))
        | ScalarValue::BinaryView(Some(b))
        | ScalarValue::FixedSizeBinary(_, Some(b)) => Some(b.len().max(1)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literals_have_snowflake_lengths() {
        let text = |s: &str| ScalarValue::Utf8(Some(s.to_string()));
        assert_eq!(length(&text("abc")), Some(3));
        assert_eq!(length(&text("日本")), Some(2));
        assert_eq!(length(&text("")), Some(1));
        assert_eq!(
            length(&ScalarValue::Binary(Some(vec![0x41, 0x42]))),
            Some(2)
        );
        assert_eq!(length(&ScalarValue::Binary(Some(vec![]))), Some(1));
        assert_eq!(length(&ScalarValue::Null), Some(0));
        assert_eq!(length(&ScalarValue::Utf8(None)), None);
        assert_eq!(length(&ScalarValue::Int64(Some(1))), None);
    }
}
