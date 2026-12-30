//! The places that take a written number only: `LIMIT`, `OFFSET` and `FETCH`,
//! the offset of `LAG` and `LEAD` and the position of `NTH_VALUE`. Snowflake
//! refuses what it would have to compute, also `1 + 1` or `GREATEST(1, 2)`
//! (recorded 2026-12-30), which the engine works out.

use std::ops::ControlFlow;

use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{
    Expr, Function, FunctionArg, FunctionArgExpr, FunctionArguments, LimitClause, ObjectNamePart,
    Query, Statement, UnaryOperator, Value, Visitor,
};

use crate::walk::Visit;

/// Refuses the first computed count or position of `statement`.
pub(crate) fn check(statement: &Statement) -> SfResult<()> {
    match Visit::visit(statement, &mut Positions) {
        ControlFlow::Break(error) => Err(error),
        ControlFlow::Continue(()) => Ok(()),
    }
}

struct Positions;

impl Visitor for Positions {
    type Break = SfError;

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<SfError> {
        let counts = match &query.limit_clause {
            Some(LimitClause::LimitOffset { limit, offset, .. }) => {
                [limit.as_ref(), offset.as_ref().map(|o| &o.value)]
            }
            Some(LimitClause::OffsetCommaLimit { offset, limit }) => [Some(offset), Some(limit)],
            None => [None, None],
        };
        let fetched = query.fetch.as_ref().and_then(|f| f.quantity.as_ref());
        for count in counts.into_iter().chain([fetched]).flatten() {
            if !is_count(count) {
                return ControlFlow::Break(SfError::new(
                    "001003",
                    "42000",
                    format!(
                        "SQL compilation error:\nsyntax error: unexpected '{}'",
                        first_token(&count.to_string())
                    ),
                ));
            }
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<SfError> {
        if let Expr::Function(function) = expr
            && let Some((name, at, position)) = position(function)
            && !is_position(position)
        {
            return ControlFlow::Break(SfError::new(
                "001015",
                "22023",
                format!(
                    "SQL compilation error:\nargument {at} to function {name} needs to be \
                     constant, found '{position}'"
                ),
            ));
        }
        ControlFlow::Continue(())
    }
}

/// The word or mark that `text` begins with.
fn first_token(text: &str) -> &str {
    let word = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '\'' | '$');
    let end = text.find(|c| !word(c)).unwrap_or(text.len());
    let mark = text.chars().next().map_or(0, char::len_utf8);
    &text[..end.max(mark)]
}

/// The name of a `LAG`, `LEAD` or `NTH_VALUE` over a window, the number that
/// Snowflake's message gives its second argument, and that argument.
fn position(function: &Function) -> Option<(&'static str, usize, &Expr)> {
    function.over.as_ref()?;
    let [ObjectNamePart::Identifier(name)] = function.name.0.as_slice() else {
        return None;
    };
    let (name, at) = [("LAG", 1), ("LEAD", 1), ("NTH_VALUE", 2)]
        .into_iter()
        .find(|(n, _)| name.value.eq_ignore_ascii_case(n))?;
    let FunctionArguments::List(list) = &function.args else {
        return None;
    };
    match list.args.get(1)? {
        FunctionArg::Unnamed(FunctionArgExpr::Expr(position)) => Some((name, at, position)),
        _ => None,
    }
}

/// Whether `count` is written as `LIMIT` takes it: a number, a placeholder, a
/// `NULL` or an empty string.
fn is_count(count: &Expr) -> bool {
    let Expr::Value(value) = count else {
        return false;
    };
    match &value.value {
        Value::Number(..) | Value::Placeholder(_) | Value::Null => true,
        Value::SingleQuotedString(text) => text.is_empty(),
        Value::DollarQuotedString(text) => text.value.is_empty(),
        _ => false,
    }
}

/// Whether nothing is computed for `position`. A column is refused later, with
/// its name as Snowflake writes it.
fn is_position(position: &Expr) -> bool {
    match position {
        Expr::Value(_) | Expr::Identifier(_) | Expr::CompoundIdentifier(_) => true,
        Expr::Nested(inner) => is_position(inner),
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => matches!(expr.as_ref(), Expr::Value(_)),
        _ => false,
    }
}
