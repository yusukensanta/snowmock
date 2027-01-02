//! The length of a string function's result.
//!
//! Snowflake computes a result's length from its arguments' (recorded on
//! Snowflake, #192; `n` is the first argument's length, and a `NULL` or
//! non-string argument counts as `VARCHAR(134217728)`):
//!
//! | Function | Length |
//! |---|---|
//! | `UPPER`, `INITCAP` | 3 times `n` |
//! | `LOWER`, `SUBSTR`, `LEFT`, `RIGHT`, `TRIM`, `LTRIM`, `RTRIM`, `REVERSE`, `SPLIT_PART`, `STRTOK` | `n` |
//! | `\|\|`, `CONCAT` | the sum of the arguments' |
//! | `CONCAT_WS` | the values' sum, plus the separator's between each two |
//! | `CHR` | 1 |
//! | `SOUNDEX`, `SOUNDEX_P123` | 7 |
//! | `INSERT` | 2 times `n`, plus the new string's |
//! | hashes and encodings | [`crate::encodings::length`] |
//! | `TO_CHAR` | 134217728 |
//! | `GREATEST`, `LEAST` | the longest argument's, as a `COALESCE` ([`crate::branches`]) |
//! | `CASE`, `IFF`, `COALESCE`, `NVL`, `NVL2` | the longest branch's (#291) |
//! | `NULLIF` | the same, but `VARCHAR(0)` for a `NULL` first argument |
//! | `LPAD`, `RPAD`, `REPLACE`, `REPEAT`, `REGEXP_REPLACE`, `TRANSLATE` | 134217728 |
//!
//! A `VARIANT` read as text is a `VARCHAR(134217728)` (recorded 2027-01-01, #1716).
//!
//! A binary result has a length too (recorded on Snowflake, #260): `||`,
//! `CONCAT` and `CONCAT_WS` add them up as above, where a `NULL` literal counts
//! as `BINARY(67108864)`; `GREATEST`, `LEAST` and `NULLIF` take the longest.
//!
//! No result is longer than 134217728 characters or 67108864 bytes. The
//! engine's functions have no length,
//! so [`with_lengths`] wraps each such call that a projection returns or a
//! query groups by, at any depth, `ROLLUP`, `CUBE` and `GROUPING SETS` keys
//! included unless the query has a `GROUPING` call, or that `MIN`, `MAX` or `ANY_VALUE` takes, in the function that
//! records it ([`crate::widths::tag`]). A call keeps the name it had in the
//! plan, as [`crate::literal`] does for literals, and one inside another
//! aggregate's arguments, a filter or a sort stays as it is.

use crate::typing::{IsBytes as _, TypeOf as _};
use std::sync::Arc;

use arrow::datatypes::DataType;
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{DFSchema, ScalarValue};
use datafusion::error::Result;
use datafusion::logical_expr::expr::{Alias, Case};
use datafusion::logical_expr::{
    Aggregate, Expr, LogicalPlan, Operator, Projection, ScalarUDF, Values, lit,
};

use crate::widths::{self, Rule, Width};
use crate::{iff, outer_refs, plan_widths, shift};

/// The length of a result Snowflake gives no narrower bound.
const UNBOUNDED: u32 = snowmock_sql::CAST_VARCHAR_LENGTH;

/// The same for bytes: the length of a cast to `BINARY` without one.
const UNBOUNDED_BINARY: u32 = 67_108_864;

/// `plan` with each string function's result length recorded, and with `lists`
/// those of `VALUES` lists of constants ([`list_lengths`]). With `conditionals`,
/// each conditional of text is given its length again ([`conditional`]); a
/// recursive step isn't, or one that returns itself grown would be as long as a
/// string can be.
pub(crate) fn with_lengths(
    plan: LogicalPlan,
    lists: bool,
    conditionals: bool,
) -> Result<LogicalPlan> {
    // A recursive step may grow past the anchor's length (see `plan_widths`).
    if plan.exists(|node| Ok(matches!(node, LogicalPlan::RecursiveQuery(_))))? {
        return Ok(plan);
    }
    let mut recursive = false;
    plan.apply_with_subqueries(|node| {
        recursive |= matches!(node, LogicalPlan::RecursiveQuery(_));
        Ok(TreeNodeRecursion::Continue)
    })?;
    let tag = Arc::new(widths::tag_function());
    let rewrite = |node: LogicalPlan| {
        Ok(Transformed::yes(match node {
            LogicalPlan::Projection(p) => {
                let schema = Arc::clone(p.input.schema());
                let exprs = p
                    .expr
                    .into_iter()
                    .map(|e| sized(&tag, e, &schema, conditionals))
                    .collect();
                LogicalPlan::Projection(Projection::try_new(exprs, p.input)?)
            }
            LogicalPlan::Aggregate(a) => {
                let schema = Arc::clone(a.input.schema());
                // `GROUPING(x)` finds its key by the expression, so the keys
                // of such a query's sets stay as written.
                let grouping = a.aggr_expr.iter().any(|e| {
                    e.exists(|e| {
                        Ok(matches!(e, Expr::AggregateFunction(f) if f.func.name() == "grouping"))
                    })
                    .unwrap_or(true)
                });
                let groups = a
                    .group_expr
                    .into_iter()
                    .map(|e| match e {
                        // The set stays bare; its keys are tagged.
                        Expr::GroupingSet(_) if !grouping => e
                            .map_children(|key| {
                                Ok(Transformed::yes(sized_if_safe(
                                    &tag,
                                    key,
                                    &schema,
                                    conditionals,
                                )))
                            })
                            .map(|t| t.data),
                        Expr::GroupingSet(_) => Ok(e),
                        // A conditional has another length here than the one it
                        // was planned with, and so would no longer be found.
                        e if grouping => Ok(named(e, |e| with_tags(&tag, e, &schema, false))),
                        e => Ok(sized(&tag, e, &schema, conditionals)),
                    })
                    .collect::<Result<_>>()?;
                let calls = a
                    .aggr_expr
                    .into_iter()
                    .map(|e| match &e {
                        // Their result is as long as their argument. Other
                        // aggregates are matched by their shape later.
                        Expr::AggregateFunction(f)
                            if matches!(f.func.name(), "min" | "max" | "any_value") =>
                        {
                            sized_if_safe(&tag, e, &schema, conditionals)
                        }
                        _ => e,
                    })
                    .collect();
                LogicalPlan::Aggregate(Aggregate::try_new(a.input, groups, calls)?)
            }
            LogicalPlan::Values(list) if lists => list_lengths(list)?,
            // A parent's schema is built from its inputs', so it is rebuilt
            // to carry the lengths up.
            other if conditionals => plan_widths::as_wide(other.recompute_schema()?)?,
            other => other.recompute_schema()?,
        }))
    };
    // Also in the subqueries of expressions, as for literals (#333). Not when
    // one of them recurses, whose step is to stay as it is.
    let rewritten = if recursive {
        plan.transform_up(rewrite)
    } else {
        outer_refs::transform_up(plan, rewrite)
    };
    rewritten.map(|t| t.data)
}

/// `list` with each column of string or binary constants, and `NULL`s, given
/// the longest length of its cells (recorded 2026-12-27). Other lists are typed
/// cell by cell ([`crate::list_cells`]), which one whose cells are all alike
/// isn't. The length goes on the list's own schema: a projection over it would
/// change where [`crate::guard`] evaluates the conditions.
fn list_lengths(mut list: Values) -> Result<LogicalPlan> {
    let no_columns = DFSchema::empty();
    let mut fields = Vec::with_capacity(list.schema.fields().len());
    for (at, (qualifier, field)) in list.schema.iter().enumerate() {
        let cells = list.values.iter().filter_map(|row| row.get(at));
        let widths = cells
            .map(|cell| match cell {
                // A `NULL` of any type, once the list has one for its columns.
                Expr::Literal(value, _) if value.is_null() => Ok(Width::Null),
                Expr::Literal(..) => Width::of_expr(cell, &no_columns),
                _ => Ok(Width::Other),
            })
            .collect::<Result<Vec<_>>>()?;
        let width = widths::widest(&widths, Rule::Union)
            .filter(|width| matches!(width, Width::Text(_) | Width::Binary(_)));
        let field = match width {
            Some(width) => Arc::new(widths::field_with(field, Some(width))),
            None => Arc::clone(field),
        };
        fields.push((qualifier.cloned(), field));
    }
    let metadata = list.schema.metadata().clone();
    list.schema = Arc::new(DFSchema::new_with_metadata(fields, metadata)?);
    Ok(LogicalPlan::Values(list))
}

/// [`sized`], but for an expression with `LOWER`, which can be longer than its
/// argument (`'İ'` gives two characters): a `CREATE TABLE … AS` would refuse
/// such a value where Snowflake takes it (recorded 2026-12-26).
fn sized_if_safe(tag: &Arc<ScalarUDF>, expr: Expr, schema: &DFSchema, conditionals: bool) -> Expr {
    let lower = |e: &Expr| Ok(matches!(e, Expr::ScalarFunction(f) if f.name() == "lower"));
    if expr.exists(lower).unwrap_or(true) {
        return expr;
    }
    sized(tag, expr, schema, conditionals)
}

/// `expr` with each string function in it tagged and each conditional of text
/// given its length if `conditionals`, under the name it had.
fn sized(tag: &Arc<ScalarUDF>, expr: Expr, schema: &DFSchema, conditionals: bool) -> Expr {
    named(expr, |e| with_tags(tag, e, schema, conditionals))
}

/// `expr` tagged, and whether that changed it. Conditionals are left as they
/// are without `conditionals`.
fn with_tags(
    tag: &Arc<ScalarUDF>,
    expr: Expr,
    schema: &DFSchema,
    conditionals: bool,
) -> (Expr, bool) {
    expr.clone()
        .transform_up(|node| {
            if conditionals && let Ok(Some(again)) = conditional(tag, &node, schema) {
                return Ok(Transformed::yes(again));
            }
            Ok(tagged(tag, node, schema))
        })
        .map_or((expr, false), |t| (t.data, t.transformed))
}

/// `expr` rewritten, under the name it had.
fn named(expr: Expr, rewrite: impl Fn(Expr) -> (Expr, bool)) -> Expr {
    match expr {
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
    let binary = match node.type_of(schema) {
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

/// `node` with the length of its longest branch, if it is a `CASE`, `IFF`,
/// `COALESCE`, `NVL` or `NVL2` of text. Those are typed while the statement is
/// planned, when literals, string functions and `VALUES` lists don't have
/// their lengths yet. `None` if it is no conditional that says a length.
fn conditional(tag: &Arc<ScalarUDF>, node: &Expr, schema: &DFSchema) -> Result<Option<Expr>> {
    // `IFF` has its length in a sized cast around its `CASE`, the others in a
    // tag. A cast that was written is around neither.
    let (value, iff, now) = match widths::tagged_length(node) {
        Some((value, now)) => (value, false, now),
        None => match node {
            Expr::ScalarFunction(f) if f.name() == crate::sized::varchar_cast().name() => {
                match f.args.as_slice() {
                    [
                        value @ Expr::Case(case),
                        Expr::Literal(ScalarValue::Int64(Some(now)), _),
                        ..,
                    ] if is_iff(case) => (value, true, *now),
                    _ => return Ok(None),
                }
            }
            _ => return Ok(None),
        },
    };
    let text = matches!(
        value.type_of(schema)?,
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View | DataType::Null
    );
    if !text || matches!(value, Expr::Case(case) if shift::is_rewritten(case)) {
        return Ok(None);
    }
    let Some(mut branches) = widths::branches(value) else {
        return Ok(None);
    };
    let null = Expr::Literal(ScalarValue::Null, None);
    if matches!(value, Expr::Case(case) if case.else_expr.is_none()) {
        branches.push(&null);
    }
    let Some(Width::Text(length)) =
        widths::widest(&branch_widths(&branches, schema)?, Rule::Conditional)
    else {
        return Ok(None);
    };
    // One that says it already stays as it is: a changed one has an alias.
    if i64::from(length) == now {
        return Ok(None);
    }
    Ok(Some(match node {
        Expr::ScalarFunction(f) if iff => {
            let mut f = f.clone();
            if let Some(n) = f.args.get_mut(1) {
                *n = lit(i64::from(length));
            }
            Expr::ScalarFunction(f)
        }
        _ => widths::tag(tag, value.clone(), Some(Width::Text(length))),
    }))
}

/// Whether `case` is one that an `IFF` was planned as.
fn is_iff(case: &Case) -> bool {
    matches!(
        case.when_then_expr.as_slice(),
        [(when, _)] if matches!(&**when, Expr::ScalarFunction(f) if f.name() == iff::CONDITION)
    )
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
pub(crate) fn binary_length_of(expr: &Expr, schema: &DFSchema) -> Result<Option<Width>> {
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
        "left" | "right" | "reverse" | "substr" => args
            .first()
            .map(|a| binary_length(a, schema).map(Width::Binary))
            .transpose()?,
        "lpad" | "rpad" | "bitand" | "bitor" | "bitxor" | "bitnot" | "bitshiftleft"
        | "bitshiftright" | "bit_and" | "bit_or" | "bit_xor" | "bit_not" | "bit_shiftleft"
        | "bit_shiftright" => Some(Width::Binary(UNBOUNDED_BINARY)),
        "insert" => {
            let of = |i: usize| {
                args.get(i)
                    .map_or(Ok(UNBOUNDED_BINARY), |a| binary_length(a, schema))
            };
            let sum = of(0)?.saturating_mul(2).saturating_add(of(3)?);
            Some(Width::Binary(sum.min(UNBOUNDED_BINARY)))
        }
        // `NULLIF(NULL, b)` is left as the engine types it: Snowflake's
        // `VARCHAR(0)` isn't a length of bytes.
        "greatest" | "least" | "nullif"
            if !(name == "nullif" && args.first().is_some_and(|a| is_null(a))) =>
        {
            widths::widest(&branch_widths(&args, schema)?, Rule::Conditional)
        }
        _ => encoding_length(name, &args, schema)?
            .map(|length| Width::Binary(length.min(UNBOUNDED_BINARY))),
    })
}

/// The length of the result of a hash or an encoding ([`crate::encodings`]).
fn encoding_length(name: &str, args: &[&Expr], schema: &DFSchema) -> Result<Option<u32>> {
    let Some(value) = args.first() else {
        return Ok(None);
    };
    // A character has up to 4 bytes.
    let (bytes, characters) = if value.type_of(schema)?.is_bytes() {
        (u64::from(binary_length(value, schema)?), 0)
    } else {
        let characters = u64::from(text_length(value, schema)?);
        (characters * 4, characters)
    };
    let line = match args.get(1) {
        Some(Expr::Literal(ScalarValue::Int64(line), _)) => {
            u64::try_from(line.unwrap_or(1)).ok().filter(|n| *n > 0)
        }
        _ => None,
    };
    let length = crate::encodings::length(name, bytes, characters, line);
    Ok(length.map(|n| u32::try_from(n).unwrap_or(u32::MAX)))
}

/// The length `expr` counts for as an argument of a binary result: the longest
/// for a `NULL` literal or anything without one.
fn binary_length(expr: &Expr, schema: &DFSchema) -> Result<u32> {
    if is_null(expr) {
        return Ok(UNBOUNDED_BINARY);
    }
    Ok(match Width::of_expr(expr, schema)? {
        Width::Binary(n) => n,
        _ => UNBOUNDED_BINARY,
    })
}

/// What each of `args` contributes to a conditional-like function's result.
fn branch_widths(args: &[&Expr], schema: &DFSchema) -> Result<Vec<Width>> {
    args.iter().map(|a| branch_width(a, schema)).collect()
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
        | "split_part" | "strtok" => first()?,
        // The longer of the text and the pattern.
        "regexp_substr" => {
            let pattern = args
                .get(1)
                .map_or(Ok(UNBOUNDED), |a| text_length(a, schema))?;
            first()?.max(pattern)
        }
        "concat" | "snowmock_concat" => args.iter().try_fold(0_u32, |sum, a| {
            text_length(a, schema).map(|n| sum.saturating_add(n))
        })?,
        "concat_ws" => concat_ws_length(&args, |a| text_length(a, schema))?,
        "chr" => 1,
        "soundex" | "soundex_p123" => 7,
        "uuid_string" => 36,
        // Snowflake counts the string for each of its two parts.
        "insert" => {
            let new = args
                .get(3)
                .map_or(Ok(UNBOUNDED), |a| text_length(a, schema))?;
            first()?.saturating_mul(2).saturating_add(new)
        }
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
        _ => match encoding_length(name, &args, schema)? {
            Some(length) => length,
            None => return Ok(None),
        },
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
    if from_another_type(expr, schema)? {
        return Ok(Width::Text(UNBOUNDED));
    }
    Width::of_expr(expr, schema)
}

/// Whether `expr` is the engine's cast to text of a value of another type, which can be
/// as long as a text can be.
fn from_another_type(expr: &Expr, schema: &DFSchema) -> Result<bool> {
    let Expr::Cast(cast) = expr else {
        return Ok(false);
    };
    Ok(cast.field.data_type().is_string() && !cast.expr.type_of(schema)?.is_string())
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
            c.expr.type_of(schema)?,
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

    // Recorded on Snowflake 2026-12-26 (#230, #260).
    #[test]
    fn strtok_and_aggregates_have_lengths() {
        check(&[
            (r#"strtok("U", ',', 1)"#, "VARCHAR(5)"),
            (r#"max(upper("U"))"#, "VARCHAR(15)"),
            (r#"min(initcap("U"))"#, "VARCHAR(15)"),
            (r#"max(substr("U", 1, 2))"#, "VARCHAR(5)"),
            (r#"max("U" || "S")"#, "VARCHAR(25)"),
        ]);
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
            (r#"left("B", 2)"#, "BINARY(8)"),
            (r#"right("B" || "C", 2)"#, "BINARY(12)"),
            (r"reverse(x'C3A9')", "BINARY(2)"),
            (r#"substr("B", 2)"#, "BINARY(8)"),
            (r#"lpad("B", 7, "C")"#, "BINARY(67108864)"),
            (r#"rpad("B", 7, "C")"#, "BINARY(67108864)"),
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
    fn hexadecimal_text_counts_as_its_binary_type() {
        // The engine's own cast takes the characters for bytes. Snowflake has
        // no `BYTEA`.
        let engine = Engine::new(PartitionStore::in_memory());
        let e = engine
            .describe(
                "SELECT CAST('ab' AS BYTEA) || x'41'",
                vec![],
                Timestamp::from_micros(0),
            )
            .unwrap_err();
        assert_eq!(e.code, "SNOWMOCK-0001");
        check(&[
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
