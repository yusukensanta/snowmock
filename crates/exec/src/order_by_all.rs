//! `ORDER BY ALL`, which sorts by every column of the result, from the first.
//!
//! The engine plans it, but the parser it reads SQL with takes `ALL` there for
//! the name of a column. So the statement is read first and set right. Nothing
//! else is written as `ALL` without quotes, a reserved word of Snowflake.

use std::ops::ControlFlow;

use datafusion::error::Result;
use datafusion::prelude::{DataFrame, SessionContext};
use datafusion::sql::parser::Statement;
use datafusion::sql::sqlparser::ast::{
    Expr, OrderByKind, OrderByOptions, Query, VisitMut, VisitorMut,
};

/// [`SessionContext::sql`].
pub(crate) async fn sql(ctx: &SessionContext, sql: &str) -> Result<DataFrame> {
    // As the statement is printed.
    if !sql.contains("ORDER BY ALL") {
        return ctx.sql(sql).await;
    }
    let state = ctx.state();
    let dialect = state.config().options().sql_parser.dialect;
    let mut statement = state.sql_to_statement(sql, &dialect)?;
    if let Statement::Statement(statement) = &mut statement {
        #[expect(clippy::disallowed_methods, reason = "the only visitor of this crate")]
        let _ = VisitMut::visit(statement.as_mut(), &mut All);
    }
    let plan = state.statement_to_plan(statement).await?;
    ctx.execute_logical_plan(plan).await
}

struct All;

impl VisitorMut for All {
    type Break = ();

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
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
