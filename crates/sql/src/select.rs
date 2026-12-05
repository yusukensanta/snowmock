//! Engine-free `SELECT`: literals and context functions, no `FROM`.

use snowmock_core::{Ident, SfResult, Value};
use sqlparser::ast::{
    Expr, FunctionArguments, ObjectNamePart, Query, Select, SelectItem, SetExpr, UnaryOperator,
    Value as AstValue,
};

use crate::{Compiled, ConstExpr, ConstItem, ContextFunction, not_supported};

pub(crate) fn compile_query(query: &Query) -> SfResult<Compiled> {
    let SetExpr::Select(select) = query.body.as_ref() else {
        return Err(not_supported(query));
    };
    if query.with.is_some()
        || query.order_by.is_some()
        || query.limit_clause.is_some()
        || !is_constant_select_shape(select)
    {
        return Err(not_supported(query));
    }
    let mut items = Vec::with_capacity(select.projection.len());
    // `?` placeholders are numbered by position; `:n` names its own position.
    let mut next_bind = 1;
    for item in &select.projection {
        let (expr, alias) = match item {
            SelectItem::UnnamedExpr(expr) => (expr, None),
            SelectItem::ExprWithAlias { expr, alias } => (expr, Some(alias)),
            _ => return Err(not_supported(query)),
        };
        let const_expr = const_expr(expr, &mut next_bind).ok_or_else(|| not_supported(query))?;
        let name = match alias {
            // Aliases follow identifier rules: `as x` -> X, `as "x"` -> x.
            Some(alias) => Ident::normalize(&alias.to_string()).as_str().to_string(),
            // Without an alias, Snowflake names the column after the expression
            // text, upper-cased: `select 1` -> 1, `current_role()` -> CURRENT_ROLE().
            None => expr.to_string().to_uppercase(),
        };
        items.push(ConstItem {
            name,
            expr: const_expr,
        });
    }
    Ok(Compiled::ConstSelect(items))
}

pub(crate) fn is_constant_select_shape(select: &Select) -> bool {
    select.from.is_empty()
        && select.selection.is_none()
        && select.having.is_none()
        && select.distinct.is_none()
        && select.top.is_none()
        && select.into.is_none()
}

fn const_expr(expr: &Expr, next_bind: &mut usize) -> Option<ConstExpr> {
    match expr {
        Expr::Value(v) => match &v.value {
            AstValue::Placeholder(p) => bind(p, next_bind),
            other => literal(other, false).map(ConstExpr::Literal),
        },
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => match expr.as_ref() {
            Expr::Value(v) => literal(&v.value, true).map(ConstExpr::Literal),
            _ => None,
        },
        Expr::Nested(inner) => const_expr(inner, next_bind),
        Expr::Function(f) => {
            let takes_no_args = match &f.args {
                FunctionArguments::None => true,
                FunctionArguments::List(list) => list.args.is_empty(),
                FunctionArguments::Subquery(_) => false,
            };
            let [ObjectNamePart::Identifier(name)] = f.name.0.as_slice() else {
                return None;
            };
            if !takes_no_args {
                return None;
            }
            ContextFunction::from_name(&name.value).map(ConstExpr::Context)
        }
        // CURRENT_USER and friends may also appear without parentheses.
        Expr::Identifier(ident) if ident.quote_style.is_none() => {
            ContextFunction::from_name(&ident.value).map(ConstExpr::Context)
        }
        _ => None,
    }
}

/// A bind placeholder: `?` (the next position) or `:n`.
fn bind(placeholder: &str, next_bind: &mut usize) -> Option<ConstExpr> {
    let position = if placeholder == "?" {
        let p = *next_bind;
        *next_bind += 1;
        p
    } else {
        placeholder
            .strip_prefix(':')?
            .parse()
            .ok()
            .filter(|n| *n > 0)?
    };
    Some(ConstExpr::Bind {
        position,
        placeholder: placeholder.to_string(),
    })
}

fn literal(value: &AstValue, negate: bool) -> Option<Value> {
    match value {
        AstValue::Number(text, _) => number(text, negate),
        AstValue::SingleQuotedString(s)
        | AstValue::DollarQuotedString(sqlparser::ast::DollarQuotedString { value: s, .. })
            if !negate =>
        {
            Some(Value::Text(s.clone()))
        }
        AstValue::Boolean(b) if !negate => Some(Value::Boolean(*b)),
        AstValue::Null if !negate => Some(Value::Null),
        _ => None,
    }
}

/// A numeric literal, exactly (see [`Value::parse_number`]).
fn number(text: &str, negate: bool) -> Option<Value> {
    if negate {
        Value::parse_number(&format!("-{text}"))
    } else {
        Value::parse_number(text)
    }
}
