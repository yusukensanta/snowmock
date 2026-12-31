//! The keyword `DEFAULT` as a value: `INSERT … VALUES (DEFAULT, 1)`,
//! `UPDATE t SET a = DEFAULT`, and the clauses of a `MERGE`.
//!
//! It stands for the DEFAULT of the column that the value is for, which only
//! the catalog knows. The parser reads it as a column named `DEFAULT`. In the
//! `VALUES` of an `INSERT` each becomes a marker with its place in the row
//! ([`mark_values`]), and once the caller has the table,
//! [`SqlQuery::with_defaults`] puts the columns' expressions in their places.
//! The other statements say which of their values it is (`merge.rs`).
//! The keyword anywhere else (`1 + DEFAULT`, `SELECT DEFAULT`) stays a column
//! that doesn't exist, `000904`, as on Snowflake (recorded 2026-12-25).

use std::ops::ControlFlow;

use snowmock_core::SfResult;
use sqlparser::ast::{Expr, Ident, Query, SetExpr};

use crate::SqlQuery;
use crate::query::{cell_value, set_cell_value};

/// What a marker is: this and the place (from 0) of the value in its row.
const MARKER: &str = "__SNOWMOCK_DEFAULT#";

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

/// Whether a value is the keyword `DEFAULT`, also in brackets (recorded
/// 2026-12-25).
pub(crate) fn is_default(expr: &Expr) -> bool {
    match expr {
        Expr::Nested(inner) => is_default(inner),
        Expr::Identifier(Ident {
            value,
            quote_style: None,
            ..
        }) => value.eq_ignore_ascii_case("DEFAULT"),
        _ => false,
    }
}

/// Replaces each value of an `INSERT`'s `VALUES` that is the keyword
/// `DEFAULT` by a marker. Any other value stays.
pub(crate) fn mark_values(source: &mut Query) {
    if let SetExpr::Values(values) = source.body.as_mut() {
        for row in &mut values.rows {
            for (at, value) in row.content.iter_mut().enumerate() {
                if is_default(value) {
                    let marker = Ident::with_quote('"', format!("{MARKER}{at}"));
                    *value = Expr::Identifier(marker);
                }
            }
        }
    }
}

/// Whether `name`, in capitals, is that of a marker.
pub(crate) fn is_marker(name: &str) -> bool {
    name.starts_with(MARKER)
}

/// The place that a marker says; `None` for any other expression.
pub(crate) fn marked(expr: &Expr) -> Option<usize> {
    let Expr::Identifier(Ident { value, .. }) = expr else {
        return None;
    };
    value.strip_prefix(MARKER)?.parse().ok()
}

impl SqlQuery {
    /// The `VALUES` list of an `INSERT` with `default` of the place in the row
    /// for every value that the statement wrote as `DEFAULT`; `None` when it
    /// has none.
    ///
    /// # Errors
    /// What `default` returns; `002014` for one that calls a function that a `VALUES` list takes not.
    pub fn with_defaults(
        &self,
        default: &dyn Fn(usize) -> SfResult<EngineExpr>,
    ) -> SfResult<Option<Self>> {
        let SetExpr::Values(values) = self.query().body.as_ref() else {
            return Ok(None);
        };
        // Only whole values are marked, so nothing deeper is looked at: there
        // can be many rows.
        let mut cells = values.rows.iter().flat_map(|row| row.iter());
        if !cells.any(|cell| marked(cell_value(cell)).is_some()) {
            return Ok(None);
        }
        let mut out = self.clone();
        if let SetExpr::Values(values) = out.query_mut().body.as_mut() {
            for cell in values.rows.iter_mut().flat_map(|row| &mut row.content) {
                if let Some(at) = marked(cell_value(cell)) {
                    let value = default(at)?.0;
                    if let ControlFlow::Break(e) = crate::values_calls::check(&value) {
                        return Err(e);
                    }
                    set_cell_value(cell, value);
                }
            }
        }
        Ok(Some(out))
    }
}
