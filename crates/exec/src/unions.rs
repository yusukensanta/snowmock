//! The columns of nested unions, by position.
//!
//! `a UNION ALL b UNION ALL c` is planned as a union of `c` and the union of
//! `a` and `b`. If they have a number column (see [`crate::set_numbers`]), or
//! columns of different types, there is a projection between them, and the
//! engine's `optimize_unions` makes one union of both by moving a copy of it onto
//! each of `a` and `b`. The projection reads the inner union's columns, which
//! have the names of `a`'s and no table. The columns of a branch can have a table
//! or other names, and then the copy reads a column its input doesn't have under
//! that name. Over `SELECT p.x, q.y FROM p
//! JOIN q …` it reads `y`: the engine's filter pushdown doesn't find a `y` without
//! a table in the branch and passes a condition on it on as written, down to the
//! join, where `y` is the first column of that name, `p.y` (#325). Over
//! `SELECT DISTINCT b, a …` in a union with columns `a` and `b` it swaps the two.
//!
//! [`FlattenUnions`] gives the branches the inner union's column names first, by
//! position, so that the copies read what the projection read.
//!
//! A union's columns have the lengths and scales of all branches in their
//! metadata. The engine's `propagate_empty_relation`
//! drops a branch without rows but not what its columns added, and the operator
//! that runs an aggregate checks the two against each other and fails (#328).
//! [`KeepMetadata`] puts a projection with the metadata over what is left.

use std::sync::Arc;

use arrow::datatypes::FieldRef;
use datafusion::common::DFSchema;
use datafusion::common::metadata::FieldMetadata;
use datafusion::common::tree_node::Transformed;
use datafusion::error::Result;
use datafusion::logical_expr::expr::Alias;
use datafusion::logical_expr::{Expr, LogicalPlan, Projection, Union};
use datafusion::optimizer::optimizer::ApplyOrder;
use datafusion::optimizer::{OptimizerConfig, OptimizerRule};

/// `rules` with [`FlattenUnions`] in place of the engine's `optimize_unions`, and
/// [`KeepMetadata`] in place of its `propagate_empty_relation`.
pub(crate) fn optimizer_rules(
    mut rules: Vec<Arc<dyn OptimizerRule + Send + Sync>>,
) -> Vec<Arc<dyn OptimizerRule + Send + Sync>> {
    for rule in &mut rules {
        if rule.name() == "optimize_unions" {
            *rule = Arc::new(FlattenUnions(Arc::clone(rule)));
        } else if rule.name() == "propagate_empty_relation" {
            *rule = Arc::new(KeepMetadata(Arc::clone(rule)));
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

/// The engine's `propagate_empty_relation`, which keeps the metadata of a union's
/// columns when it drops branches.
#[derive(Debug)]
struct KeepMetadata(Arc<dyn OptimizerRule + Send + Sync>);

impl OptimizerRule for KeepMetadata {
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
        if let LogicalPlan::Union(union) = &plan
            && let Some(kept) = without_empty_branches(union)?
        {
            return Ok(Transformed::yes(kept));
        }
        self.0.rewrite(plan, config)
    }
}

/// `union` without its empty branches, under a projection that gives the columns
/// the metadata they had. `None` if there is nothing to drop or to give back.
fn without_empty_branches(union: &Union) -> Result<Option<LogicalPlan>> {
    let filled = union.inputs.iter().filter(|branch| match branch.as_ref() {
        LogicalPlan::EmptyRelation(empty) => empty.produce_one_row,
        _ => true,
    });
    let filled: Vec<_> = filled.map(Arc::clone).collect();
    if filled.len() == union.inputs.len() {
        return Ok(None);
    }
    let rest = match filled.as_slice() {
        [] => return Ok(None),
        [branch] => Arc::clone(branch),
        _ => Arc::new(LogicalPlan::Union(Union::try_new_with_loose_types(filled)?)),
    };
    let same = |(had, has): (&FieldRef, &FieldRef)| had.metadata() == has.metadata();
    let has = rest.schema().fields().iter();
    if union.schema.fields().iter().zip(has).all(same) {
        return Ok(None);
    }
    let columns = rest.schema().columns().into_iter();
    let columns = columns
        .zip(union.schema.iter())
        .map(|(column, (table, had))| {
            let metadata = FieldMetadata::from(had.as_ref());
            Expr::Column(column).alias_qualified_with_metadata(
                table.cloned(),
                had.name(),
                Some(metadata),
            )
        });
    let columns = columns.collect();
    Projection::try_new(columns, rest).map(|p| Some(LogicalPlan::Projection(p)))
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

    const JOIN: &str = "select p.x, q.y from p join q on p.id = q.id";

    /// Two branches, with the row `3 6` between them.
    const TWO: &str = "select id, v from s where v = 6 union all select id, v from s where v = 7";

    /// The rows of `union` that meet `condition` are `expected`.
    fn check(union: &str, condition: &str, expected: &[&str]) {
        let query = format!("{JOINED} select * from ({union}) z where {condition}");
        assert_eq!(rows(&query), expected, "{query}");
    }

    #[test]
    fn a_condition_over_three_branches_tests_its_own_column() {
        let union = format!("{JOIN} union all {TWO}");
        let cases: [(&str, &[&str]); 11] = [
            ("z.y = 5", &[]),
            ("z.y = 13", &["3 13"]),
            ("z.y < 12", &["1 11", "3 6"]),
            ("z.y <> 5 and z.x = 1", &["1 11"]),
            ("z.y in (5, 12)", &["2 12"]),
            ("z.y between 5 and 11", &["1 11", "3 6"]),
            ("z.y is null", &[]),
            ("z.y = 5 or z.x = 4", &["4 14"]),
            ("z.y - z.x = 10 and z.x > 2", &["3 13", "4 14"]),
            ("z.y in (select v + 7 from s)", &["2 12", "3 13"]),
            ("exists (select 1 from s where s.v = z.y)", &["3 6"]),
        ];
        for (condition, expected) in cases {
            check(&union, condition, expected);
        }
    }

    #[test]
    fn a_join_can_be_any_branch_of_any_union() {
        for (union, column, expected) in [
            (format!("{TWO} union all {JOIN}"), "v", vec!["3 13"]),
            (
                format!("({JOIN} union all {TWO}) union all ({TWO} union all {JOIN})"),
                "y",
                vec!["3 13", "3 13"],
            ),
            (
                format!("{JOIN} union {TWO} union {JOIN}"),
                "y",
                vec!["3 13"],
            ),
        ] {
            check(&union, &format!("z.{column} = 13"), &expected);
        }
    }

    #[test]
    fn a_condition_over_a_branch_of_any_kind_tests_its_own_column() {
        let cases: [(&str, &str, &[&str]); 5] = [
            (
                "select p.x, q.y from p left join q on p.id = q.id and q.id > 3",
                "z.y is null and z.x < 3",
                &["1 null", "2 null"],
            ),
            (
                "select b.x, a.y from p a join p b on a.x = b.x + 1",
                "z.y = 6",
                &["2 6", "3 6"],
            ),
            (
                "select p.x, max(q.y) y from p join q on p.id = q.id group by p.x",
                "z.y = 13",
                &["3 13"],
            ),
            (
                "select p.x, q.y from p join q on p.id = q.id group by p.x, q.y",
                "z.y = 13",
                &["3 13"],
            ),
            (
                "select distinct p.x, q.y from p join q on p.id = q.id",
                "z.y = 13",
                &["3 13"],
            ),
        ];
        for (branch, condition, expected) in cases {
            check(&format!("{branch} union all {TWO}"), condition, expected);
        }
    }

    /// The engine gives the union's second `id` a name that no branch has.
    #[test]
    fn a_branch_can_have_two_columns_of_one_name() {
        let join = "select p.id, q.id from p join q on p.id + 1 = q.id";
        for union in [
            format!("{join} union all {TWO}"),
            format!("{TWO} union all {join}"),
            format!("{join} union all {join} union all {TWO}"),
        ] {
            let joins = union.matches(join).count();
            let query = format!("{JOINED} select * from ({union}) z(a, b) where z.b");
            assert_eq!(rows(&format!("{query} = 2")), vec!["1 2"; joins], "{union}");
            assert_eq!(rows(&format!("{query} = 6")), ["3 6"], "{union}");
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

    /// The statements of #328, and others with a branch that the condition
    /// leaves empty and that has columns of another length or scale.
    #[test]
    fn a_branch_without_rows_can_have_other_lengths_and_scales() {
        let cases: [(&str, &[&str]); 9] = [
            (
                "select p.x from (select null x from s where 1 = 0 union all select id from s) p \
                 where p.x in (select z.x from (select min(id) x from s union all \
                 select distinct id from s where 1 = 0) z)",
                &["1"],
            ),
            (
                "select x, count(*) from (select id, null x from s union all select id, v from s \
                 union all select v, id from s) z where x = 5 group by x",
                &["5 2"],
            ),
            (
                "select distinct x from (select distinct v, null x from s union all \
                 select id, id i from s union all select v, id from s) z where v <> x",
                &["1", "2", "3"],
            ),
            (
                "select x, count(*) from (select 'abc' x from s union all select 'z' from s \
                 union all select 'yy' from s) z where x <> 'yy' group by x",
                &["abc 4", "z 4"],
            ),
            (
                "select x, max(y) from (select null x, 1 y union all select 'a', 2 union all \
                 select 'bcd', 3 union all select 'bcd', 5) z where y > 1 group by x",
                &["a 2", "bcd 5"],
            ),
            (
                "select x::varchar, count(*) from (select '2024-05-01'::timestamp x, 1 y \
                 union select '2024-05-02'::date, 2 union select '2024-05-03'::date, 3) z \
                 where y > 1 group by x",
                &["2024-05-02 00:00:00.000 1", "2024-05-03 00:00:00.000 1"],
            ),
            (
                "select x, y from (select 'zz' x, 1 y union select null, 2 from s where 1 = 0 \
                 union select 'a', 3) z",
                &["a 3", "zz 1"],
            ),
            (
                "select x, count(*) from (select null x, 1 y union all select 'a', 1) z \
                 where y > 1 group by x",
                &[],
            ),
            (
                "select x, count(*) from (select null x, 1 y union all select 'a', 2) z \
                 where y > 1 group by x",
                &["a 1"],
            ),
        ];
        for (query, expected) in cases {
            assert_eq!(
                rows(&format!("o as (select 1) {query}")),
                expected,
                "{query}"
            );
        }
    }
}
