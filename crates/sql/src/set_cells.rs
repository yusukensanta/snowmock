//! Marks the columns of the branches of set operations, for a statement that
//! has to be planned again with their types (#934). The engine crate asks for
//! it, and knows what [`SET_CELL`] does.

use std::ops::ControlFlow;

use sqlparser::ast::{Expr, Query, SelectItem, SetExpr, Statement};
use sqlparser::dialect::SnowflakeDialect;
use sqlparser::parser::Parser;

use crate::print::sql_text;
use crate::walk::VisitMut;
use sqlparser::ast::VisitorMut;

/// The function around a column of a branch of a set operation, with a number
/// that stands for it.
pub const SET_CELL: &str = "snowmock_set_cell";

/// `sql`, a query as the engine reads it, with each column of each branch of
/// its set operations in [`SET_CELL`]. `None` if there is none to mark, or the
/// text isn't a query.
#[must_use]
pub fn mark_set_branches(sql: &str) -> Option<String> {
    let mut statements = Parser::new(&SnowflakeDialect {})
        .with_recursion_limit(2500)
        .try_with_sql(sql)
        .ok()?
        .parse_statements()
        .ok()?;
    let [statement] = statements.as_mut_slice() else {
        return None;
    };
    let mut mark = Mark { marked: 0 };
    let _ = VisitMut::visit(statement, &mut mark);
    let Statement::Query(query) = statements.pop()? else {
        return None;
    };
    (mark.marked > 0).then(|| sql_text(query))
}

struct Mark {
    marked: u64,
}

impl Mark {
    /// Marks the columns of the SELECTs that are branches of `body`.
    fn branches(&mut self, body: &mut SetExpr) {
        match body {
            SetExpr::SetOperation { left, right, .. } => {
                self.branches(left);
                self.branches(right);
            }
            SetExpr::Query(query) => self.branches(&mut query.body),
            SetExpr::Select(select) => {
                for item in &mut select.projection {
                    self.item(item);
                }
            }
            _ => {}
        }
    }

    fn item(&mut self, item: &mut SelectItem) {
        // Its name is that of the column: it stays.
        if let SelectItem::UnnamedExpr(Expr::Identifier(name)) = item {
            *item = SelectItem::ExprWithAlias {
                alias: name.clone(),
                expr: Expr::Identifier(name.clone()),
            };
        }
        let SelectItem::ExprWithAlias { expr, .. } = item else {
            return;
        };
        self.marked += 1;
        let number = sqlparser::ast::Value::Number(self.marked.to_string(), false);
        let value = std::mem::replace(expr, Expr::value(sqlparser::ast::Value::Null));
        *expr = crate::query::call(SET_CELL, vec![value, Expr::value(number)]);
    }
}

impl VisitorMut for Mark {
    type Break = ();

    fn post_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        if matches!(query.body.as_ref(), SetExpr::SetOperation { .. }) {
            self.branches(&mut query.body);
        }
        ControlFlow::Continue(())
    }
}
