//! The names of the values of a `PIVOT` that aren't one literal: Snowflake
//! writes the expression out in a form of its own (recorded 2026-12-27, #766).
//!
//! The names are given before the statement is rewritten for the engine, as the
//! alias that the values read from the data have too. A form that isn't recorded
//! gets none, and `pivot.rs` then refuses it.

use sqlparser::ast::{
    BinaryOperator, CastKind, CeilFloorKind, DataType, DateTimeField, DuplicateTreatment, Expr,
    Function, FunctionArg, FunctionArgExpr, FunctionArguments, Ident, PivotValueSource,
    TableFactor, UnaryOperator, Value,
};

use crate::pivot::written;
use crate::query::canon_ident;
use crate::types::sf_type;

/// The quote of an alias that holds such a name; a value that was read from the
/// data has [`crate::dynamic::WRITTEN`].
pub(crate) const EXPRESSION: char = '[';

/// The functions whose calls Snowflake writes as they are, in upper case.
const FUNCTIONS: [&str; 17] = [
    "ABS",
    "COALESCE",
    "CONCAT",
    "DECODE",
    "DIV0",
    "GREATEST",
    "IFF",
    "LEAST",
    "LENGTH",
    "MOD",
    "NVL",
    "POWER",
    "ROUND",
    "SQRT",
    "TO_BOOLEAN",
    "TO_NUMBER",
    "UPPER",
];

/// Gives each value of a `PIVOT`'s list that isn't one literal its name.
pub(crate) fn name(factor: &mut TableFactor) {
    let TableFactor::Pivot {
        value_source: PivotValueSource::List(values),
        ..
    } = factor
    else {
        return;
    };
    for value in values {
        if value.alias.is_none()
            && written(unbracketed(&value.expr)).is_none()
            && let Some(name) = expression(&value.expr)
        {
            value.alias = Some(Ident::with_quote(EXPRESSION, name));
        }
    }
}

/// `expr` without the brackets around it.
pub(crate) fn unbracketed(mut expr: &Expr) -> &Expr {
    while let Expr::Nested(inner) = expr {
        expr = inner;
    }
    expr
}

/// A column's name in an expression.
fn column(id: &Ident) -> String {
    let mut id = id.clone();
    canon_ident(&mut id);
    let plain = id
        .value
        .starts_with(|c: char| c.is_ascii_uppercase() || c == '_')
        && id
            .value
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || matches!(c, '_' | '$'));
    if plain {
        id.value
    } else {
        format!("\"{}\"", id.value.replace('"', "\"\""))
    }
}

/// An operand of an operator: another operator or a call is in brackets.
fn operand(expr: &Expr) -> Option<String> {
    let expr = unbracketed(expr);
    let text = expression(expr)?;
    match expr {
        Expr::Value(_) | Expr::Identifier(_) | Expr::CompoundIdentifier(_) => Some(text),
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } if matches!(expr.as_ref(), Expr::Value(_)) => Some(text),
        Expr::BinaryOp { .. } | Expr::Function(_) => Some(format!("({text})")),
        _ => None,
    }
}

fn expression(expr: &Expr) -> Option<String> {
    Some(match unbracketed(expr) {
        // Within an expression (recorded).
        Expr::Value(value) if matches!(value.value, Value::Null) => "null".to_string(),
        Expr::Identifier(id) => column(id),
        Expr::CompoundIdentifier(ids) => {
            let parts: Vec<String> = ids.iter().map(column).collect();
            parts.join(".")
        }
        Expr::BinaryOp { left, op, right } => {
            let op = match op {
                BinaryOperator::Plus => "+",
                BinaryOperator::Minus => "-",
                BinaryOperator::Multiply => "*",
                BinaryOperator::Divide => "/",
                BinaryOperator::Modulo => "%",
                BinaryOperator::StringConcat => "||",
                BinaryOperator::Eq => "=",
                BinaryOperator::Lt => "<",
                BinaryOperator::Gt => ">",
                BinaryOperator::LtEq => "<=",
                BinaryOperator::GtEq => ">=",
                BinaryOperator::And => "AND",
                BinaryOperator::Or => "OR",
                _ => return None,
            };
            format!("{} {op} {}", operand(left)?, operand(right)?)
        }
        Expr::Function(function) => call(function)?,
        Expr::Ceil { expr, field } => rounded("CEIL", expr, field)?,
        Expr::Floor { expr, field } => rounded("FLOOR", expr, field)?,
        Expr::Cast {
            kind: CastKind::Cast | CastKind::DoubleColon,
            expr,
            data_type,
            format: None,
        } => format!("CAST({} AS {})", expression(expr)?, type_name(data_type)?),
        other => written(other)?,
    })
}

fn rounded(name: &str, expr: &Expr, field: &CeilFloorKind) -> Option<String> {
    let CeilFloorKind::DateTimeField(DateTimeField::NoDateTime) = field else {
        return None;
    };
    Some(format!("{name}({})", expression(expr)?))
}

fn type_name(data_type: &DataType) -> Option<String> {
    let text = data_type.to_string();
    let ty = sf_type(&text).ok()?;
    let ty = ty.to_string();
    // A string without a length can have the longest one.
    if ty.starts_with("VARCHAR") && !text.contains('(') {
        return Some("VARCHAR(134217728)".to_string());
    }
    let known = ["NUMBER", "VARCHAR", "FLOAT", "BOOLEAN"];
    known.iter().any(|k| ty.starts_with(k)).then_some(ty)
}

fn call(function: &Function) -> Option<String> {
    let name = function.name.to_string().to_ascii_uppercase();
    let plain = function.over.is_none()
        && function.filter.is_none()
        && function.within_group.is_empty()
        && function.null_treatment.is_none();
    let FunctionArguments::List(list) = &function.args else {
        return None;
    };
    if !FUNCTIONS.contains(&name.as_str())
        || !plain
        || !list.clauses.is_empty()
        || list.duplicate_treatment == Some(DuplicateTreatment::Distinct)
    {
        return None;
    }
    let arguments: Option<Vec<String>> = list
        .args
        .iter()
        .map(|arg| match arg {
            FunctionArg::Unnamed(FunctionArgExpr::Expr(expr)) => expression(expr),
            _ => None,
        })
        .collect();
    Some(format!("{name}({})", arguments?.join(", ")))
}
