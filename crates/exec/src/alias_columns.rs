//! The column list after an alias in `FROM`, as Snowflake reads it (recorded
//! 2026-12-27): a short list renames the first columns, and a longer one than
//! there are columns is `001087`. The engine takes only a list that names every
//! column. (A list after a reference to a `WITH` query says nothing, which
//! `snowmock-sql` sees to.)

use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::planner::{
    PlannedRelation, RelationPlanner, RelationPlannerContext, RelationPlanning,
};
use datafusion::sql::sqlparser::ast::{Ident, TableAlias, TableAliasColumnDef, TableFactor};
use snowmock_core::SfError;

use crate::unique_keys::forget_output;

/// Plans a relation whose alias has a column list.
#[derive(Debug)]
pub(crate) struct Planner;

impl RelationPlanner for Planner {
    fn plan_relation(
        &self,
        mut relation: TableFactor,
        context: &mut dyn RelationPlannerContext,
    ) -> Result<RelationPlanning> {
        // Without its alias the relation comes back here, and is left to the others.
        // The alias is given once, with all the columns: a `LATERAL` that reads an
        // outer column is wrapped around the one alias it has.
        let Some(list) = take_alias(&mut relation) else {
            return Ok(RelationPlanning::Original(Box::new(relation)));
        };
        let is_subquery = matches!(relation, TableFactor::Derived { .. });
        let mut plan = context.plan(relation)?;
        if is_subquery {
            // Which `unique_keys` does for a subquery that it sees with its alias.
            plan = forget_output(plan)?.data;
        }
        let fields = plan.schema().fields();
        if list.columns.len() > fields.len() {
            let alias = context.normalize_ident(list.name);
            return Err(DataFusionError::External(Box::new(SfError::new(
                "001087",
                "42601",
                format!(
                    "SQL compilation error:\nMismatch between number of columns produced by \
                     '{alias}' and the number of aliases specified."
                ),
            ))));
        }
        let mut columns = list.columns;
        columns.extend(
            fields
                .iter()
                .skip(columns.len())
                .map(|field| TableAliasColumnDef {
                    name: Ident::with_quote('"', field.name()),
                    data_type: None,
                }),
        );
        let alias = TableAlias { columns, ..list };
        Ok(RelationPlanning::Planned(Box::new(PlannedRelation::new(
            plan,
            Some(alias),
        ))))
    }
}

/// The alias of `relation` if it lists columns, taken off the relation.
fn take_alias(relation: &mut TableFactor) -> Option<TableAlias> {
    let (TableFactor::Table { alias, .. }
    | TableFactor::Derived { alias, .. }
    | TableFactor::Function { alias, .. }
    | TableFactor::TableFunction { alias, .. }
    | TableFactor::UNNEST { alias, .. }) = relation
    else {
        return None;
    };
    alias.take_if(|alias| !alias.columns.is_empty())
}
