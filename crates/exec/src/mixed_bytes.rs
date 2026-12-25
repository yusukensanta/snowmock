//! Expressions that mix binary values and strings.
//!
//! Snowflake converts neither to the other on its own. In a comparison, a
//! conditional or a function that takes values of one type, the first value
//! decides what the others have to be (`001038`); `||`, `CONCAT` and `LIKE`
//! take no such arguments (`001044`); and the branches of a set operation have
//! to agree (`001790`). Recorded on 2026-12-25 (#466,
//! `crates/service/tests/recorded/binary_mixes.txt`).
//!
//! The engine takes the characters of a string for bytes, or the other way
//! round, and answers. [`check`] finds the mixes before it has added the casts
//! for that, while the types are still those of the statement.
//! [`crate::as_text::no_characters_as_bytes`] finds what is left.

use arrow::datatypes::DataType;
use datafusion::common::tree_node::{TreeNode, TreeNodeRecursion};
use datafusion::common::{DFSchema, ScalarValue};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::{Expr, ExprSchemable, LogicalPlan, Operator};
use snowmock_core::{SfError, SfType};

use crate::as_text::cell_type;
use crate::ltz::input_schema;
use crate::{now, sf_type_of, sized};

/// Whether `plan` has a binary value anywhere. Most statements don't, and need
/// no look at their types.
pub(crate) fn has_bytes(plan: &LogicalPlan) -> Result<bool> {
    let mut found = false;
    plan.apply_with_subqueries(|node| {
        let fields = |schema: &DFSchema| schema.fields().iter().any(|f| f.data_type().is_binary());
        found |= fields(node.schema())
            || matches!(node, LogicalPlan::TableScan(scan)
                if scan.source.schema().fields().iter().any(|f| f.data_type().is_binary()));
        if !found {
            node.apply_expressions(|expr| {
                expr.apply(|e| {
                    found |= match e {
                        Expr::Literal(value, _) => value.data_type().is_binary(),
                        Expr::ScalarFunction(f) => f.func.name() == sized::binary_cast().name(),
                        _ => false,
                    };
                    Ok(if found {
                        TreeNodeRecursion::Stop
                    } else {
                        TreeNodeRecursion::Continue
                    })
                })
            })?;
        }
        Ok(if found {
            TreeNodeRecursion::Stop
        } else {
            TreeNodeRecursion::Continue
        })
    })?;
    Ok(found)
}

fn failed(code: &str, state: &str, message: String) -> DataFusionError {
    DataFusionError::External(Box::new(SfError::new(code, state, message)))
}

/// Whether a value of type `ty` is bytes; `None` for one that is neither bytes
/// nor text.
fn is_bytes(ty: &DataType) -> Option<bool> {
    match ty {
        ty if ty.is_binary() => Some(true),
        ty if ty.is_string() => Some(false),
        _ => None,
    }
}

/// The type of `expr`, as Snowflake's errors name it.
fn type_name(expr: &Expr, schema: &DFSchema) -> Result<String> {
    if matches!(expr, Expr::Literal(..)) {
        return Ok(cell_type(expr, &expr.get_type(schema)?).to_string());
    }
    let (_, field) = expr.to_field(schema)?;
    Ok(sf_type_of(field.data_type())
        .map(|ty| sized::with_length(now::with_scale(ty, &field), &field))
        .map_or_else(
            |_| field.data_type().to_string(),
            |ty: SfType| ty.to_string(),
        ))
}

/// `expr` as Snowflake's errors show it, as far as the engine still knows how
/// it was written.
fn written(expr: &Expr) -> String {
    match expr {
        Expr::Literal(ScalarValue::Utf8(Some(t)), _) => format!("'{}'", t.replace('\'', "''")),
        Expr::Literal(ScalarValue::Binary(Some(b)), _) => {
            format!("X'{}'", snowmock_core::civil::hex_text(b))
        }
        Expr::Column(c) => match &c.relation {
            Some(relation) => format!("{}.{}", relation.table(), c.name),
            None => c.name.clone(),
        },
        other => other.schema_name().to_string(),
    }
}

/// `001038` when one of `values` is bytes and the first that is either is text,
/// or the other way round. Values of other types are the engine's matter.
fn same_kind<'a>(values: impl IntoIterator<Item = &'a Expr>, schema: &DFSchema) -> Result<()> {
    let mut first: Option<(&Expr, bool)> = None;
    for value in values {
        let Some(bytes) = is_bytes(&value.get_type(schema)?) else {
            continue;
        };
        match first {
            None => first = Some((value, bytes)),
            Some((expected, kind)) if kind != bytes => {
                return Err(mismatch(
                    &written(value),
                    &type_name(value, schema)?,
                    &type_name(expected, schema)?,
                ));
            }
            Some(_) => {}
        }
    }
    Ok(())
}

fn mismatch(value: &str, got: &str, expected: &str) -> DataFusionError {
    failed(
        "001038",
        "22023",
        format!(
            "SQL compilation error:\nCan not convert parameter '{value}' of type [{got}] into \
             expected type [{expected}]"
        ),
    )
}

/// `001044` when bytes and text are both among the arguments of `function`.
fn no_mix(function: &str, args: &[&Expr], schema: &DFSchema) -> Result<()> {
    let kinds = args
        .iter()
        .map(|a| Ok(is_bytes(&a.get_type(schema)?)))
        .collect::<Result<Vec<_>>>()?;
    if !(kinds.contains(&Some(true)) && kinds.contains(&Some(false))) {
        return Ok(());
    }
    let types = args
        .iter()
        .map(|a| type_name(a, schema))
        .collect::<Result<Vec<_>>>()?;
    Err(failed(
        "001044",
        "42P13",
        format!(
            "SQL compilation error: error line 0 at position 0\nInvalid argument types for \
             function '{function}': ({})",
            types.join(", ")
        ),
    ))
}

/// Checks `expr` itself, not what is inside it.
fn check_expr(expr: &Expr, schema: &DFSchema) -> Result<()> {
    match expr {
        Expr::BinaryExpr(b) if b.op == Operator::StringConcat => {
            no_mix("||", &[&b.left, &b.right], schema)
        }
        Expr::BinaryExpr(b) if b.op.supports_propagation() || is_distinct(b.op) => {
            same_kind([b.left.as_ref(), b.right.as_ref()], schema)
        }
        Expr::Like(l) => no_mix("LIKE", &[&l.expr, &l.pattern], schema),
        Expr::Between(b) => same_kind([b.expr.as_ref(), &b.low, &b.high], schema),
        Expr::InList(l) => same_kind(std::iter::once(l.expr.as_ref()).chain(&l.list), schema),
        Expr::InSubquery(q) => {
            let query = &q.subquery.subquery;
            let field = query.schema().field(0);
            let expected = q.expr.get_type(schema)?;
            match (is_bytes(&expected), is_bytes(field.data_type())) {
                (Some(a), Some(b)) if a != b => {
                    let column = Expr::Column(query.schema().columns()[0].clone());
                    let got = type_name(&column, query.schema())?;
                    Err(mismatch(
                        "ANY(SELECT ...)",
                        &got,
                        &type_name(&q.expr, schema)?,
                    ))
                }
                _ => Ok(()),
            }
        }
        Expr::Case(c) => {
            if let Some(value) = &c.expr {
                let whens = c.when_then_expr.iter().map(|(when, _)| when.as_ref());
                same_kind(std::iter::once(value.as_ref()).chain(whens), schema)?;
            }
            let results = c.when_then_expr.iter().map(|(_, then)| then.as_ref());
            same_kind(results.chain(c.else_expr.as_deref()), schema)
        }
        Expr::ScalarFunction(f) => {
            let args = f.args.as_slice();
            match f.func.name() {
                "coalesce" | "nvl" | "nullif" | "greatest" | "least" => same_kind(args, schema),
                // The first argument is only looked at for being NULL.
                "nvl2" => same_kind(args.iter().skip(1), schema),
                name @ ("concat" | "concat_ws") => {
                    let args: Vec<_> = args.iter().collect();
                    no_mix(&name.to_uppercase(), &args, schema)
                }
                _ => Ok(()),
            }
        }
        _ => Ok(()),
    }
}

fn is_distinct(op: Operator) -> bool {
    matches!(op, Operator::IsDistinctFrom | Operator::IsNotDistinctFrom)
}

/// The output column at `index` of one branch of a set operation, without the
/// cast that the engine has put around it for the other branches.
fn branch(input: &LogicalPlan, index: usize) -> Result<(String, Option<bool>)> {
    if let LogicalPlan::Projection(p) = input
        && let Some(mut expr) = p.expr.get(index)
    {
        while let Expr::Alias(alias) = expr {
            expr = &alias.expr;
        }
        if let Expr::Cast(c) = expr {
            expr = &c.expr;
        }
        let schema = p.input.schema();
        return Ok((type_name(expr, schema)?, is_bytes(&expr.get_type(schema)?)));
    }
    let column = Expr::Column(input.schema().columns()[index].clone());
    let ty = column.get_type(input.schema())?;
    Ok((type_name(&column, input.schema())?, is_bytes(&ty)))
}

/// Fails with Snowflake's error for a statement that mixes bytes and text.
pub(crate) fn check(plan: &LogicalPlan) -> Result<()> {
    plan.apply_with_subqueries(|node| {
        if let LogicalPlan::Union(union) = node {
            for index in 0..union.schema.fields().len() {
                let mut first: Option<(String, bool)> = None;
                for input in &union.inputs {
                    let (ty, Some(bytes)) = branch(input, index)? else {
                        continue;
                    };
                    match &first {
                        None => first = Some((ty, bytes)),
                        Some((before, kind)) if *kind != bytes => {
                            return Err(failed(
                                "001790",
                                "42601",
                                format!(
                                    "SQL compilation error:\ninconsistent data type for result \
                                     columns for set operator input branches, expected {ty}, got \
                                     {before}"
                                ),
                            ));
                        }
                        Some(_) => {}
                    }
                }
            }
        }
        let schema = input_schema(node)?;
        if let LogicalPlan::Join(join) = node {
            for (left, right) in &join.on {
                same_kind([left, right], &schema)?;
            }
        }
        node.apply_expressions(|expr| {
            expr.apply(|e| {
                check_expr(e, &schema)?;
                Ok(TreeNodeRecursion::Continue)
            })
        })
    })
    .map(drop)
}
