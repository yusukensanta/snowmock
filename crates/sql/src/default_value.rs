//! The keyword `DEFAULT` as a value: `INSERT … VALUES (DEFAULT, 1)`,
//! `UPDATE t SET a = DEFAULT`, and the `UPDATE` of a `MERGE`.
//!
//! It stands for the DEFAULT of the column that the value is for, which only
//! the catalog knows. The parser reads it as a column named `DEFAULT`. When a
//! statement is compiled, each such value becomes a marker that says which
//! column it is for ([`mark`]), and once the caller has the table,
//! [`SqlQuery::with_defaults`] puts the columns' expressions in their places.
//! The keyword anywhere else (`1 + DEFAULT`, `SELECT DEFAULT`) stays a column
//! that doesn't exist, `000904`, as on Snowflake (recorded 2026-12-25).

use std::ops::ControlFlow;

use snowmock_core::SfResult;
use sqlparser::ast::{Expr, Ident, Query, SetExpr};

use crate::SqlQuery;

/// What markers start with; what follows is the column.
const MARKER: &str = "__SNOWMOCK_DEFAULT";

/// The column whose DEFAULT a value stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefaultOf<'a> {
    /// The column of this name, canonical: `UPDATE`.
    Column(&'a str),
    /// The column that gets the value at this place (from 0) of a row of
    /// `VALUES`: `INSERT`.
    Value(usize),
}

/// An expression in the form the engine reads.
#[derive(Debug, Clone, PartialEq)]
pub struct EngineExpr(pub(crate) Expr);

impl EngineExpr {
    /// `NULL`, the value of a column without a DEFAULT.
    #[must_use]
    pub fn null() -> Self {
        Self(Expr::value(sqlparser::ast::Value::Null))
    }

    /// The engine's SQL.
    #[must_use]
    pub fn sql(self) -> String {
        crate::print::sql_text(self.0)
    }
}

/// Whether a value is the keyword `DEFAULT`.
pub(crate) fn is_default(expr: &Expr) -> bool {
    matches!(expr, Expr::Identifier(Ident { value, quote_style: None, .. })
        if value.eq_ignore_ascii_case("DEFAULT"))
}

/// Replaces the keyword `DEFAULT` by a marker for the column `of`. Any other
/// value stays.
pub(crate) fn mark(value: &mut Expr, of: DefaultOf<'_>) {
    if is_default(value) {
        let of = match of {
            DefaultOf::Column(name) => format!("{MARKER}:{name}"),
            DefaultOf::Value(at) => format!("{MARKER}#{at}"),
        };
        *value = Expr::Identifier(Ident::with_quote('"', of));
    }
}

/// [`mark`] for every value of an `INSERT`'s `VALUES`.
pub(crate) fn mark_values(source: &mut Query) {
    if let SetExpr::Values(values) = source.body.as_mut() {
        for row in &mut values.rows {
            for (at, value) in row.content.iter_mut().enumerate() {
                mark(value, DefaultOf::Value(at));
            }
        }
    }
}

/// The column of a marker; `None` for any other expression.
fn marked(expr: &Expr) -> Option<DefaultOf<'_>> {
    let Expr::Identifier(Ident { value, .. }) = expr else {
        return None;
    };
    let of = value.strip_prefix(MARKER)?;
    match of.strip_prefix(':') {
        Some(name) => Some(DefaultOf::Column(name)),
        None => Some(DefaultOf::Value(of.strip_prefix('#')?.parse().ok()?)),
    }
}

impl SqlQuery {
    /// The query with `default` in the place of every value that the
    /// statement wrote as `DEFAULT`; `None` when it has none.
    ///
    /// # Errors
    /// What `default` returns.
    pub fn with_defaults(
        &self,
        default: &dyn Fn(DefaultOf<'_>) -> SfResult<EngineExpr>,
    ) -> SfResult<Option<Self>> {
        if let SetExpr::Values(values) = self.query().body.as_ref() {
            // Only whole values are marked, so nothing deeper is looked at:
            // there can be many rows.
            let mut cells = values.rows.iter().flat_map(|row| row.iter());
            if !cells.any(|value| marked(value).is_some()) {
                return Ok(None);
            }
            let mut out = self.clone();
            if let SetExpr::Values(values) = out.query_mut().body.as_mut() {
                for value in values.rows.iter_mut().flat_map(|row| &mut row.content) {
                    if let Some(of) = marked(value) {
                        *value = default(of)?.0;
                    }
                }
            }
            return Ok(Some(out));
        }
        let mut out = self.clone();
        let mut found = false;
        let visited = sqlparser::ast::visit_expressions_mut(out.query_mut(), |expr| {
            let Some(of) = marked(expr) else {
                return ControlFlow::Continue(());
            };
            found = true;
            match default(of) {
                Ok(value) => {
                    *expr = value.0;
                    ControlFlow::Continue(())
                }
                Err(e) => ControlFlow::Break(e),
            }
        });
        match visited {
            ControlFlow::Break(e) => Err(e),
            ControlFlow::Continue(()) => Ok(found.then_some(out)),
        }
    }
}
