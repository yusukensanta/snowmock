//! The columns of nested unions, by position.
//!
//! `a UNION ALL b UNION ALL c` is planned as a union of `c` and the union of
//! `a` and `b`. If the columns of the two unions differ in type there is a
//! projection with casts between them (from the engine, or from
//! [`crate::set_numbers`]), and the engine's `optimize_unions` makes one union of
//! both by moving a copy of it onto each of `a` and `b`. The projection reads
//! the inner union's columns, which have the names of `a`'s and no table. The
//! columns of a branch can have a table or other names, and then the copy reads a
//! column its input doesn't have under that name. Over `SELECT p.x, q.y FROM p
//! JOIN q …` it reads `y`: the engine's filter pushdown doesn't find a `y` without
//! a table in the branch and passes a condition on it on as written, down to the
//! join, where `y` is the first column of that name, `p.y` (#325). Over
//! `SELECT DISTINCT b, a …` in a union with columns `a` and `b` it swaps the two.
//!
//! [`FlattenUnions`] gives the branches the inner union's column names first, by
//! position, so that the copies read what the projection read.

use std::sync::Arc;

use datafusion::common::DFSchema;
use datafusion::common::tree_node::Transformed;
use datafusion::error::Result;
use datafusion::logical_expr::expr::Alias;
use datafusion::logical_expr::{Expr, LogicalPlan, Projection, Union};
use datafusion::optimizer::optimizer::ApplyOrder;
use datafusion::optimizer::{OptimizerConfig, OptimizerRule};

/// `rules` with [`FlattenUnions`] in place of the engine's `optimize_unions`.
pub(crate) fn optimizer_rules(
    mut rules: Vec<Arc<dyn OptimizerRule + Send + Sync>>,
) -> Vec<Arc<dyn OptimizerRule + Send + Sync>> {
    for rule in &mut rules {
        if rule.name() == "optimize_unions" {
            *rule = Arc::new(FlattenUnions(Arc::clone(rule)));
        }
    }
    rules
}

/// The engine's `optimize_unions`, on unions whose branches have its column names.
#[derive(Debug)]
struct FlattenUnions(Arc<dyn OptimizerRule + Send + Sync>);

impl OptimizerRule for FlattenUnions {
    fn name(&self) -> &str {
        self.0.name()
    }

    fn apply_order(&self) -> Option<ApplyOrder> {
        self.0.apply_order()
    }

    fn rewrite(
        &self,
        plan: LogicalPlan,
        config: &dyn OptimizerConfig,
    ) -> Result<Transformed<LogicalPlan>> {
        // The rule works from the bottom up: this projection comes before the
        // union above it, if there is one, takes the projection apart.
        if let LogicalPlan::Projection(projection) = &plan
            && let LogicalPlan::Union(union) = projection.input.as_ref()
            && !union.inputs.iter().all(|b| has_names(b, &union.schema))
        {
            let inputs = union.inputs.iter();
            let union = LogicalPlan::Union(Union {
                inputs: inputs
                    .map(|branch| named(branch, &union.schema))
                    .collect::<Result<_>>()?,
                schema: Arc::clone(&union.schema),
            });
            return Ok(Transformed::yes(LogicalPlan::Projection(
                Projection::try_new_with_schema(
                    projection.expr.clone(),
                    Arc::new(union),
                    Arc::clone(&projection.schema),
                )?,
            )));
        }
        self.0.rewrite(plan, config)
    }
}

/// Whether the columns of `branch` have the names of `schema`'s, and no table.
fn has_names(branch: &LogicalPlan, schema: &DFSchema) -> bool {
    branch
        .schema()
        .iter()
        .zip(schema.fields())
        .all(|((table, field), named)| table.is_none() && field.name() == named.name())
}

/// `branch` with the column names of `schema`, by position.
fn named(branch: &Arc<LogicalPlan>, schema: &DFSchema) -> Result<Arc<LogicalPlan>> {
    if has_names(branch, schema) {
        return Ok(Arc::clone(branch));
    }
    let (columns, input) = match branch.as_ref() {
        LogicalPlan::Projection(p) => (p.expr.clone(), Arc::clone(&p.input)),
        other => {
            let columns = other.schema().columns();
            let columns = columns.into_iter().map(Expr::Column).collect();
            (columns, Arc::clone(branch))
        }
    };
    let columns = columns
        .into_iter()
        .zip(schema.fields())
        .map(|(column, field)| match column {
            Expr::Alias(alias) => Expr::Alias(Alias {
                relation: None,
                name: field.name().clone(),
                ..alias
            }),
            column => column.alias(field.name()),
        })
        .collect();
    Projection::try_new(columns, input).map(|p| Arc::new(LogicalPlan::Projection(p)))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use snowmock_core::{Timestamp, Value};
    use snowmock_storage::PartitionStore;

    use crate::Engine;

    const T0: Timestamp = Timestamp::from_micros(1_715_000_000_000_000);

    /// The rows of `query`, sorted, as text.
    fn rows(query: &str) -> Vec<String> {
        let engine = Engine::new(PartitionStore::in_memory());
        let sql = format!(
            "with s as (select * from (values (1, 5), (2, 5), (3, 6), (4, null)) s(id, v)), \
             w as (select * from (values ('a', 'p'), ('b', 'q'), ('b', 'q')) w(a, b)), {query}"
        );
        let result = engine.query(&sql, vec![], T0);
        let result = result.unwrap_or_else(|e| panic!("{query}: {e:?}"));
        let text = |value: &Value| match value {
            Value::Number { unscaled, scale: 0 } => unscaled.to_string(),
            Value::Text(text) => text.clone(),
            Value::Null => "null".to_string(),
            other => format!("{other:?}"),
        };
        let row = |row: &Vec<Value>| row.iter().map(text).collect::<Vec<_>>().join(" ");
        let mut rows: Vec<String> = result.rows.iter().map(row).collect();
        rows.sort_unstable();
        rows
    }

    /// Both sides of the join have a `y`, and the branch returns `q`'s, 11 to 14.
    const JOINED: &str = "p as (select id x, v y, id from s), q as (select id, id + 10 y from s)";

    #[test]
    fn a_condition_over_three_branches_tests_its_own_column() {
        let join = "select p.x, q.y from p join q on p.id = q.id";
        let two = "select id, v from s where v = 6 union all select id, v from s where v = 7";
        let cases: [(&str, String, &str, &[&str]); 19] = [
            (
                "the issue",
                format!("{join} union all {two}"),
                "z.y = 5",
                &[],
            ),
            (
                "rows it dropped",
                format!("{join} union all {two}"),
                "z.y = 13",
                &["3 13"],
            ),
            (
                "last",
                format!("{two} union all {join}"),
                "z.v = 13",
                &["3 13"],
            ),
            (
                "nested",
                format!("({join} union all {two}) union all ({two} union all {join})"),
                "z.y = 13",
                &["3 13", "3 13"],
            ),
            (
                "distinct union",
                format!("{join} union {two} union {join}"),
                "z.y = 13",
                &["3 13"],
            ),
            (
                "range",
                format!("{join} union all {two}"),
                "z.y < 12",
                &["1 11", "3 6"],
            ),
            (
                "not equal",
                format!("{join} union all {two}"),
                "z.y <> 5 and z.x = 1",
                &["1 11"],
            ),
            (
                "in",
                format!("{join} union all {two}"),
                "z.y in (5, 12)",
                &["2 12"],
            ),
            (
                "between",
                format!("{join} union all {two}"),
                "z.y between 5 and 11",
                &["1 11", "3 6"],
            ),
            (
                "null",
                format!("{join} union all {two}"),
                "z.y is null",
                &[],
            ),
            (
                "or",
                format!("{join} union all {two}"),
                "z.y = 5 or z.x = 4",
                &["4 14"],
            ),
            (
                "expression",
                format!("{join} union all {two}"),
                "z.y - z.x = 10 and z.x > 2",
                &["3 13", "4 14"],
            ),
            (
                "subquery",
                format!("{join} union all {two}"),
                "z.y in (select v + 7 from s)",
                &["2 12", "3 13"],
            ),
            (
                "correlated",
                format!("{join} union all {two}"),
                "exists (select 1 from s where s.v = z.y)",
                &["3 6"],
            ),
            (
                "left join",
                format!(
                    "select p.x, q.y from p left join q on p.id = q.id and q.id > 3 union all {two}"
                ),
                "z.y is null and z.x < 3",
                &["1 null", "2 null"],
            ),
            (
                "self-join",
                format!("select b.x, a.y from p a join p b on a.x = b.x + 1 union all {two}"),
                "z.y = 6",
                &["2 6", "3 6"],
            ),
            (
                "aggregate",
                format!(
                    "select p.x, max(q.y) y from p join q on p.id = q.id group by p.x union all {two}"
                ),
                "z.y = 13",
                &["3 13"],
            ),
            (
                "group keys",
                format!(
                    "select p.x, q.y from p join q on p.id = q.id group by p.x, q.y union all {two}"
                ),
                "z.y = 13",
                &["3 13"],
            ),
            (
                "distinct",
                format!("select distinct p.x, q.y from p join q on p.id = q.id union all {two}"),
                "z.y = 13",
                &["3 13"],
            ),
        ];
        for (name, union, condition, expected) in cases {
            let query = format!("{JOINED} select * from ({union}) z where {condition}");
            assert_eq!(rows(&query), expected, "{name}");
        }
    }

    /// The statement with constants in the issue, and its CTE.
    #[test]
    fn a_condition_on_a_constant_tests_its_own_column() {
        let sides =
            "p as (select 7 x, 9 k, id, 5 y from s where id < 4), q as (select id, 3 y from s)";
        let union = "select p.x, q.y from p join q on p.id = q.id \
                     union all select 1 x, 0 y from s union all select 1 x, 0 y from s";
        for (condition, expected) in [("z.y = 5", 0), ("z.y = 3", 3), ("z.y = 0", 8)] {
            let derived = format!("{sides} select * from ({union}) z where {condition}");
            assert_eq!(rows(&derived).len(), expected, "{derived}");
            let cte = format!("{sides}, z as ({union}) select * from z where {condition}");
            assert_eq!(rows(&cte).len(), expected, "{cte}");
        }
    }

    /// The third branch is a timestamp, which puts a cast above the inner union.
    #[test]
    fn a_nested_union_takes_its_branches_columns_by_position() {
        let inner = "select distinct a, b, '2024-05-01'::date d from w";
        let last = "select 'x', 'y', '2024-05-02'::timestamp";
        for second in [
            "select distinct b, a, '2024-05-01'::date d from w",
            "(select b, a, '2024-05-01'::date d from w order by a limit 2)",
        ] {
            let z = format!("z as ({inner} union all {second} union all {last})");
            let all = rows(&format!("{z} select a, b from z"));
            assert_eq!(all, ["a p", "b q", "p a", "q b", "x y"], "{second}");
            let kept = rows(&format!("{z} select a from z where b = 'a'"));
            assert_eq!(kept, ["p"], "{second}");
        }
    }
}
