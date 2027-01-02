//! Expressions that mix binary values and strings.
//!
//! Snowflake converts neither to the other on its own. In a comparison, a
//! conditional or a function that takes values of one type, the first value
//! decides what the others have to be (`001038`); `||`, `CONCAT`, `LIKE`,
//! `LPAD` and `RPAD` take no such arguments (`001044`); and the branches of a
//! set operation have to agree (`001790`). Recorded on 2026-12-25 (#466,
//! `crates/service/tests/recorded/binary_mixes.txt`).
//!
//! The engine takes the characters of a string for bytes, or the other way
//! round, and answers. [`check`] finds the mixes before it has added the casts
//! for that, while the types are still those of the statement.
//! [`crate::as_text::no_characters_as_bytes`] finds what is left.

use crate::typing::{IsBytes as _, TypeOf as _};
use arrow::datatypes::DataType;
use datafusion::common::NullEquality;
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{DFSchema, ScalarValue};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::{
    Expr, ExprSchemable, LogicalPlan, Operator, WindowFunctionDefinition,
};
use snowmock_core::{SfError, SfType};

use crate::as_text::cell_type;
use crate::ltz::input_schema;
use crate::text_lengths::binary_length_of;
use crate::widths::{self, Width};
use crate::{concat, now, sf_type_of, sized};

/// Whether `plan` has a binary value anywhere. Most statements don't, and need
/// no look at their types.
pub(crate) fn has_bytes(plan: &LogicalPlan) -> Result<bool> {
    let mut found = false;
    plan.apply_with_subqueries(|node| {
        let fields = |schema: &DFSchema| schema.fields().iter().any(|f| f.data_type().is_bytes());
        found |= fields(node.schema())
            || matches!(node, LogicalPlan::TableScan(scan)
                if scan.source.schema().fields().iter().any(|f| f.data_type().is_bytes()));
        if !found {
            node.apply_expressions(|expr| {
                expr.apply(|e| {
                    found |= match e {
                        Expr::Literal(value, _) => value.data_type().is_bytes(),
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
        ty if ty.is_bytes() => Some(true),
        ty if ty.is_string() => Some(false),
        _ => None,
    }
}

/// Whether one of the types is bytes where the other is text. Tuples are
/// compared value by value.
fn clash(a: &DataType, b: &DataType) -> bool {
    match (a, b) {
        (DataType::Struct(a), DataType::Struct(b)) => a
            .iter()
            .zip(b)
            .any(|(a, b)| clash(a.data_type(), b.data_type())),
        _ => matches!((is_bytes(a), is_bytes(b)), (Some(a), Some(b)) if a != b),
    }
}

/// The values of a tuple: `(x, v)`.
fn tuple(expr: &Expr) -> Option<&[Expr]> {
    match expr {
        Expr::ScalarFunction(f) if f.func.name() == "struct" => Some(&f.args),
        _ => None,
    }
}

/// The type of `expr`, as Snowflake's errors name it.
pub(crate) fn type_name(expr: &Expr, schema: &DFSchema) -> Result<String> {
    if let Some(values) = tuple(expr) {
        let types = values
            .iter()
            .map(|v| type_name(v, schema))
            .collect::<Result<Vec<_>>>()?;
        return Ok(format!("ROW({})", types.join(", ")));
    }
    if let Expr::Literal(ScalarValue::Int64(Some(n)), _) = expr {
        let digits = n.unsigned_abs().checked_ilog10().unwrap_or(0) + 1;
        return Ok(format!("NUMBER({digits},0)"));
    }
    if matches!(expr, Expr::Literal(..)) {
        return Ok(cell_type(expr, &expr.type_of(schema)?).to_string());
    }
    let (_, field) = expr.to_field(schema)?;
    if field.data_type().is_bytes()
        && let Some(Width::Binary(length)) = binary_length_of(expr, schema)?
    {
        return Ok(SfType::Binary { length }.to_string());
    }
    Ok(sf_type_of(field.data_type())
        .map(|ty| sized::with_length(now::with_scale(ty, &field), &field))
        .map_or_else(
            |_| field.data_type().to_string(),
            |ty: SfType| ty.to_string(),
        ))
}

/// `expr` as Snowflake's errors show it, as far as the engine still knows how
/// it was written.
pub(crate) fn written(expr: &Expr) -> String {
    let expr = crate::variant::unkept(expr);
    if let Some(values) = tuple(expr) {
        let values: Vec<_> = values.iter().map(written).collect();
        return format!("ROW({})", values.join(", "));
    }
    match expr {
        Expr::Literal(ScalarValue::Utf8(Some(t)), _) => format!("'{}'", t.replace('\'', "''")),
        Expr::Literal(ScalarValue::Binary(Some(b)), _) => {
            format!("X'{}'", snowmock_core::civil::hex_text(b))
        }
        Expr::Literal(value, _)
            if value.data_type().is_numeric() || value.data_type() == DataType::Boolean =>
        {
            value.to_string().to_uppercase()
        }
        // A `VARIANT` read as another type.
        Expr::ScalarFunction(f)
            if f.func.name() == crate::variant::SCALAR
                && let [value, Expr::Literal(ScalarValue::Utf8(Some(to)), _), ..] =
                    f.args.as_slice() =>
        {
            format!("CAST({} AS {to})", written(value))
        }
        Expr::Column(c) => match &c.relation {
            Some(relation) => format!("{}.{}", relation.table(), c.name),
            None => c.name.clone(),
        },
        other => {
            let plain = other.clone().transform_up(|e| {
                Ok(match widths::untagged(&e) {
                    inner if std::ptr::eq(inner, &raw const e) => Transformed::no(e),
                    inner => Transformed::yes(inner.clone()),
                })
            });
            plain.map_or_else(
                |_| other.schema_name().to_string(),
                |t| t.data.schema_name().to_string(),
            )
        }
    }
}

/// `001038` when one of `values` is bytes and the first that is either is text,
/// or the other way round. Values of other types are the engine's matter.
pub(crate) fn same_kind<'a>(
    values: impl IntoIterator<Item = &'a Expr>,
    schema: &DFSchema,
) -> Result<()> {
    let mut first: Option<(&Expr, DataType)> = None;
    for value in values {
        let ty = value.type_of(schema)?;
        if is_bytes(&ty).is_none() && !matches!(ty, DataType::Struct(_)) {
            continue;
        }
        match &first {
            None => first = Some((value, ty)),
            Some((expected, kind)) if clash(kind, &ty) => {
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

/// `001038`: `value` is not of the type of `first`, the value that decides.
pub(crate) fn unlike(first: &Expr, value: &Expr, schema: &DFSchema) -> Result<DataFusionError> {
    Ok(mismatch(
        &written(value),
        &type_name(value, schema)?,
        &type_name(first, schema)?,
    ))
}

/// [`unlike`] for `x IN (query)`.
pub(crate) fn unlike_query(
    x: &Expr,
    schema: &DFSchema,
    query: &LogicalPlan,
) -> Result<DataFusionError> {
    let column = Expr::Column(query.schema().columns()[0].clone());
    Ok(mismatch(
        "ANY(SELECT ...)",
        &type_name(&column, query.schema())?,
        &type_name(x, schema)?,
    ))
}

/// `001044` for `function`, which doesn't take values of the types of `args`
/// together.
pub(crate) fn no_such_arguments(
    function: &str,
    args: &[Expr],
    schema: &DFSchema,
) -> Result<DataFusionError> {
    Ok(invalid_arguments(function, &type_names(args, schema)?))
}

/// `001790` for `later`, a column of a set operation, after `before`.
pub(crate) fn unlike_columns(
    before: (&Expr, &DFSchema),
    later: (&Expr, &DFSchema),
) -> Result<DataFusionError> {
    Ok(inconsistent(
        &type_name(later.0, later.1)?,
        &type_name(before.0, before.1)?,
    ))
}

/// `001044` when bytes and text are both among the arguments of `function`.
fn no_mix(function: &str, args: &[&Expr], schema: &DFSchema) -> Result<()> {
    let kinds = args
        .iter()
        .map(|a| Ok(is_bytes(&a.type_of(schema)?)))
        .collect::<Result<Vec<_>>>()?;
    if !(kinds.contains(&Some(true)) && kinds.contains(&Some(false))) {
        return Ok(());
    }
    Err(invalid_arguments(
        function,
        &type_names(args.iter().copied(), schema)?,
    ))
}

/// The types of `args`, as Snowflake's errors list them.
pub(crate) fn type_names<'a>(
    args: impl IntoIterator<Item = &'a Expr>,
    schema: &DFSchema,
) -> Result<String> {
    let types: Vec<_> = args
        .into_iter()
        .map(|a| type_name(a, schema))
        .collect::<Result<_>>()?;
    Ok(types.join(", "))
}

/// `001044` for `function`, which doesn't take arguments of these `types`.
pub(crate) fn invalid_arguments(function: &str, types: &str) -> DataFusionError {
    failed(
        "001044",
        "42P13",
        format!(
            "SQL compilation error: error line 0 at position 0\nInvalid argument types for \
             function '{function}': ({types})"
        ),
    )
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
        Expr::Like(l) => {
            let pattern = concat::written_pattern(&l.pattern);
            no_mix("LIKE", &[&l.expr, pattern], schema)
        }
        Expr::Between(b) => same_kind([b.expr.as_ref(), &b.low, &b.high], schema),
        Expr::InList(l) => same_kind(std::iter::once(l.expr.as_ref()).chain(&l.list), schema),
        Expr::InSubquery(q) => {
            let query = &q.subquery.subquery;
            let field = query.schema().field(0);
            let expected = q.expr.type_of(schema)?;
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
            // `LAG` or `LEAD` with a default, whose value comes first.
            if let Some(value @ Expr::Column(column)) = c.else_expr.as_deref()
                && column.name.starts_with(crate::shift::VALUE)
            {
                return same_kind(std::iter::once(value).chain(results), schema);
            }
            same_kind(results.chain(c.else_expr.as_deref()), schema)
        }
        Expr::ScalarFunction(f) => {
            let args = f.args.as_slice();
            match f.func.name() {
                "snowmock_concat" => no_mix("||", &args.iter().collect::<Vec<_>>(), schema),
                "coalesce" | "nvl" | "nullif" | "greatest" | "least" => same_kind(args, schema),
                // The first argument is only looked at for being NULL.
                "nvl2" => same_kind(args.iter().skip(1), schema),
                name @ ("concat" | "concat_ws" | "startswith" | "endswith" | "contains") => {
                    let args: Vec<_> = args.iter().collect();
                    no_mix(&name.to_uppercase(), &args, schema)
                }
                // Without a pad, only a string can be padded, with spaces.
                name @ ("lpad" | "rpad") => {
                    let kind = |i: usize| match args.get(i) {
                        Some(arg) => Ok(is_bytes(&arg.type_of(schema)?)),
                        None => Ok::<_, DataFusionError>(Some(false)),
                    };
                    if matches!((kind(0)?, kind(2)?), (Some(a), Some(b)) if a != b) {
                        let types = type_names(args, schema)?;
                        return Err(invalid_arguments(&name.to_uppercase(), &types));
                    }
                    Ok(())
                }
                // Snowflake's `REPEAT` is an `LPAD` of `''`, says its error.
                "repeat" => match args.first() {
                    Some(value) if is_bytes(&value.type_of(schema)?) == Some(true) => {
                        let value = type_name(value, schema)?;
                        let types = format!("VARCHAR(1), NUMBER(19,0), {value}");
                        Err(invalid_arguments("LPAD", &types))
                    }
                    _ => Ok(()),
                },
                _ => Ok(()),
            }
        }
        Expr::WindowFunction(f) => match (&f.fun, f.params.args.as_slice()) {
            (WindowFunctionDefinition::WindowUDF(udf), [value, _, default])
                if matches!(udf.name(), "lag" | "lead") =>
            {
                same_kind([value, default], schema)
            }
            _ => Ok(()),
        },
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
        return Ok((type_name(expr, schema)?, is_bytes(&expr.type_of(schema)?)));
    }
    let column = Expr::Column(input.schema().columns()[index].clone());
    let ty = column.type_of(input.schema())?;
    Ok((type_name(&column, input.schema())?, is_bytes(&ty)))
}

/// `001790`: the branches of a set operation have columns of both kinds. The
/// message has the later branch as the expected one.
fn inconsistent(later: &str, before: &str) -> DataFusionError {
    failed(
        "001790",
        "42601",
        format!(
            "SQL compilation error:\ninconsistent data type for result columns for set operator \
             input branches, expected {later}, got {before}"
        ),
    )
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
                            return Err(inconsistent(&ty, before));
                        }
                        Some(_) => {}
                    }
                }
            }
        }
        let schema = input_schema(node)?;
        if let LogicalPlan::Join(join) = node {
            // `EXCEPT` and `INTERSECT` are joins in which NULLs are equal.
            let is_set = join.null_equality == NullEquality::NullEqualsNull;
            for (left, right) in &join.on {
                if is_set && clash(&left.type_of(&schema)?, &right.type_of(&schema)?) {
                    return Err(inconsistent(
                        &type_name(right, &schema)?,
                        &type_name(left, &schema)?,
                    ));
                }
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
