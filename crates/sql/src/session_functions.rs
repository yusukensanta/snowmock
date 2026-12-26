//! Context functions inside a query: the service puts the session's answers
//! in before the engine plans it, as for session variables. A view or a
//! column default keeps its text, so it reads the session that runs it.

use std::ops::ControlFlow;

use sqlparser::ast::{
    Expr, FunctionArg, FunctionArgExpr, FunctionArguments, Ident, InTarget, ObjectNamePart,
    VisitMut,
};
use sqlparser::dialect::SnowflakeDialect;
use sqlparser::parser::Parser;

use snowmock_core::SfError;

use crate::query::string_literal;
use crate::{BindLiteral, ContextFunction, SqlQuery};

/// `CURRENT_USER` without parentheses is the function, as on Snowflake: made
/// a call before identifiers are quoted, after which a column of that name
/// couldn't be told apart.
pub(crate) fn call_current_user(expr: &mut Expr) {
    if let Expr::Identifier(Ident {
        value,
        quote_style: None,
        ..
    }) = expr
        && value.eq_ignore_ascii_case("CURRENT_USER")
        && let Some(call) = parsed("current_user()")
    {
        *expr = call;
    }
}

fn parsed(sql: &str) -> Option<Expr> {
    let dialect = SnowflakeDialect {};
    Parser::new(&dialect)
        .try_with_sql(sql)
        .and_then(|mut p| p.parse_expr())
        .ok()
}

/// What a session function call is.
enum Call {
    Value(ContextFunction),
    /// `IS_ROLE_IN_SESSION` of this expression.
    Role(Box<Expr>),
}

fn call(expr: &Expr) -> Option<Call> {
    let Expr::Function(f) = expr else {
        return None;
    };
    let [ObjectNamePart::Identifier(name)] = f.name.0.as_slice() else {
        return None;
    };
    if name.quote_style.is_some() || f.over.is_some() || f.filter.is_some() {
        return None;
    }
    let args = match &f.args {
        FunctionArguments::None => &[][..],
        FunctionArguments::List(list) if list.clauses.is_empty() => &list.args[..],
        _ => return None,
    };
    if name.value.eq_ignore_ascii_case("IS_ROLE_IN_SESSION") {
        let [FunctionArg::Unnamed(FunctionArgExpr::Expr(arg))] = args else {
            return None;
        };
        // Snowflake refuses `NULL` and a number written here.
        let written = match arg {
            Expr::Value(v) => matches!(v.value, sqlparser::ast::Value::SingleQuotedString(_)),
            _ => true,
        };
        return written.then(|| Call::Role(Box::new(arg.clone())));
    }
    args.is_empty()
        .then(|| ContextFunction::from_name(&name.value).map(Call::Value))
        .flatten()
}

/// What the session functions of a query ask for.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct SessionCalls {
    /// The context functions it calls, each once.
    pub functions: Vec<ContextFunction>,
    /// Whether it calls `IS_ROLE_IN_SESSION`.
    pub roles: bool,
}

impl SessionCalls {
    fn add(&mut self, expr: &Expr) {
        match call(expr) {
            Some(Call::Value(f)) if !self.functions.contains(&f) => self.functions.push(f),
            Some(Call::Role(_)) => self.roles = true,
            _ => {}
        }
    }
}

impl SqlQuery {
    /// The session functions the query calls; `None` if it calls none.
    #[must_use]
    pub fn session_calls(&self) -> Option<SessionCalls> {
        let mut found = SessionCalls::default();
        let _: ControlFlow<()> = sqlparser::ast::visit_expressions(&*self.query, |e| {
            found.add(e);
            ControlFlow::Continue(())
        });
        (found != SessionCalls::default()).then_some(found)
    }

    /// The query with each context function that has an answer in `values`
    /// replaced by it, and `IS_ROLE_IN_SESSION` by a test against `roles`, the
    /// roles in use, when they are given.
    ///
    /// # Errors
    /// When an answer isn't a literal that can be written.
    pub fn with_session(
        &self,
        values: &[(ContextFunction, BindLiteral)],
        roles: Option<&[String]>,
    ) -> snowmock_core::SfResult<Self> {
        let mut out = self.clone();
        replace(&mut *out.query, values, roles)?;
        Ok(out)
    }
}

/// A column's DEFAULT as an expression, `CURRENT_USER` made a call.
fn default_expr(text: &str) -> snowmock_core::SfResult<Expr> {
    let mut expr = crate::limits::parse_expr(text)?;
    let _ = sqlparser::ast::visit_expressions_mut(&mut expr, |e| {
        call_current_user(e);
        ControlFlow::<()>::Continue(())
    });
    Ok(expr)
}

/// [`SqlQuery::session_calls`] of a column's DEFAULT, as the catalog keeps it.
/// `None` also for a text that doesn't parse, which fails where it is used.
#[must_use]
pub fn default_session_calls(text: &str) -> Option<SessionCalls> {
    let expr = default_expr(text).ok()?;
    let mut found = SessionCalls::default();
    let _: ControlFlow<()> = sqlparser::ast::visit_expressions(&expr, |e| {
        found.add(e);
        ControlFlow::Continue(())
    });
    (found != SessionCalls::default()).then_some(found)
}

/// [`SqlQuery::with_session`] of a column's DEFAULT: its text with the answers.
///
/// # Errors
/// As [`SqlQuery::with_session`].
pub fn default_with_session(
    text: &str,
    values: &[(ContextFunction, BindLiteral)],
    roles: &[String],
) -> snowmock_core::SfResult<String> {
    let mut expr = default_expr(text)?;
    replace(&mut expr, values, Some(roles))?;
    Ok(crate::print::sql_text(expr))
}

fn replace<T: VisitMut>(
    node: &mut T,
    values: &[(ContextFunction, BindLiteral)],
    roles: Option<&[String]>,
) -> snowmock_core::SfResult<()> {
    let mut failure = None;
    let _ = sqlparser::ast::visit_expressions_mut(node, |e| {
        let answer = match call(e) {
            // One without an answer here is answered later.
            Some(Call::Value(f)) => match values.iter().find(|(asked, _)| *asked == f) {
                Some((_, value)) => value.clone().into_expr(),
                None => return ControlFlow::Continue(()),
            },
            Some(Call::Role(name)) => match roles {
                Some(roles) => role_test(*name, roles),
                None => return ControlFlow::Continue(()),
            },
            None => return ControlFlow::Continue(()),
        };
        match answer {
            Ok(answer) => {
                *e = answer;
                ControlFlow::Continue(())
            }
            Err(err) => {
                failure = Some(err);
                ControlFlow::Break(())
            }
        }
    });
    failure.map_or(Ok(()), Err)
}

/// Whether `name`, read as an identifier, is one of `roles`: in double quotes
/// as written, in any case otherwise. NULL for NULL.
fn role_test(name: Expr, roles: &[String]) -> snowmock_core::SfResult<Expr> {
    let plain = |role: &&String| {
        role.chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_' || c == '$')
    };
    let quoted = roles
        .iter()
        .map(|r| format!("\"{}\"", r.replace('"', "\"\"")));
    let written = |names: Vec<String>| {
        let names: Vec<Expr> = names
            .into_iter()
            .map(|n| Expr::value(string_literal(n)))
            .collect();
        names
    };
    let test = |of: Expr, names: Vec<Expr>| Expr::In {
        expr: Box::new(of),
        target: InTarget::List(names),
        negated: false,
        global: false,
    };
    // Upper-casing a quoted name leaves its quotes, which no plain name has.
    let mut upper = parsed("upper(x)")
        .ok_or_else(|| SfError::internal("IS_ROLE_IN_SESSION could not be rewritten"))?;
    if let Expr::Function(f) = &mut upper
        && let FunctionArguments::List(list) = &mut f.args
    {
        list.args = vec![FunctionArg::Unnamed(FunctionArgExpr::Expr(name.clone()))];
    }
    let unquoted = roles.iter().filter(plain).cloned().collect();
    Ok(Expr::Nested(Box::new(Expr::BinaryOp {
        left: Box::new(test(name, written(quoted.collect()))),
        op: sqlparser::ast::BinaryOperator::Or,
        right: Box::new(test(upper, written(unquoted))),
    })))
}
