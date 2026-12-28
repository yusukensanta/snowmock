//! Engine-free `SELECT`: literals and context functions, no `FROM`.

use crate::placeholder::{Placeholder, Positions};
use crate::walk::Visit;
use snowmock_core::types::MAX_NUMBER_PRECISION;
use snowmock_core::{Ident, SfError, SfResult, SfType, Value};
use sqlparser::ast::{
    Expr, FunctionArg, FunctionArgExpr, FunctionArguments, GroupByExpr, ObjectNamePart, Query,
    Select, SelectItem, SetExpr, UnaryOperator, Value as AstValue, Visitor,
};
use sqlparser::tokenizer::Location;
use std::ops::ControlFlow;

use crate::names::canon;
use crate::print::sql_text;
use crate::source::{Source, computed_name};
use crate::{Compiled, ConstExpr, ConstItem, ContextFunction, not_supported};

/// Fails a sign directly before another sign over a number (`-+5`, `+-5`,
/// `- -5`) anywhere in `query`, as Snowflake does: `001005` / `42P13`, invalid
/// function, naming the outer sign (recorded in #123 and #247). A parenthesis
/// between the signs (`-(-5)`) is fine. Stacks over anything but a number
/// literal were not recorded and are left alone.
pub(crate) fn reject_sign_stacks(query: &Query) -> SfResult<()> {
    struct Stacks(Option<&'static str>);
    impl Visitor for Stacks {
        type Break = ();
        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            if let Expr::UnaryOp { op, expr: inner } = expr
                && let Some(name) = sign_name(*op)
                && sign_over_number(inner)
            {
                self.0 = Some(name);
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        }
    }
    fn sign_name(op: UnaryOperator) -> Option<&'static str> {
        match op {
            UnaryOperator::Plus => Some("+"),
            UnaryOperator::Minus => Some("-"),
            _ => None,
        }
    }
    /// A sign (or a stack of them) directly over a number literal.
    fn sign_over_number(expr: &Expr) -> bool {
        match expr {
            Expr::UnaryOp { op, expr } if sign_name(*op).is_some() => {
                matches!(expr.as_ref(), Expr::Value(v) if matches!(v.value, AstValue::Number(..)))
                    || sign_over_number(expr)
            }
            _ => false,
        }
    }
    let mut stacks = Stacks(None);
    let _ = Visit::visit(query, &mut stacks);
    match stacks.0 {
        Some(name) => Err(SfError::new(
            "001005",
            "42P13",
            format!("SQL compilation error:\ninvalid function '{name}'"),
        )),
        None => Ok(()),
    }
}

/// Compiles `query`, parsed from `sql`, when it needs no engine.
pub(crate) fn compile_query(query: &Query, sql: &str) -> SfResult<Compiled> {
    let SetExpr::Select(select) = query.body.as_ref() else {
        return Err(not_supported(query));
    };
    if query.with.is_some()
        || query.order_by.is_some()
        || query.limit_clause.is_some()
        || query.fetch.is_some()
        || !is_constant_select_shape(select)
    {
        return Err(not_supported(query));
    }
    let texts = if select
        .projection
        .iter()
        .any(|item| matches!(item, SelectItem::UnnamedExpr(_)))
    {
        Source::new(sql).and_then(|source| source.items(select))
    } else {
        None
    };
    let mut items = Vec::with_capacity(select.projection.len());
    // `?` placeholders are numbered by position; `:n` names its own position.
    let mut positions = Positions::new();
    for (i, item) in select.projection.iter().enumerate() {
        let (expr, alias) = match item {
            SelectItem::UnnamedExpr(expr) => (expr, None),
            SelectItem::ExprWithAlias { expr, alias } => (expr, Some(alias)),
            _ => return Err(not_supported(query)),
        };
        let const_expr = const_expr(expr, &mut positions)?.ok_or_else(|| not_supported(query))?;
        let name = match alias {
            // Aliases follow identifier rules: `as x` -> X, `as "x"` -> x.
            Some(alias) if alias.quote_style == Some('"') => canon(alias),
            Some(alias) => Ident::normalize(&alias.to_string()).as_str().to_string(),
            // Without an alias, Snowflake names the column after the item's
            // text, upper-cased: `select 1` -> 1, `current_role()` -> CURRENT_ROLE().
            None => match texts.as_ref().and_then(|t| t.get(i)) {
                Some(text) => computed_name(text),
                None => computed_name(&expr.to_string()),
            },
        };
        items.push(ConstItem {
            name,
            expr: const_expr,
        });
    }
    Ok(Compiled::ConstSelect(items))
}

/// Whether a GROUP BY names something. Without a FROM the only thing it can
/// name is an alias of the SELECT list, which the engine path checks for a
/// repeat (`002028`); a GROUP BY of constants (`group by 1`) changes nothing.
fn groups_by_name(group_by: &GroupByExpr) -> bool {
    struct Names(bool);
    impl Visitor for Names {
        type Break = ();
        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            if matches!(expr, Expr::Identifier(_) | Expr::CompoundIdentifier(_)) {
                self.0 = true;
            }
            ControlFlow::Continue(())
        }
    }
    let mut names = Names(false);
    let _ = group_by.visit(&mut names);
    names.0
}

pub(crate) fn is_constant_select_shape(select: &Select) -> bool {
    select.from.is_empty()
        && select.selection.is_none()
        && select.having.is_none()
        && !groups_by_name(&select.group_by)
        && select.distinct.is_none()
        && select.top.is_none()
        && select.into.is_none()
}

/// The constant `expr` computes, `None` when it needs the engine, or an error
/// for a literal Snowflake rejects at compile time.
fn const_expr(expr: &Expr, positions: &mut Positions) -> SfResult<Option<ConstExpr>> {
    Ok(match expr {
        Expr::Value(v) => match &v.value {
            AstValue::Placeholder(p) => match variable_name(p) {
                Some(name) => Some(ConstExpr::Variable {
                    name,
                    at: Placeholder::new(p, v.span.start),
                }),
                None => bind(p, v.span.start, positions),
            },
            other => literal(other, v.span.start)?.map(ConstExpr::Literal),
        },
        // `-5`, `-(2.50)`: the negated number, typed like the number itself.
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => match const_expr(expr, positions)? {
            Some(ConstExpr::Literal(Value::Number { unscaled, scale })) => {
                Some(ConstExpr::Literal(Value::Number {
                    unscaled: -unscaled,
                    scale,
                }))
            }
            Some(ConstExpr::Literal(Value::Float(f))) => Some(ConstExpr::Literal(Value::Float(-f))),
            _ => None,
        },
        // `+5` is NUMBER(2, 0) on Snowflake: the sign counts as a digit.
        Expr::UnaryOp {
            op: UnaryOperator::Plus,
            expr,
        } => match unparenthesized(expr) {
            Expr::Value(v) => match literal(&v.value, v.span.start)? {
                Some(value @ Value::Number { .. }) => {
                    let ty = match value.literal_type() {
                        Some(SfType::Number { precision, scale }) => SfType::Number {
                            precision: (precision + 1).min(MAX_NUMBER_PRECISION),
                            scale,
                        },
                        _ => return Ok(None),
                    };
                    Some(ConstExpr::Typed { value, ty })
                }
                Some(value @ Value::Float(_)) => Some(ConstExpr::Literal(value)),
                _ => None,
            },
            _ => None,
        },
        Expr::Nested(inner) => const_expr(inner, positions)?,
        Expr::Function(f) => {
            let takes_no_args = match &f.args {
                FunctionArguments::None => true,
                FunctionArguments::List(list) => list.args.is_empty(),
                FunctionArguments::Subquery(_) => false,
            };
            let [ObjectNamePart::Identifier(name)] = f.name.0.as_slice() else {
                return Ok(None);
            };
            if name.value.eq_ignore_ascii_case("GETVARIABLE") {
                return Ok(get_variable(&f.args));
            }
            if name.value.eq_ignore_ascii_case("GET_DDL") {
                return Ok(get_ddl(&f.args));
            }
            if name.value.eq_ignore_ascii_case("IS_ROLE_IN_SESSION") {
                return Ok(string_argument(&f.args).map(ConstExpr::RoleInSession));
            }
            if name.value.eq_ignore_ascii_case("SYSTEM$CANCEL_ALL_QUERIES") {
                return Ok(session_id(&f.args).map(ConstExpr::CancelAllQueries));
            }
            if name.value.eq_ignore_ascii_case("SYSTEM$CANCEL_QUERY") {
                return Ok(query_id(&f.args).map(ConstExpr::CancelQuery));
            }
            if !takes_no_args {
                return Ok(None);
            }
            ContextFunction::from_name(&name.value).map(ConstExpr::Context)
        }
        // CURRENT_USER and friends may also appear without parentheses.
        Expr::Identifier(ident) if ident.quote_style.is_none() => {
            ContextFunction::from_name(&ident.value)
                .filter(|f| f.may_omit_parentheses())
                .map(ConstExpr::Context)
        }
        _ => None,
    })
}

/// The variable `$name` stands for; `None` for `?`, `:n` and `$1` (a column).
pub(crate) fn variable_name(placeholder: &str) -> Option<String> {
    let name = placeholder.strip_prefix('$')?;
    let mut chars = name.chars();
    let first = chars.next()?;
    (!first.is_ascii_digit() && (first.is_alphabetic() || first == '_'))
        .then(|| Ident::normalize(name).as_str().to_string())
}

/// The one argument of a function, if it is a literal.
fn literal_argument(args: &FunctionArguments) -> Option<&sqlparser::ast::Value> {
    let FunctionArguments::List(list) = args else {
        return None;
    };
    let [FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Value(value)))] = list.args.as_slice()
    else {
        return None;
    };
    Some(&value.value)
}

/// The argument of `SYSTEM$CANCEL_ALL_QUERIES`: a number, or `NULL` as `None`.
// `None`: not an argument that is taken. `Some(None)`: `NULL`.
#[allow(clippy::option_option)]
fn session_id(args: &FunctionArguments) -> Option<Option<u64>> {
    match literal_argument(args)? {
        sqlparser::ast::Value::Number(text, _) => text.parse().ok().map(Some),
        sqlparser::ast::Value::Null => Some(None),
        _ => None,
    }
}

/// The argument of `SYSTEM$CANCEL_QUERY`: a text, or `NULL` as `None`.
// `None`: not an argument that is taken. `Some(None)`: `NULL`.
#[allow(clippy::option_option)]
fn query_id(args: &FunctionArguments) -> Option<Option<String>> {
    match literal_argument(args)? {
        sqlparser::ast::Value::SingleQuotedString(text) => Some(Some(text.clone())),
        sqlparser::ast::Value::Null => Some(None),
        _ => None,
    }
}

/// `GETVARIABLE('name')`; `None` for any other argument.
fn get_variable(args: &FunctionArguments) -> Option<ConstExpr> {
    string_argument(args).map(ConstExpr::GetVariable)
}

/// `GET_DDL` of literals; `None` for any other arguments.
fn get_ddl(args: &FunctionArguments) -> Option<ConstExpr> {
    let FunctionArguments::List(list) = args else {
        return None;
    };
    let literals = list
        .args
        .iter()
        .map(|arg| match arg {
            FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Value(v))) => Some(&v.value),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    let (object_type, name, full) = match literals.as_slice() {
        [ty, name] => (ty, name, false),
        [ty, name, AstValue::Boolean(full)] => (ty, name, *full),
        _ => return None,
    };
    let AstValue::SingleQuotedString(object_type) = object_type else {
        return None;
    };
    let name = match name {
        AstValue::SingleQuotedString(name) => Some(name.clone()),
        AstValue::Null => None,
        _ => return None,
    };
    Some(ConstExpr::GetDdl {
        object_type: object_type.clone(),
        name,
        full,
    })
}

/// The argument of a call that has one, a string literal.
fn string_argument(args: &FunctionArguments) -> Option<String> {
    let FunctionArguments::List(list) = args else {
        return None;
    };
    let [FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Value(v)))] = list.args.as_slice() else {
        return None;
    };
    match &v.value {
        AstValue::SingleQuotedString(name) => Some(name.clone()),
        _ => None,
    }
}

/// The name in a call `GETVARIABLE('name')`; `None` for any other call.
pub(crate) fn getvariable_literal(f: &sqlparser::ast::Function) -> Option<String> {
    let [sqlparser::ast::ObjectNamePart::Identifier(id)] = f.name.0.as_slice() else {
        return None;
    };
    (id.quote_style.is_none() && id.value.eq_ignore_ascii_case("getvariable"))
        .then(|| string_argument(&f.args))
        .flatten()
}

/// The argument of a call `GETVARIABLE(<expression>)` that is not a string
/// literal, as SQL text; `None` for any other call.
pub(crate) fn getvariable_computed(f: &sqlparser::ast::Function) -> Option<String> {
    let [sqlparser::ast::ObjectNamePart::Identifier(id)] = f.name.0.as_slice() else {
        return None;
    };
    if id.quote_style.is_some() || !id.value.eq_ignore_ascii_case("getvariable") {
        return None;
    }
    let FunctionArguments::List(list) = &f.args else {
        return None;
    };
    let [FunctionArg::Unnamed(FunctionArgExpr::Expr(arg))] = list.args.as_slice() else {
        return None;
    };
    Some(sql_text(arg.clone()))
}

/// `expr` without any enclosing parentheses: `+(5)` types like `+5`.
fn unparenthesized(mut expr: &Expr) -> &Expr {
    while let Expr::Nested(inner) = expr {
        expr = inner;
    }
    expr
}

/// A bind placeholder: `?` (the next position) or `:n`.
fn bind(placeholder: &str, at: Location, positions: &mut Positions) -> Option<ConstExpr> {
    let position = positions.position(placeholder)?;
    Some(ConstExpr::Bind {
        position,
        placeholder: Placeholder::new(placeholder, at),
    })
}

pub(crate) fn literal(value: &AstValue, at: Location) -> SfResult<Option<Value>> {
    Ok(match value {
        AstValue::Number(text, _) => number(text, at)?,
        AstValue::SingleQuotedString(s)
        | AstValue::DollarQuotedString(sqlparser::ast::DollarQuotedString { value: s, .. }) => {
            Some(Value::Text(s.clone()))
        }
        AstValue::Boolean(b) => Some(Value::Boolean(*b)),
        AstValue::Null => Some(Value::Null),
        _ => None,
    })
}

/// A numeric literal, typed by its value (see [`Value::numeric_literal`]);
/// `None` for text that is not a number, left to the engine.
///
/// # Errors
/// `001067` / `42601` for an integer literal with more than 38 digits: unlike
/// a decimal or exponent literal, it does not fall back to FLOAT.
fn number(text: &str, at: Location) -> SfResult<Option<Value>> {
    let value = Value::numeric_literal(text);
    if matches!(value, Some(Value::Float(_))) && text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(SfError::new(
            "001067",
            "42601",
            // Snowflake counts the position from 0; sqlparser's column starts at 1.
            format!(
                "SQL compilation error: Error line {} at position {}\nInteger literal is out of representable range: {text}",
                at.line,
                at.column.saturating_sub(1)
            ),
        ));
    }
    Ok(value)
}
