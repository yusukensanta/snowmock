//! Planning a statement again where the type of a set operation isn't that of
//! its first branch ([`crate::tz_sets`]): the engine plans what reads it for the
//! branch's type, so the branch is converted in the statement's text
//! ([`snowmock_sql::wrap_first_branches`]).

use std::collections::BTreeMap;

use datafusion::error::{DataFusionError, Result};
use datafusion::execution::session_state::SessionState;
use datafusion::logical_expr::LogicalPlan;
use datafusion::prelude::{DataFrame, SessionContext};
use snowmock_core::SfError;
use snowmock_sql::{BranchColumn, set_operation_queries, wrap_first_branches};

use crate::tz_sets::{self, Mistyped};
use crate::{order_by_all, recursive_retry, variant};

/// The engine's own plan of `sql`.
pub(crate) async fn parsed(
    ctx: &SessionContext,
    sql: &str,
) -> Result<(SessionState, LogicalPlan), DataFusionError> {
    let mut planned = match order_by_all::sql(ctx, sql).await {
        Err(e) => variant::plan_again(ctx, sql, e).await,
        planned => planned,
    };
    // One column only: Snowflake types the columns together, so with two the
    // types could depend on which one the engine refused first (#750).
    if let Err(error) = &planned
        && let Some(next) = recursive_retry::rewritten(sql, error)
        && let Ok(retried) = ctx.sql(&next).await
    {
        planned = Ok(retried);
    }
    planned.map(DataFrame::into_parts)
}

/// The text of one statement as far as it is converted.
pub(crate) struct SetTypes<'a> {
    sql: &'a str,
    /// What to plan.
    pub(crate) text: String,
    /// The columns that are converted, by the number of the chain; `None` while
    /// the text is the statement's own.
    columns: Option<BTreeMap<usize, Vec<BranchColumn>>>,
}

impl<'a> SetTypes<'a> {
    pub(crate) fn new(sql: &'a str) -> Self {
        Self {
            sql,
            text: sql.to_string(),
            columns: None,
        }
    }

    /// Whether the text is still the statement's own.
    pub(crate) fn untouched(&self) -> bool {
        self.columns.is_none()
    }

    /// Changes the text for the chains of `found`: the first time it only marks
    /// the first branches, so that their numbers can be told. `false` when that
    /// gives nothing new to plan.
    ///
    /// Each time it converts to one type only: a chain that has another for a branch may
    /// get a higher one once that is converted. One that the text doesn't mark never is, so
    /// it leaves the lower types to the plan.
    fn convert(&mut self, found: Vec<Mistyped>) -> bool {
        let calls = found
            .iter()
            .flat_map(|(_, columns)| columns.iter().filter_map(|c| c.call.as_deref()));
        let highest = calls.map(tz_sets::rank).max();
        let mut changed = self.columns.is_none();
        let all = self.columns.get_or_insert_default();
        for (number, columns) in found {
            let Some(number) = number else { continue };
            let known = all.entry(number).or_insert_with(|| {
                let unconverted = |c: &BranchColumn| BranchColumn {
                    name: c.name.clone(),
                    call: None,
                };
                columns.iter().map(unconverted).collect()
            });
            for (known, column) in known.iter_mut().zip(columns) {
                let rank = column.call.as_deref().map(tz_sets::rank);
                if known.call.is_none() && rank.is_some() && rank == highest {
                    known.call = column.call;
                    changed = true;
                }
            }
        }
        let again = changed
            .then(|| wrap_first_branches(self.sql, all))
            .flatten();
        let Some(again) = again else { return false };
        self.text = again;
        true
    }

    /// What reads a set operation can fail for the type of its first branch
    /// before there is a plan to see that in, so each is planned alone. Whether
    /// there is a new text to plan.
    pub(crate) async fn after_error(&mut self, ctx: &SessionContext) -> bool {
        let queries = wrap_first_branches(self.sql, &BTreeMap::new())
            .map(|marked| set_operation_queries(&marked))
            .unwrap_or_default();
        let mut found = Vec::new();
        for query in queries {
            // One that can't be planned alone says nothing.
            if let Ok((_, plan)) = parsed(ctx, &query).await {
                found.extend(tz_sets::mistyped(&plan).unwrap_or_default());
            }
        }
        !found.is_empty() && self.convert(found)
    }

    /// Whether `plan`, of the text, has a set operation to convert there, which
    /// is then done.
    ///
    /// # Errors
    /// Where a branch can't be converted in the text and something computes
    /// with the set operation; where Snowflake refuses the set operation.
    pub(crate) fn after_plan(&mut self, plan: &LogicalPlan) -> Result<bool> {
        let found = tz_sets::mistyped(plan)?;
        if found.is_empty() {
            return Ok(false);
        }
        if self.convert(found) {
            return Ok(true);
        }
        // The branch is then converted in the plan, which is right as long as
        // nothing computes with it. The engine finds the other timestamps' types itself.
        if tz_sets::passed_on(plan)? {
            return Ok(false);
        }
        Err(DataFusionError::External(Box::new(SfError::not_supported(
            "computing with a set operation whose first branch is not the TIMESTAMP_TZ that \
             it is and doesn't name its columns",
        ))))
    }
}
