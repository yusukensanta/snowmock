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
use crate::{order_by_all, recursive_retry, timestamp_tz, variant};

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
    fn convert(&mut self, found: Vec<Mistyped>) -> bool {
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
                if known.call.is_none() && column.call.is_some() {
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
        let to_tz = |c: &BranchColumn| {
            let call = c.call.as_ref();
            call.is_some_and(|call| call.starts_with(timestamp_tz::NAME))
        };
        let any_tz = found.iter().any(|(_, columns)| columns.iter().any(to_tz));
        if self.convert(found) {
            return Ok(true);
        }
        // The branch is then converted in the plan, which is right as long as
        // nothing computes with it. The engine finds the other timestamps' types itself.
        if !any_tz || tz_sets::passed_on(plan)? {
            return Ok(false);
        }
        Err(DataFusionError::External(Box::new(SfError::not_supported(
            "computing with a set operation whose first branch is not the timestamp that \
             it is and doesn't name its columns",
        ))))
    }
}
