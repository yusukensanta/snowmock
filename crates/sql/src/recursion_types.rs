//! A recursive CTE whose step has a wider type than its anchor (#750).
//!
//! The engine types the columns from the anchor alone. So when it refuses a
//! step, `snowmock-exec` has the statement written again with a cast to the type
//! that the column has on Snowflake.

use std::collections::HashSet;
use std::ops::ControlFlow;

use crate::walk::{VisitMut, visit_relations};
use sqlparser::ast::{
    BinaryOperator, Cte, Expr, ObjectNamePart, Query, SelectItem, SetExpr, Statement, TableFactor,
    Value, VisitorMut,
};
use sqlparser::dialect::SnowflakeDialect;
use sqlparser::parser::Parser;

use crate::limits;
use crate::print::{quoted_name, sql_text};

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

/// The anchor of the recursive CTE `name` of `sql` as a statement of its own,
/// with the `WITH` queries before it, if its SELECT list has a wildcard. Only
/// for a CTE of the statement's own `WITH`.
#[must_use]
pub fn wildcard_anchor(sql: &str, name: &str) -> Option<String> {
    let mut query = query_of(sql)?;
    let with = query.with.as_mut()?;
    let at = with.cte_tables.iter().position(|cte| is_it(cte, name))?;
    let anchor = anchor_of(with.cte_tables.get(at)?)?.clone();
    if !has_wildcard(&anchor) {
        return None;
    }
    with.cte_tables.truncate(at);
    if with.cte_tables.is_empty() {
        query.with = None;
    }
    query.body = Box::new(anchor);
    query.order_by = None;
    query.limit_clause = None;
    query.fetch = None;
    Some(sql_text(query))
}

/// The names of the list after the recursive CTE `name` of `sql`, if it has one.
#[must_use]
pub fn cte_columns(sql: &str, name: &str) -> Option<Vec<String>> {
    let query = query_of(sql)?;
    let cte = query
        .with?
        .cte_tables
        .into_iter()
        .find(|c| is_it(c, name))?;
    let list: Vec<String> = cte
        .alias
        .columns
        .into_iter()
        .map(|c| c.name.value)
        .collect();
    (!list.is_empty()).then_some(list)
}

/// `sql` with the columns of the [`wildcard_anchor`] of `name` widened that a
/// step computes: `+`, `-`, `*` or `/` of the column itself, which Snowflake
/// types `NUMBER(38,s)` (recorded 2027-01-01, #1672). `columns` are the anchor's
/// and `named` what a step calls them, in order. A column that the step copies, or gives as a function has it,
/// stays as it is. `None` when the step computes none.
#[must_use]
pub fn widen_wildcard_anchor(
    sql: &str,
    name: &str,
    columns: &[String],
    named: &[String],
) -> Option<String> {
    let mut query = query_of(sql)?;
    let cte = query
        .with
        .as_mut()?
        .cte_tables
        .iter_mut()
        .find(|cte| is_it(cte, name))?;
    let mut computed = vec![false; columns.len()];
    if named.len() != columns.len() {
        return None;
    }
    let SetExpr::SetOperation { left, right, .. } = &mut *cte.query.body else {
        return None;
    };
    mark_computed(right, named, &mut computed);
    let distinct: HashSet<&String> = columns.iter().collect();
    if !computed.contains(&true) || distinct.len() != columns.len() {
        return None;
    }
    let items: Vec<String> = columns
        .iter()
        .zip(&computed)
        .map(|(column, computed)| {
            let column = quoted_name(column);
            if *computed {
                format!("snowmock_widen(\"q\".{column}) AS {column}")
            } else {
                format!("\"q\".{column} AS {column}")
            }
        })
        .collect();
    let mut wrapped = query_of(&format!(
        "SELECT {} FROM (SELECT 1) AS \"q\"",
        items.join(", ")
    ))?;
    let SetExpr::Select(select) = &mut *wrapped.body else {
        return None;
    };
    let TableFactor::Derived { subquery, .. } = &mut select.from.first_mut()?.relation else {
        return None;
    };
    std::mem::swap(&mut subquery.body, left);
    *left = wrapped.body;
    Some(sql_text(query))
}

fn query_of(sql: &str) -> Option<Query> {
    let mut statements = Parser::new(&SnowflakeDialect {})
        .with_recursion_limit(2500)
        .try_with_sql(sql)
        .ok()?
        .parse_statements()
        .ok()?;
    match (statements.pop()?, statements.is_empty()) {
        (Statement::Query(query), true) => Some(*query),
        _ => None,
    }
}

fn anchor_of(cte: &Cte) -> Option<&SetExpr> {
    match &*cte.query.body {
        SetExpr::SetOperation { left, .. } => Some(left),
        _ => None,
    }
}

fn has_wildcard(body: &SetExpr) -> bool {
    match body {
        SetExpr::Select(select) => select.projection.iter().any(|item| {
            matches!(
                item,
                SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..)
            )
        }),
        SetExpr::SetOperation { left, right, .. } => has_wildcard(left) || has_wildcard(right),
        SetExpr::Query(query) => has_wildcard(&query.body),
        _ => false,
    }
}

/// Marks in `computed` the places where a SELECT of the step `body` computes
/// the column of that place.
fn mark_computed(body: &SetExpr, columns: &[String], computed: &mut [bool]) {
    match body {
        SetExpr::Select(select) => {
            // Behind a wildcard the places aren't known.
            let items = select.projection.iter().map_while(|item| match item {
                SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => {
                    Some(expr)
                }
                _ => None,
            });
            for ((item, column), computed) in items.zip(columns).zip(computed) {
                *computed |= computes(item, column);
            }
        }
        SetExpr::SetOperation { left, right, .. } => {
            mark_computed(left, columns, computed);
            mark_computed(right, columns, computed);
        }
        SetExpr::Query(query) => mark_computed(&query.body, columns, computed),
        _ => {}
    }
}

/// Whether `expr` is arithmetic on the column `column`. Snowflake leaves a
/// `* 1` out before it types a step, so that isn't.
fn computes(expr: &Expr, column: &str) -> bool {
    match expr {
        Expr::Nested(inner) => computes(inner, column),
        Expr::BinaryOp { left, op, right } => {
            let one = |e: &Expr| matches!(e, Expr::Value(v) if is_one(&v.value));
            let arithmetic = match op {
                BinaryOperator::Plus | BinaryOperator::Minus | BinaryOperator::Divide => true,
                BinaryOperator::Multiply => !one(left) && !one(right),
                _ => false,
            };
            arithmetic && (reads(left, column) || reads(right, column))
        }
        _ => false,
    }
}

/// Whether `value` is the number 1, as `1` or `1.0`.
fn is_one(value: &Value) -> bool {
    let Value::Number(text, _) = value else {
        return false;
    };
    match text.split_once('.') {
        Some((whole, fraction)) => whole == "1" && fraction.bytes().all(|digit| digit == b'0'),
        None => text == "1",
    }
}

/// Whether `expr` is the column `column`, or arithmetic on it, in brackets or
/// times 1 too.
fn reads(expr: &Expr, column: &str) -> bool {
    match expr {
        Expr::Identifier(id) => id.value == column,
        Expr::CompoundIdentifier(parts) => parts.last().is_some_and(|id| id.value == column),
        Expr::Nested(inner) => reads(inner, column),
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Multiply,
            right,
        } if matches!(&**right, Expr::Value(v) if is_one(&v.value)) => reads(left, column),
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Multiply,
            right,
        } if matches!(&**left, Expr::Value(v) if is_one(&v.value)) => reads(right, column),
        _ => computes(expr, column),
    }
}

/// Whether `cte` is the recursion of that name: it reads itself.
fn is_it(cte: &Cte, name: &str) -> bool {
    let SetExpr::SetOperation { right, .. } = &*cte.query.body else {
        return false;
    };
    cte.alias.name.value == name
        && visit_relations(right, |relation| match relation.0.as_slice() {
            [ObjectNamePart::Identifier(id)] if id.value == name => ControlFlow::Break(()),
            _ => ControlFlow::Continue(()),
        })
        .is_break()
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

impl VisitorMut for Retype<'_> {
    type Break = ();

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        for cte in query.with.iter_mut().flat_map(|with| &mut with.cte_tables) {
            if is_it(cte, self.name) {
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
