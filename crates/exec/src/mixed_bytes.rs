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
    let expr = shown(expr);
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
        Expr::ScalarFunction(f) => called(f.func.name(), &f.args),
        Expr::BinaryExpr(b) => {
            let operator = b.op.to_string();
            let (left, right) = (operand(&b.left, &operator), operand(&b.right, &operator));
            format!("{left} {operator} {right}")
        }
        Expr::Negative(value) => format!("NEGATE({})", written(value)),
        Expr::Not(value) => format!("NOT({})", written(value)),
        Expr::Cast(cast) => converted(&cast.expr, cast.field.data_type()),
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

/// `expr` without what is around it and not shown: what only snowmock and the engine
/// put there, and the casts that [`converted`] leaves out.
fn shown(mut expr: &Expr) -> &Expr {
    loop {
        let inner = widths::untagged(crate::variant::unkept(expr));
        let inner = match inner {
            Expr::Alias(alias) => &*alias.expr,
            Expr::Cast(cast) if is_left_out(&cast.expr, cast.field.data_type()) => &*cast.expr,
            Expr::ScalarFunction(f) => match f.args.first() {
                Some(value) if is_wrapper(f.func.name()) => value,
                _ => inner,
            },
            _ => inner,
        };
        if std::ptr::eq(inner, expr) {
            return expr;
        }
        expr = inner;
    }
}

/// Whether an error shows nothing of a cast of `value` to `ty`. One between numbers
/// shows only around a literal: the engine adds others.
fn is_left_out(value: &Expr, ty: &DataType) -> bool {
    if ty.is_integer() || matches!(ty, DataType::Decimal128(..)) {
        return !matches!(value, Expr::Literal(..));
    }
    !(ty.is_string() || matches!(ty, DataType::Float64 | DataType::Date32))
}

/// Whether the engine's function `name` stands around a value without a trace in the
/// statement, or as a cast to a type whose form in an error isn't recorded.
fn is_wrapper(name: &str) -> bool {
    matches!(
        name,
        "snowmock_nullable"
            | "snowmock_iff_condition"
            | "snowmock_condition"
            | "snowmock_kept"
            | "snowmock_widen"
            | "snowmock_variant_ltz"
            | "snowmock_plus"
            | "snowmock_time_scale"
            | "snowmock_timestamp_scale"
            | "snowmock_timestamp_tz"
            | "snowmock_to_ltz"
    ) || name.starts_with("snowmock_") && name.ends_with("_arg")
}

/// A cast of `value` to `ty` as the function that Snowflake makes of it.
/// [`shown`] has dropped the others.
fn converted(value: &Expr, ty: &DataType) -> String {
    let (is_null, is_literal) = match value {
        Expr::Literal(value, _) => (value.is_null(), true),
        _ => (false, false),
    };
    let value = written(value);
    let (null, function) = match ty {
        ty if ty.is_string() => ("TEXT", "TO_CHAR"),
        DataType::Float64 => ("REAL", "TO_DOUBLE"),
        DataType::Date32 => ("DATE", "TO_DATE"),
        ty if ty.is_integer() || matches!(ty, DataType::Decimal128(..)) => {
            let (p, s) = match ty {
                DataType::Decimal128(p, s) => (*p, *s),
                _ => (38, 0),
            };
            return match (is_null, is_literal) {
                (true, _) => "SYSTEM$NULL_TO_FIXED(NULL)".to_string(),
                (_, true) => format!("CAST({value} AS NUMBER({p},{s}))"),
                _ => value,
            };
        }
        _ => return value,
    };
    if is_null {
        format!("SYSTEM$NULL_TO_{null}(NULL)")
    } else {
        format!("{function}({value})")
    }
}

/// The operator that the engine's function `name` stands for.
fn infix(name: &str) -> Option<&'static str> {
    Some(match name {
        "snowmock_add" => "+",
        "snowmock_subtract" => "-",
        "snowmock_multiply" => "*",
        "snowmock_divide" | "snowmock_divide_cut" | "snowmock_float_divide" => "/",
        "snowmock_modulo" | "snowmock_float_modulo" => "%",
        "snowmock_concat" => "||",
        _ => return None,
    })
}

/// `expr` as an operand of `operator`: another operation is in parentheses, but for a
/// chain of one operator that has no order.
fn operand(expr: &Expr, operator: &str) -> String {
    let own = match shown(expr) {
        Expr::ScalarFunction(f) => infix(f.func.name()).map(str::to_string),
        Expr::BinaryExpr(b) => Some(b.op.to_string()),
        _ => None,
    };
    let text = written(expr);
    // `a AND b AND c` is a chain too.
    let chain = |own: &str| own == operator && matches!(own, "||" | "AND" | "OR");
    match own {
        Some(own) if !chain(&own) => format!("({text})"),
        _ => text,
    }
}

/// A call of the engine's function `name`, without the names that only snowmock has
/// (recorded 2027-01-02, #1716).
fn called(name: &str, args: &[Expr]) -> String {
    if let Some(operator) = infix(name) {
        // What follows the two of an arithmetic operator is the type of its result.
        let operands = if operator == "||" {
            args
        } else {
            args.get(..2).unwrap_or(args)
        };
        let operands: Vec<_> = operands.iter().map(|e| operand(e, operator)).collect();
        return operands.join(&format!(" {operator} "));
    }
    // The rest are the length and whether a value that doesn't fit is NULL, or nothing
    // that was written.
    match (name, args) {
        ("snowmock_cast_varchar", [value, ..]) => return format!("TO_CHAR({})", written(value)),
        ("snowmock_cast_binary", [value, ..]) => return format!("TO_BINARY({})", written(value)),
        // Here the rest is the type of the result.
        ("snowmock_div0" | "snowmock_float_div0", [x, y, ..]) => {
            return format!("DIV0({}, {})", written(x), written(y));
        }
        ("snowmock_div0null" | "snowmock_float_div0null", [x, y, ..]) => {
            return format!("DIV0NULL({}, {})", written(x), written(y));
        }
        ("snowmock_date_add", [value, amount, part]) => {
            return format!(
                "DATEADD({}, {}, {})",
                plain(part),
                written(amount),
                written(value)
            );
        }
        ("snowmock_date_diff", [from, to, part]) => {
            return format!(
                "DATEDIFF({}, {}, {})",
                plain(part),
                written(from),
                written(to)
            );
        }
        _ => {}
    }
    let name = match name {
        "btrim" => "TRIM".to_string(),
        "character_length" => "LENGTH".to_string(),
        "snowmock_neg" => "NEGATE".to_string(),
        "coalesce" if args.len() == 2 => "IFNULL".to_string(),
        "snowmock_trunc_part" => "DATE_TRUNC".to_string(),
        name => name.trim_start_matches("snowmock_").to_ascii_uppercase(),
    };
    let args: Vec<_> = args.iter().map(written).collect();
    format!("{name}({})", args.join(", "))
}

/// The part of a date, a word in the statement and a text here.
fn plain(part: &Expr) -> String {
    match part {
        Expr::Literal(ScalarValue::Utf8(Some(part)), _) => part.to_uppercase(),
        other => written(other),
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
