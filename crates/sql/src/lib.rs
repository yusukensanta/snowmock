//! SQL compilation: Snowflake SQL text to something snowmock can run.
//!
//! M1 has no engine yet, so [`compile`] recognises the statements that can be
//! answered without one: a `SELECT` with no `FROM` whose items are literals or
//! context functions (`CURRENT_VERSION()`, `CURRENT_ROLE()`, …). That is enough
//! for drivers to connect and for `SELECT 1` health checks. Anything else is
//! reported as not supported, with a Snowflake-style error.

use snowmock_core::{Ident, SfError, SfResult, Value};
use sqlparser::ast::{
    Expr, FunctionArguments, ObjectNamePart, Query, Select, SelectItem, SetExpr, Statement,
    UnaryOperator, Value as AstValue,
};
use sqlparser::dialect::SnowflakeDialect;
use sqlparser::parser::Parser;

/// A context function: its value comes from the session, not the data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextFunction {
    /// `CURRENT_VERSION()`
    Version,
    /// `CURRENT_ACCOUNT()`
    Account,
    /// `CURRENT_USER()`
    User,
    /// `CURRENT_ROLE()`
    Role,
    /// `CURRENT_WAREHOUSE()`
    Warehouse,
    /// `CURRENT_DATABASE()`
    Database,
    /// `CURRENT_SCHEMA()`
    Schema,
    /// `CURRENT_SESSION()`
    Session,
}

impl ContextFunction {
    fn from_name(name: &str) -> Option<Self> {
        Some(match name.to_ascii_uppercase().as_str() {
            "CURRENT_VERSION" => Self::Version,
            "CURRENT_ACCOUNT" => Self::Account,
            "CURRENT_USER" => Self::User,
            "CURRENT_ROLE" => Self::Role,
            "CURRENT_WAREHOUSE" => Self::Warehouse,
            "CURRENT_DATABASE" => Self::Database,
            "CURRENT_SCHEMA" => Self::Schema,
            "CURRENT_SESSION" => Self::Session,
            _ => return None,
        })
    }
}

/// An expression that needs no table data.
#[derive(Debug, Clone, PartialEq)]
pub enum ConstExpr {
    /// A literal value.
    Literal(Value),
    /// A value from the session context.
    Context(ContextFunction),
}

/// One item of a constant `SELECT`.
#[derive(Debug, Clone, PartialEq)]
pub struct ConstItem {
    /// Column name as the client will see it.
    pub name: String,
    /// What to compute.
    pub expr: ConstExpr,
}

/// A compiled statement.
#[derive(Debug, Clone, PartialEq)]
pub enum Compiled {
    /// `SELECT <constants>` with no `FROM`: one row, computed without an engine.
    ConstSelect(Vec<ConstItem>),
}

/// Compiles one SQL statement.
///
/// # Errors
/// - `001003` / `42000` when the text does not parse.
/// - `SNOWMOCK-0001` / `0A000` for valid SQL that snowmock cannot run yet.
pub fn compile(sql: &str) -> SfResult<Compiled> {
    let mut statements = Parser::parse_sql(&SnowflakeDialect {}, sql).map_err(|e| {
        SfError::new(
            "001003",
            "42000",
            format!("SQL compilation error:\nsyntax error: {e}"),
        )
    })?;
    if statements.len() != 1 {
        return Err(SfError::new(
            "000008",
            "0A000",
            format!(
                "Actual statement count {} did not match the desired statement count 1.",
                statements.len()
            ),
        ));
    }
    match statements.remove(0) {
        Statement::Query(query) => compile_query(&query),
        other => Err(not_supported(&other)),
    }
}

fn not_supported(stmt: &impl std::fmt::Display) -> SfError {
    let text = stmt.to_string();
    let head: String = text
        .split_whitespace()
        .take(3)
        .collect::<Vec<_>>()
        .join(" ");
    SfError::not_supported(format!("statement '{head} …'"))
}

fn compile_query(query: &Query) -> SfResult<Compiled> {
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
    for item in &select.projection {
        let (expr, alias) = match item {
            SelectItem::UnnamedExpr(expr) => (expr, None),
            SelectItem::ExprWithAlias { expr, alias } => (expr, Some(alias)),
            _ => return Err(not_supported(query)),
        };
        let const_expr = const_expr(expr).ok_or_else(|| not_supported(query))?;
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

fn is_constant_select_shape(select: &Select) -> bool {
    select.from.is_empty()
        && select.selection.is_none()
        && select.having.is_none()
        && select.distinct.is_none()
        && select.top.is_none()
        && select.into.is_none()
}

fn const_expr(expr: &Expr) -> Option<ConstExpr> {
    match expr {
        Expr::Value(v) => literal(&v.value, false).map(ConstExpr::Literal),
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => match expr.as_ref() {
            Expr::Value(v) => literal(&v.value, true).map(ConstExpr::Literal),
            _ => None,
        },
        Expr::Nested(inner) => const_expr(inner),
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

/// Parses a numeric literal exactly. Exponent forms (`1e3`) are FLOAT in Snowflake.
fn number(text: &str, negate: bool) -> Option<Value> {
    if text.contains(['e', 'E']) {
        let v: f64 = text.parse().ok()?;
        return Some(Value::Float(if negate { -v } else { v }));
    }
    let (int_part, frac_part) = text.split_once('.').unwrap_or((text, ""));
    let scale = u8::try_from(frac_part.len()).ok()?;
    let digits = format!("{int_part}{frac_part}");
    let mut unscaled: i128 = if digits.is_empty() {
        0
    } else {
        digits.parse().ok()?
    };
    if negate {
        unscaled = -unscaled;
    }
    Some(Value::Number { unscaled, scale })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn items(sql: &str) -> Vec<ConstItem> {
        match compile(sql) {
            Ok(Compiled::ConstSelect(items)) => items,
            Err(e) => panic!("{sql}: {e}"),
        }
    }

    #[test]
    fn select_one() {
        let it = items("select 1");
        assert_eq!(it.len(), 1);
        assert_eq!(it[0].name, "1");
        assert_eq!(
            it[0].expr,
            ConstExpr::Literal(Value::Number {
                unscaled: 1,
                scale: 0
            })
        );
    }

    #[test]
    fn column_names_follow_snowflake_rules() {
        let names: Vec<String> =
            items("select 1 as one, 2 as \"Two\", 'abc', current_version(), CURRENT_ROLE()")
                .into_iter()
                .map(|i| i.name)
                .collect();
        assert_eq!(
            names,
            ["ONE", "Two", "'ABC'", "CURRENT_VERSION()", "CURRENT_ROLE()"]
        );
    }

    #[test]
    fn literals_keep_exact_values() {
        let it = items("select 12.50, -0.005, 1e3, true, null, 'x'");
        let exprs: Vec<ConstExpr> = it.into_iter().map(|i| i.expr).collect();
        assert_eq!(
            exprs,
            [
                ConstExpr::Literal(Value::Number {
                    unscaled: 1250,
                    scale: 2
                }),
                ConstExpr::Literal(Value::Number {
                    unscaled: -5,
                    scale: 3
                }),
                ConstExpr::Literal(Value::Float(1000.0)),
                ConstExpr::Literal(Value::Boolean(true)),
                ConstExpr::Literal(Value::Null),
                ConstExpr::Literal(Value::Text("x".into())),
            ]
        );
    }

    #[test]
    fn context_functions_with_and_without_parentheses() {
        let it = items("select current_user(), current_database()");
        assert_eq!(it[0].expr, ConstExpr::Context(ContextFunction::User));
        assert_eq!(it[1].expr, ConstExpr::Context(ContextFunction::Database));
    }

    #[test]
    fn table_queries_are_not_supported_yet() {
        let err = compile("select * from t").unwrap_err();
        assert_eq!(err.code, "SNOWMOCK-0001");
        assert_eq!(err.sqlstate, "0A000");
    }

    #[test]
    fn syntax_errors_use_snowflake_code() {
        let err = compile("select 1 +").unwrap_err();
        assert_eq!(
            (err.code.as_str(), err.sqlstate.as_str()),
            ("001003", "42000")
        );
    }

    #[test]
    fn multiple_statements_are_rejected() {
        assert_eq!(compile("select 1; select 2").unwrap_err().code, "000008");
    }
}
