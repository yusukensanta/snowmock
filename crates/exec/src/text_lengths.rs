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
//! | `CONCAT_WS` | the values' sum, plus the separator's between each two |
//! | `CHR` | 1 |
//! | `TO_CHAR` | 134217728 |
//! | `GREATEST`, `LEAST` | the longest argument's, as a `COALESCE` ([`crate::branches`]) |
//! | `NULLIF` | the same, but `VARCHAR(0)` for a `NULL` first argument |
//! | `LPAD`, `RPAD`, `REPLACE`, `REPEAT`, `REGEXP_REPLACE`, `TRANSLATE` | 134217728 |
//!
//! A binary result has a length too (recorded on Snowflake, #260): `||`,
//! `CONCAT` and `CONCAT_WS` add them up as above, where a `NULL` literal counts
//! as `BINARY(67108864)`; `GREATEST`, `LEAST` and `NULLIF` take the longest.
//!
//! No result is longer than 134217728 characters or 67108864 bytes. The
//! engine's functions have no length,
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

/// The same for bytes: the length of a cast to `BINARY` without one.
const UNBOUNDED_BINARY: u32 = 67_108_864;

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
    let binary = match node.get_type(schema) {
        Ok(DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View | DataType::Null) => false,
        Ok(DataType::Binary | DataType::LargeBinary | DataType::BinaryView) => true,
        _ => return Transformed::no(node),
    };
    let length = if binary {
        binary_length_of(&node, schema)
    } else {
        length_of(&node, schema).map(|n| n.map(Width::Text))
    };
    match length {
        Ok(Some(width)) => Transformed::yes(widths::tag(tag, node, Some(width))),
        _ => Transformed::no(node),
    }
}

/// The name and arguments of `expr`, if it is a call or `||`.
fn call(expr: &Expr) -> Option<(&str, Vec<&Expr>)> {
    match expr {
        Expr::ScalarFunction(f) => Some((f.name(), f.args.iter().collect())),
        Expr::BinaryExpr(b) if b.op == Operator::StringConcat => {
            Some(("concat", vec![&*b.left, &*b.right]))
        }
        _ => None,
    }
}

/// The length of `expr`'s result, if `expr` returns bytes and has one.
fn binary_length_of(expr: &Expr, schema: &DFSchema) -> Result<Option<Width>> {
    let Some((name, args)) = call(expr) else {
        return Ok(None);
    };
    Ok(match name {
        "concat" | "snowmock_concat" => {
            let mut sum = 0_u32;
            for a in &args {
                sum = sum.saturating_add(binary_length(a, schema)?);
            }
            Some(Width::Binary(sum.min(UNBOUNDED_BINARY)))
        }
        "concat_ws" => {
            let sum = concat_ws_length(&args, |a| binary_length(a, schema))?;
            Some(Width::Binary(sum.min(UNBOUNDED_BINARY)))
        }
        // `NULLIF(NULL, b)` is left as the engine types it: Snowflake's
        // `VARCHAR(0)` isn't a length of bytes.
        "greatest" | "least" | "nullif"
            if !(name == "nullif" && args.first().is_some_and(|a| is_null(a))) =>
        {
            widths::widest(&branch_widths(&args, schema)?, Rule::Conditional)
        }
        _ => None,
    })
}

/// The length `expr` counts for as an argument of a binary result: the longest
/// for a `NULL` literal or anything without one.
fn binary_length(expr: &Expr, schema: &DFSchema) -> Result<u32> {
    if is_null(expr) || is_text_as_bytes(expr, schema)? {
        return Ok(UNBOUNDED_BINARY);
    }
    Ok(match Width::of_expr(expr, schema)? {
        Width::Binary(n) => n,
        _ => UNBOUNDED_BINARY,
    })
}

/// Whether `expr` is the engine's own cast of something else, such as a string,
/// to bytes (`CAST(u AS BYTEA)`). The cast keeps the argument's length, which
/// counts characters, so the bytes can be longer than it says.
fn is_text_as_bytes(expr: &Expr, schema: &DFSchema) -> Result<bool> {
    let inner = match expr {
        Expr::Cast(c) => &c.expr,
        Expr::TryCast(c) => &c.expr,
        _ => return Ok(false),
    };
    Ok(!matches!(
        inner.get_type(schema)?,
        DataType::Binary | DataType::LargeBinary | DataType::BinaryView
    ) || is_text_as_bytes(inner, schema)?)
}

/// What each of `args` contributes to a conditional-like function's result.
fn branch_widths(args: &[&Expr], schema: &DFSchema) -> Result<Vec<Width>> {
    args.iter()
        .map(|a| {
            if is_text_as_bytes(a, schema)? {
                // Such a cast is bytes of any length.
                Ok(Width::Binary(UNBOUNDED_BINARY))
            } else {
                branch_width(a, schema)
            }
        })
        .collect()
}

/// The length of `expr`'s result, if `expr` is a string function with one.
fn length_of(expr: &Expr, schema: &DFSchema) -> Result<Option<u32>> {
    let Some((name, args)) = call(expr) else {
        return Ok(None);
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
        "concat_ws" => concat_ws_length(&args, |a| text_length(a, schema))?,
        "chr" => 1,
        // The engine's `to_char` takes a date or time and a format.
        "lpad" | "rpad" | "repeat" | "replace" | "regexp_replace" | "translate" | "to_char" => {
            UNBOUNDED
        }
        "greatest" | "least" | "nullif" => {
            let widths = branch_widths(&args, schema)?;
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

/// The length of `CONCAT_WS(separator, value, ...)`: the values', plus the
/// separator's between each two of them. `of` is an argument's length.
fn concat_ws_length(args: &[&Expr], of: impl Fn(&Expr) -> Result<u32>) -> Result<u32> {
    let Some((separator, values)) = args.split_first() else {
        return Ok(UNBOUNDED);
    };
    let gaps = u32::try_from(values.len().saturating_sub(1)).unwrap_or(u32::MAX);
    // With one value, even a `NULL` separator doesn't count.
    let mut length = if gaps == 0 {
        0
    } else {
        of(separator)?.saturating_mul(gaps)
    };
    for value in values {
        length = length.saturating_add(of(value)?);
    }
    Ok(length)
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
#[allow(clippy::unwrap_used)]
mod tests {
    use datafusion::common::ScalarValue;
    use snowmock_core::{SfType, Timestamp};
    use snowmock_storage::PartitionStore;

    use super::*;
    use crate::{ColumnSpec, Engine, TableInput};

    /// The result type of each expression over `U VARCHAR(5)`,
    /// `S VARCHAR(20)`, `B BINARY(8)` and `C BINARY(4)`.
    fn check(cases: &[(&str, &str)]) {
        let engine = Engine::new(PartitionStore::in_memory());
        let col = |name: &str, ty| ColumnSpec {
            id: 0,
            name: name.into(),
            ty,
            nullable: true,
            fill: None,
        };
        let input = TableInput {
            name: ["DB".into(), "S".into(), "T".into()],
            columns: vec![
                col("U", SfType::Varchar { length: 5 }),
                col("S", SfType::Varchar { length: 20 }),
                col("B", SfType::Binary { length: 8 }),
                col("C", SfType::Binary { length: 4 }),
            ],
            partitions: vec![],
        };
        for (expr, want) in cases {
            let sql = format!(r#"SELECT {expr} FROM "DB"."S"."T""#);
            let cols = engine
                .describe(&sql, vec![input.clone()], Timestamp::from_micros(0))
                .unwrap();
            assert_eq!(cols[0].ty.to_string(), *want, "{expr}");
        }
    }

    // All recorded on Snowflake 2026-12-23 (#260).
    #[test]
    fn chr_concat_ws_and_to_char_have_lengths() {
        check(&[
            ("chr(65)", "VARCHAR(1)"),
            ("chr(NULL)", "VARCHAR(1)"),
            (r#"concat_ws(',', "U")"#, "VARCHAR(5)"),
            (r#"concat_ws(',', "U", "S")"#, "VARCHAR(26)"),
            (r#"concat_ws(', ', "U", "S")"#, "VARCHAR(27)"),
            (r#"concat_ws('abcde', "U", "S")"#, "VARCHAR(30)"),
            // An empty literal has length 1.
            (r#"concat_ws('', "U", "S")"#, "VARCHAR(26)"),
            (r#"concat_ws('abcdefghij', "U", "S", "U")"#, "VARCHAR(50)"),
            ("concat_ws(',', 'ab', 'c')", "VARCHAR(4)"),
            (r#"concat_ws(NULL, "U", "S")"#, "VARCHAR(134217728)"),
            (r#"concat_ws(NULL, "U")"#, "VARCHAR(5)"),
            (r#"concat_ws(1, "U")"#, "VARCHAR(5)"),
            (r#"concat_ws(',', NULL, "S")"#, "VARCHAR(134217728)"),
            (r#"concat_ws(',', 1, "S")"#, "VARCHAR(134217728)"),
            (r#"concat_ws(1, "U", "S")"#, "VARCHAR(134217728)"),
            (r#"upper(concat_ws(',', "U", "S"))"#, "VARCHAR(78)"),
            ("to_char(DATE '2024-01-01', 'YYYY')", "VARCHAR(134217728)"),
        ]);
    }

    #[test]
    fn binary_concatenation_adds_lengths() {
        check(&[
            (r#""B" || "B""#, "BINARY(16)"),
            (r#""B" || "C""#, "BINARY(12)"),
            (r#""B" || "C" || "C""#, "BINARY(16)"),
            (r#""B" || x'414243'"#, "BINARY(11)"),
            ("x'41' || x'4243'", "BINARY(3)"),
            (r#"x'' || "B""#, "BINARY(9)"),
            (r#"concat("B", "C")"#, "BINARY(12)"),
            (r#"concat("B")"#, "BINARY(8)"),
            (r#""B" || NULL"#, "BINARY(67108864)"),
            (r#"NULL || "B""#, "BINARY(67108864)"),
            (r#"concat("B", NULL)"#, "BINARY(67108864)"),
            (r#"concat_ws("C", "B", "B")"#, "BINARY(20)"),
            (r#"concat_ws("C", "B", "B", "C")"#, "BINARY(28)"),
            (r#"concat_ws(NULL, "B")"#, "BINARY(8)"),
            (r#"concat_ws(NULL, "B", "C")"#, "BINARY(67108864)"),
            (r#"concat_ws(x'2c', "B", NULL)"#, "BINARY(67108864)"),
        ]);
    }

    #[test]
    fn text_cast_to_bytes_counts_as_the_longest_binary() {
        // The engine's cast keeps the string's length in characters, which
        // counts no bytes: `éüöäß` is 5 characters and 10 bytes.
        check(&[
            (r#"CAST("U" AS BYTEA) || "C""#, "BINARY(67108864)"),
            (r#"concat("C", TRY_CAST("U" AS BYTEA))"#, "BINARY(67108864)"),
            (
                r#"concat_ws("C", CAST("U" AS BYTEA), "B")"#,
                "BINARY(67108864)",
            ),
            (
                r#"CAST(CAST("U" AS BYTEA) AS BYTEA) || "C""#,
                "BINARY(67108864)",
            ),
            (r#"nullif(CAST("U" AS BYTEA), x'41')"#, "BINARY(67108864)"),
            (r#"greatest("C", CAST("U" AS BYTEA))"#, "BINARY(67108864)"),
            (r#"least(CAST("U" AS BYTEA), "C")"#, "BINARY(67108864)"),
            // Snowflake's own binary casts read hex and keep their length.
            // What the query rewrite makes of `::BINARY(3)` and `::VARBINARY`.
            (r#"snowmock_cast_binary("U", 3, false) || "C""#, "BINARY(7)"),
            (
                r#"snowmock_cast_binary("U", 67108864, false) || "C""#,
                "BINARY(67108864)",
            ),
            (
                r#"greatest(snowmock_cast_binary("U", 3, false), "C")"#,
                "BINARY(4)",
            ),
        ]);
    }

    #[test]
    fn a_tagged_binary_concatenation_returns_its_bytes() {
        let engine = Engine::new(PartitionStore::in_memory());
        let res = engine
            .query("SELECT x'41' || x'4243'", vec![], Timestamp::from_micros(0))
            .unwrap();
        assert_eq!(res.columns[0].ty, SfType::Binary { length: 3 });
        assert_eq!(
            res.rows,
            [vec![snowmock_core::Value::Binary(b"ABC".to_vec())]]
        );
    }

    #[test]
    fn binary_conditionals_take_the_longest_length() {
        check(&[
            (r#"greatest("B", "C")"#, "BINARY(8)"),
            (r#"least("C", "B")"#, "BINARY(8)"),
            (r#"greatest("B", NULL)"#, "BINARY(8)"),
            (r#"nullif("C", "B")"#, "BINARY(8)"),
            (r#"nullif("B", NULL)"#, "BINARY(8)"),
            (r#"coalesce("B", "C")"#, "BINARY(8)"),
            (r#"greatest("B" || "B", "C")"#, "BINARY(16)"),
        ]);
    }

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
