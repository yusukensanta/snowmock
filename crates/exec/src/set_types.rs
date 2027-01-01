//! Planning a statement again where the type of a set operation isn't that of
//! its first branch ([`crate::tz_sets`]): the engine plans what reads it for the
//! branch's type, so the branch is converted in the statement's text
//! ([`snowmock_sql::wrap_first_branches`]).

use std::collections::{BTreeMap, HashSet};

use datafusion::error::{DataFusionError, Result};
use datafusion::execution::session_state::SessionState;
use datafusion::logical_expr::LogicalPlan;
use datafusion::prelude::{DataFrame, SessionContext};
use snowmock_core::SfError;
use snowmock_sql::{
    BranchColumn, name_window_in_qualify, set_operation_queries, wrap_first_branches,
};

use crate::tz_sets::{self, Mistyped};
use crate::{engine_error, order_by_all, recursive_retry, variant};

/// The engine's own plan of `sql`.
pub(crate) async fn parsed(
    ctx: &SessionContext,
    sql: &str,
) -> Result<(SessionState, LogicalPlan), DataFusionError> {
    let mut planned = match order_by_all::sql(ctx, sql).await {
        Err(e) => variant::plan_again(ctx, sql, e).await,
        planned => planned,
    };
    if let Err(error) = &planned
        && error
            .to_string()
            .contains("QUALIFY clause requires window functions")
        && let Some(next) = name_window_in_qualify(sql)
    {
        planned = match order_by_all::sql(ctx, &next).await {
            Err(e) => variant::plan_again(ctx, &next, e).await,
            planned => planned,
        };
    }
    // One column only: Snowflake types the columns together, so with two the
    // types could depend on which one the engine refused first (#750).
    if let Err(error) = &planned
        && let Some(next) = recursive_retry::rewritten(sql, error)
        && let Ok(retried) = ctx.sql(&next).await
    {
        planned = Ok(retried);
    }
    if let Err(error) = &planned
        && let Some(widened) = recursive_retry::widened(ctx, sql, error).await
    {
        planned = Ok(widened);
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
    /// The set operations that say nothing when they are planned alone.
    settled: HashSet<String>,
}

impl<'a> SetTypes<'a> {
    pub(crate) fn new(sql: &'a str) -> Self {
        Self {
            sql,
            text: sql.to_string(),
            columns: None,
            settled: HashSet::new(),
        }
    }

    /// Whether a column of the text is converted.
    fn converts(&self) -> bool {
        let mut columns = self.columns.iter().flat_map(BTreeMap::values).flatten();
        columns.any(|column| column.call.is_some())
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
            let known = all.entry(number).or_default();
            // More branches of a `UNION BY NAME` can have more columns, which come last.
            let more = columns.iter().skip(known.len()).map(|c| BranchColumn {
                name: c.name.clone(),
                call: None,
                missing: c.missing,
            });
            known.extend(more.collect::<Vec<_>>());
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
    /// before there is a plan to see that in, so each is planned alone, as far as it
    /// is converted. Whether there is a new text to plan, which each time converts one
    /// more. `reported` is the error to give if there is none in the end: that of the
    /// statement as it was written, or the last one with a branch converted.
    pub(crate) async fn after_error(
        &mut self,
        ctx: &SessionContext,
        error: SfError,
        reported: &mut Option<SfError>,
    ) -> bool {
        // An unknown column, table or function.
        let unknown = ["000904", "002003", "002139"].contains(&error.code.as_str());
        if reported.is_none() || self.converts() {
            *reported = Some(error);
        }
        if unknown {
            return false;
        }
        let known = self.columns.clone().unwrap_or_default();
        let queries = wrap_first_branches(self.sql, &known)
            .map(|marked| set_operation_queries(&marked))
            .unwrap_or_default();
        let mut found = Vec::new();
        for query in queries {
            if self.settled.contains(&query) {
                continue;
            }
            // One that can't be planned alone says nothing.
            let columns = match parsed(ctx, &query).await {
                Ok((_, plan)) => tz_sets::mistyped(&plan),
                Err(_) => Ok(Vec::new()),
            };
            match columns {
                Ok(columns) if columns.is_empty() => {
                    self.settled.insert(query);
                }
                Ok(columns) => found.extend(columns),
                // Snowflake refuses the set operation itself.
                Err(error) => {
                    *reported = Some(engine_error(&error));
                    return false;
                }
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
        // nothing computes with it.
        if tz_sets::passed_on(plan)? {
            return Ok(false);
        }
        Err(DataFusionError::External(Box::new(SfError::not_supported(
            "computing with a set operation whose first branch is not the timestamp that \
             it is and doesn't name its columns",
        ))))
    }
}
