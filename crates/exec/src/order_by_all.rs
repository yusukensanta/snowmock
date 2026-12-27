//! What the engine plans and its parser doesn't read: the statement is read first
//! and set right.
//!
//! `ORDER BY ALL` sorts by every column of the result, from the first; the parser
//! takes `ALL` there for the name of a column, and nothing else is written as `ALL`
//! without quotes, a reserved word of Snowflake. A `WITH` query marked with
//! [`ONCE`] gets the engine's `MATERIALIZED`, which computes it once (#895).

use std::ops::ControlFlow;

use datafusion::common::not_impl_err;
use datafusion::common::tree_node::TreeNodeRecursion;
use datafusion::error::Result;
use datafusion::logical_expr::{LogicalPlan, MaterializedCtePlan};
use datafusion::prelude::{DataFrame, SessionContext};
use datafusion::sql::parser::Statement;
use datafusion::sql::sqlparser::ast::{
    CteAsMaterialized, Expr, OrderByKind, OrderByOptions, Query, SetExpr, TableFactor, VisitMut,
    VisitorMut,
};
use snowmock_sql::ONCE;

/// [`SessionContext::sql`].
pub(crate) async fn sql(ctx: &SessionContext, sql: &str) -> Result<DataFrame> {
    // As the statement is printed.
    if !sql.contains("ORDER BY ALL") && !sql.contains(ONCE) {
        return ctx.sql(sql).await;
    }
    let state = ctx.state();
    let dialect = state.config().options().sql_parser.dialect;
    let mut statement = state.sql_to_statement(sql, &dialect)?;
    let mut set_right = SetRight { marked: 0 };
    if let Statement::Statement(statement) = &mut statement {
        #[expect(clippy::disallowed_methods, reason = "the only visitor of this crate")]
        let _ = VisitMut::visit(statement.as_mut(), &mut set_right);
    }
    let plan = state.statement_to_plan(statement).await?;
    // The engine plans a query that reads the outer row in each place all the same.
    if materialized(&plan)? < set_right.marked {
        return not_impl_err!(
            "a WITH query with new values that reads the outer row and is read twice"
        );
    }
    ctx.execute_logical_plan(plan).await
}

/// The `WITH` queries of `plan` that are computed once.
fn materialized(plan: &LogicalPlan) -> Result<usize> {
    let mut found = 0;
    plan.apply_with_subqueries(|node| {
        if let LogicalPlan::MaterializedCte(MaterializedCtePlan::Cte(_)) = node {
            found += 1;
        }
        Ok(TreeNodeRecursion::Continue)
    })?;
    Ok(found)
}

struct SetRight {
    /// The `WITH` queries that were marked.
    marked: usize,
}

/// The query inside `query`, if it is marked with [`ONCE`].
fn unmarked(query: &Query) -> Option<Query> {
    let SetExpr::Select(select) = query.body.as_ref() else {
        return None;
    };
    let Some(Expr::Function(call)) = &select.selection else {
        return None;
    };
    if call.name.to_string() != ONCE {
        return None;
    }
    match &select.from.first()?.relation {
        TableFactor::Derived { subquery, .. } => Some(subquery.as_ref().clone()),
        _ => None,
    }
}

impl VisitorMut for SetRight {
    type Break = ();

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        for cte in query.with.iter_mut().flat_map(|with| &mut with.cte_tables) {
            if let Some(inner) = unmarked(&cte.query) {
                *cte.query = inner;
                cte.materialized = Some(CteAsMaterialized::Materialized);
                self.marked += 1;
            }
        }
        if let Some(order_by) = &mut query.order_by
            && let OrderByKind::Expressions(by) = &order_by.kind
            && let [only] = by.as_slice()
            && matches!(&only.expr, Expr::Identifier(name)
                if name.quote_style.is_none() && name.value.eq_ignore_ascii_case("all"))
        {
            let options: OrderByOptions = only.options.clone();
            order_by.kind = OrderByKind::All(options);
        }
        ControlFlow::Continue(())
    }
}
