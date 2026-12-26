//! A recursive CTE whose step has a wider type than its anchor (#750).
//!
//! The engine types the columns from the anchor alone. So when it refuses a
//! step, `snowmock-exec` has the statement written again with a cast to the type
//! that the column has on Snowflake.

use std::ops::ControlFlow;

use crate::walk::{VisitMut, visit_relations};
use sqlparser::ast::{
    Cte, Expr, ObjectNamePart, Query, SelectItem, SetExpr, Statement, VisitorMut,
};
use sqlparser::dialect::SnowflakeDialect;
use sqlparser::parser::Parser;

use crate::limits;
use crate::print::sql_text;

/// The statement `sql`, which `snowmock-sql` wrote, with column `column` (from
/// 0) of the recursive CTE `name` cast to `ty`: in its steps, and in its anchor
/// too with `anchor`. `None` when a part of it has no item at that place to
/// cast.
#[must_use]
pub fn retype_recursion(
    sql: &str,
    name: &str,
    column: usize,
    ty: &str,
    anchor: bool,
) -> Option<String> {
    let mut statements = Parser::new(&SnowflakeDialect {})
        .with_recursion_limit(2500)
        .try_with_sql(sql)
        .ok()?
        .parse_statements()
        .ok()?;
    let [statement] = statements.as_mut_slice() else {
        return None;
    };
    let cast = limits::parse_expr(&format!("CAST(NULL AS {ty})")).ok()?;
    let mut retype = Retype {
        name,
        column,
        cast,
        anchor,
        done: false,
    };
    if VisitMut::visit(statement, &mut retype).is_break() || !retype.done {
        return None;
    }
    let Statement::Query(query) = statements.pop()? else {
        return None;
    };
    Some(sql_text(query))
}

struct Retype<'a> {
    name: &'a str,
    column: usize,
    /// A cast of `NULL` to the type.
    cast: Expr,
    anchor: bool,
    done: bool,
}

impl Retype<'_> {
    /// Casts the column in each SELECT of `body`, whose first one is the anchor
    /// if `first`.
    fn body(&mut self, body: &mut SetExpr, first: bool) -> ControlFlow<()> {
        match body {
            SetExpr::Select(select) => {
                if first && !self.anchor {
                    return ControlFlow::Continue(());
                }
                // A wildcard before it would move it.
                let plain = select.projection.iter().take(self.column + 1);
                if select.projection.len() <= self.column
                    || !plain
                        .into_iter()
                        .all(|item| matches!(item, SelectItem::ExprWithAlias { .. }))
                {
                    return ControlFlow::Break(());
                }
                let Some(SelectItem::ExprWithAlias { expr, .. }) =
                    select.projection.get_mut(self.column)
                else {
                    return ControlFlow::Break(());
                };
                let mut cast = self.cast.clone();
                if let Expr::Cast { expr: inner, .. } = &mut cast {
                    std::mem::swap(&mut **inner, expr);
                }
                *expr = cast;
                self.done = true;
                ControlFlow::Continue(())
            }
            SetExpr::SetOperation { left, right, .. } => {
                self.body(left, first)?;
                self.body(right, false)
            }
            SetExpr::Query(query) => self.body(&mut query.body, first),
            _ => ControlFlow::Break(()),
        }
    }
}

impl Retype<'_> {
    /// Whether `cte` is the recursion of that name: it reads itself.
    fn is_it(&self, cte: &Cte) -> bool {
        let SetExpr::SetOperation { right, .. } = &*cte.query.body else {
            return false;
        };
        cte.alias.name.value == self.name
            && visit_relations(right, |relation| match relation.0.as_slice() {
                [ObjectNamePart::Identifier(id)] if id.value == self.name => ControlFlow::Break(()),
                _ => ControlFlow::Continue(()),
            })
            .is_break()
    }
}

impl VisitorMut for Retype<'_> {
    type Break = ();

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        for cte in query.with.iter_mut().flat_map(|with| &mut with.cte_tables) {
            if self.is_it(cte) {
                // The engine names one of them; two can't be told apart.
                if self.done {
                    return ControlFlow::Break(());
                }
                self.body(&mut cte.query.body, true)?;
            }
        }
        ControlFlow::Continue(())
    }
}
