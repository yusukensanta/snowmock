//! The types of the columns a correlated subquery reads from outside it.
//!
//! The engine's planner copies the field of such a column into the subquery's
//! expression, and nothing updates the copy. The passes that type a planned
//! statement as Snowflake does ([`crate::aggregates`], [`crate::plan_widths`],
//! [`crate::ltz`]) change the columns of set operations and aggregates, so the
//! copy went stale: over `(select 1 x union all select 2) p` a subquery's
//! `z.x = p.x` still took `p.x` for a 64-bit integer when it was a
//! `NUMBER(1,0)`. The engine then added no cast, and planned a join of keys of
//! different types, which fails or finds no match (#324).
//!
//! The engine's own walk makes it worse: it visits a node's subqueries before
//! the node's inputs. [`transform_up`] visits the inputs first and gives the
//! subqueries the types these have then, so each pass sees settled types on
//! both sides of a correlated condition.

use std::sync::Arc;

use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{DFSchema, ExprSchema, internal_err};
use datafusion::error::Result;
use datafusion::logical_expr::{Expr, Join, LogicalPlan, Subquery};

use crate::ltz::input_schema;

/// `plan` with `f` applied to each node, those of subqueries too, from the
/// leaves up. A node's inputs come before its subqueries, and the subqueries'
/// references to the node's columns have the inputs' new types.
///
/// `f` has to recompute the schema of the nodes it gets, as for any walk that
/// changes types.
pub(crate) fn transform_up(
    plan: LogicalPlan,
    mut f: impl FnMut(LogicalPlan) -> Result<Transformed<LogicalPlan>>,
) -> Result<Transformed<LogicalPlan>> {
    walk(plan, &Scopes::default(), &mut f)
}

type Rewrite<'a> = &'a mut dyn FnMut(LogicalPlan) -> Result<Transformed<LogicalPlan>>;

/// What a node's expressions can read besides the node's inputs.
#[derive(Clone, Default)]
struct Scopes {
    /// The columns of the queries around this one, the nearest last.
    outer: Vec<Arc<DFSchema>>,
    /// The columns to the left in the same `FROM`, the nearest last, which only
    /// a `LATERAL` reads.
    left: Vec<Arc<DFSchema>>,
}

impl Scopes {
    /// The scopes of a subquery that reads `schema` before the ones around it.
    fn inside(&self, schema: Arc<DFSchema>) -> Self {
        let mut outer = self.outer.clone();
        outer.push(schema);
        Self {
            outer,
            left: vec![],
        }
    }

    /// The scopes of a `LATERAL`.
    fn lateral(&self) -> Self {
        let mut outer = self.outer.clone();
        outer.extend(self.left.iter().cloned());
        Self {
            outer,
            left: vec![],
        }
    }

    /// `expr` with the types its outer columns have now.
    fn refresh(&self, expr: Expr) -> Result<Transformed<Expr>> {
        expr.transform(|expr| {
            let Expr::OuterReferenceColumn(field, column) = &expr else {
                return Ok(Transformed::no(expr));
            };
            let now = self
                .outer
                .iter()
                .rev()
                .find_map(|schema| schema.field_from_column(column).ok());
            Ok(match now {
                Some(now) if now != field => {
                    Transformed::yes(Expr::OuterReferenceColumn(Arc::clone(now), column.clone()))
                }
                _ => Transformed::no(expr),
            })
        })
    }
}

fn walk(plan: LogicalPlan, scopes: &Scopes, f: Rewrite) -> Result<Transformed<LogicalPlan>> {
    let inputs = match plan {
        LogicalPlan::Join(join) => sides(join, scopes, f)?,
        // Only a `LATERAL` is an input. The others are in expressions.
        LogicalPlan::Subquery(lateral) => return subquery(lateral, &scopes.lateral(), f),
        plan => plan.map_children(|input| walk(input, scopes, f))?,
    };
    let subqueries = inputs.transform_data(|node| {
        if !has_subqueries(&node)? {
            return Ok(Transformed::no(node));
        }
        let scopes = scopes.inside(Arc::new(input_schema(&node)?));
        node.map_subqueries(|plan| match plan {
            LogicalPlan::Subquery(plan) => subquery(plan, &scopes, f),
            other => internal_err!("a subquery is a subquery, got {}", other.display()),
        })
    })?;
    let own = if scopes.outer.is_empty() {
        subqueries
    } else {
        subqueries.transform_data(|node| node.map_expressions(|e| scopes.refresh(e)))?
    };
    own.transform_data(f)
}

/// `join` with both sides walked, the left one first: a `LATERAL` on the right
/// reads its columns.
fn sides(join: Join, scopes: &Scopes, f: Rewrite) -> Result<Transformed<LogicalPlan>> {
    let left = walk(Arc::unwrap_or_clone(join.left), scopes, f)?;
    let mut beside = scopes.clone();
    beside.left.push(Arc::clone(left.data.schema()));
    let right = walk(Arc::unwrap_or_clone(join.right), &beside, f)?;
    Ok(Transformed::new_transformed(
        LogicalPlan::Join(Join {
            left: Arc::new(left.data),
            right: Arc::new(right.data),
            ..join
        }),
        left.transformed || right.transformed,
    ))
}

fn subquery(subquery: Subquery, scopes: &Scopes, f: Rewrite) -> Result<Transformed<LogicalPlan>> {
    let plan = walk(Arc::unwrap_or_clone(subquery.subquery), scopes, f)?;
    let mut transformed = plan.transformed;
    let outer_ref_columns = subquery
        .outer_ref_columns
        .into_iter()
        .map(|column| {
            let column = scopes.refresh(column)?;
            transformed |= column.transformed;
            Ok(column.data)
        })
        .collect::<Result<_>>()?;
    Transformed::new_transformed(
        LogicalPlan::Subquery(Subquery {
            subquery: Arc::new(plan.data),
            outer_ref_columns,
            spans: subquery.spans,
        }),
        transformed,
    )
    .transform_data(f)
}

/// Whether an expression of `node` has a subquery.
fn has_subqueries(node: &LogicalPlan) -> Result<bool> {
    let mut found = false;
    node.apply_expressions(|expr| {
        found |= expr.exists(|e| {
            Ok(matches!(
                e,
                Expr::Exists(_)
                    | Expr::InSubquery(_)
                    | Expr::ScalarSubquery(_)
                    | Expr::SetComparison(_)
            ))
        })?;
        Ok(if found {
            TreeNodeRecursion::Stop
        } else {
            TreeNodeRecursion::Continue
        })
    })?;
    Ok(found)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use snowmock_core::{Timestamp, Value};
    use snowmock_storage::PartitionStore;

    use crate::Engine;

    const T0: Timestamp = Timestamp::from_micros(1_715_000_000_000_000);

    const T: &str = "with t as (select id, v, m::decimal(6,2) m, k::decimal(10,4) k, f::double f, \
         s, d::date d, ts::timestamp ts from (values \
         (1, 5, 1.5, 2.5, 1, 'a', '2024-01-01', '2024-01-02 00:00:00'), \
         (2, 6, 2, 1.25, 2.5, 'bbb', '2024-01-02', '2024-01-02 12:00:00'), \
         (3, null, null, null, null, null, null, null)) t(id, v, m, k, f, s, d, ts))";

    /// Queries with a column x, and its values.
    type Relations = [(&'static str, &'static [Option<&'static str>])];

    const NUMBERS: &Relations = &[
        (
            "select id x from t union all select m from t",
            &[
                Some("1"),
                Some("2"),
                Some("3"),
                Some("1.5"),
                Some("2"),
                None,
            ],
        ),
        (
            "select k x from t union select id from t",
            &[
                Some("1"),
                Some("2"),
                Some("3"),
                Some("2.5"),
                Some("1.25"),
                None,
            ],
        ),
        ("select id x from t intersect select m from t", &[Some("2")]),
        (
            "select id x from t except select m from t",
            &[Some("1"), Some("3")],
        ),
        (
            "select 1 x union all (select 2 except select 2.5) union all select 7",
            &[Some("1"), Some("2"), Some("7")],
        ),
        (
            "(select 10 x union all select 2) union all select f from t",
            &[Some("10"), Some("2"), Some("1"), Some("2.5"), None],
        ),
        (
            "select f x from t except (select 7 x union select 2.5)",
            &[Some("1"), None],
        ),
        ("select avg(id) x from t", &[Some("2")]),
        (
            "select id x from t where 1 = 0 union all select 2.5",
            &[Some("2.5")],
        ),
    ];

    const TEXTS: &Relations = &[
        (
            "select 'a' x union all select 'ccc' union all select null",
            &[Some("a"), Some("ccc"), None],
        ),
        ("select s x from t except select 'bbb'", &[Some("a"), None]),
        (
            "select 'bbb' x union select s from t",
            &[Some("a"), Some("bbb"), None],
        ),
        ("select s x from t intersect select 'a'", &[Some("a")]),
    ];

    const TIMES: &Relations = &[
        (
            "select d x from t union all select ts from t where id = 2",
            &[
                Some("2024-01-01 00:00:00.000"),
                Some("2024-01-02 00:00:00.000"),
                None,
                Some("2024-01-02 12:00:00.000"),
            ],
        ),
        (
            "select ts x from t intersect select d from t where id < 3",
            &[Some("2024-01-02 00:00:00.000")],
        ),
        (
            "select ts x from t except select d from t",
            &[Some("2024-01-02 12:00:00.000")],
        ),
    ];

    fn text(value: &Value) -> String {
        match value {
            Value::Number { unscaled, scale } => {
                let digits = usize::from(*scale);
                let number = format!("{unscaled:0>width$}", width = digits + 1);
                let (whole, fraction) = number.split_at(number.len() - digits);
                let fraction = fraction.trim_end_matches('0');
                let point = if fraction.is_empty() { "" } else { "." };
                format!("{whole}{point}{fraction}")
            }
            Value::Float(f) => f.to_string(),
            Value::Text(text) => text.clone(),
            Value::Null => "null".to_string(),
            other => format!("{other:?}"),
        }
    }

    /// The rows of `query`, sorted, as text.
    fn rows(engine: &Engine, query: &str) -> Vec<String> {
        let result = engine.query(&format!("{T} {query}"), vec![], T0);
        let result = result.unwrap_or_else(|e| panic!("{query}: {e:?}"));
        let row = |row: &Vec<Value>| row.iter().map(text).collect::<Vec<_>>().join(" ");
        let mut rows: Vec<String> = result.rows.iter().map(row).collect();
        rows.sort_unstable();
        rows
    }

    /// Every kind of subquery, over every pair of `relations`, against the
    /// answers worked out from their values.
    fn check(relations: &Relations, column: &str) {
        let engine = Engine::new(PartitionStore::in_memory());
        for (outer, left) in relations {
            for (inner, right) in relations {
                let matches =
                    |x: Option<&str>| right.iter().filter(|z| x.is_some() && **z == x).count();
                let not_in = |x: Option<&str>| {
                    right.is_empty() || (x.is_some() && !right.contains(&None) && matches(x) == 0)
                };
                let name = |x: Option<&str>| x.unwrap_or("null").to_string();
                let from = format!("from ({outer}) p");
                let on = format!("from ({inner}) z where z.x = p.x");
                let test = |condition: &str, keep: &dyn Fn(Option<&str>) -> bool| {
                    let mut kept: Vec<_> = left
                        .iter()
                        .copied()
                        .filter(|x| keep(*x))
                        .map(name)
                        .collect();
                    kept.sort_unstable();
                    let query = format!("select {column} {from} {condition}");
                    assert_eq!(rows(&engine, &query), kept, "{query}");
                };
                test(&format!("where exists (select 1 {on})"), &|x| {
                    matches(x) > 0
                });
                test(&format!("where not exists (select 1 {on})"), &|x| {
                    matches(x) == 0
                });
                test(&format!("where p.x in (select x from ({inner}))"), &|x| {
                    matches(x) > 0
                });
                test(
                    &format!("where p.x not in (select x from ({inner}))"),
                    &not_in,
                );
                test(&format!("where (select count(*) {on}) = 1"), &|x| {
                    matches(x) == 1
                });
                test(&format!("where (select max(z.x) {on}) = p.x"), &|x| {
                    matches(x) > 0
                });
                let mut joined: Vec<_> = left
                    .iter()
                    .flat_map(|x| vec![name(*x); matches(*x)])
                    .collect();
                joined.sort_unstable();
                let query = format!("select {column} {from} join ({inner}) z on z.x = p.x");
                assert_eq!(rows(&engine, &query), joined, "{query}");
                let mut counts: Vec<_> = left
                    .iter()
                    .map(|x| format!("{} {}", name(*x), matches(*x)))
                    .collect();
                counts.sort_unstable();
                let query = format!("select {column}, (select count(*) {on}) {from}");
                assert_eq!(rows(&engine, &query), counts, "{query}");
            }
        }
    }

    #[test]
    fn subqueries_compare_numbers_of_any_type_above_set_operations() {
        check(NUMBERS, "p.x");
    }

    #[test]
    fn subqueries_compare_texts_of_any_length_above_set_operations() {
        check(TEXTS, "p.x");
    }

    #[test]
    fn subqueries_compare_dates_and_timestamps_above_set_operations() {
        check(TIMES, "p.x::varchar");
    }

    /// The statements of #324.
    #[test]
    fn exists_compares_a_union_of_literals() {
        let engine = Engine::new(PartitionStore::in_memory());
        let union = "from (select 1 x union all select 2) p";
        let exists = "exists (select 1 from (select 1 x) z where z.x = p.x)";
        assert_eq!(
            rows(&engine, &format!("select p.x {union} where {exists}")),
            ["1"]
        );
        assert_eq!(
            rows(&engine, &format!("select p.x {union} where not {exists}")),
            ["2"]
        );
    }

    /// A `LATERAL` reads the `FROM` to its left before the queries around it,
    /// and a subquery the nearest query that has the column.
    #[test]
    fn a_reference_has_the_type_of_the_nearest_column() {
        let engine = Engine::new(PartitionStore::in_memory());
        let p = "(select 1 x union all select 2.5) p";
        for (query, expected) in [
            (
                format!(
                    "select p.x, n.c from {p}, lateral (select count(*) c from t where t.k = p.x) n"
                ),
                &["1 0", "2.5 1"][..],
            ),
            (
                format!(
                    "select p.x from {p} where exists (select 1 from (select id x from t \
                     except select 3.5) p where p.x = 1 and exists (select 1 from t where t.m = p.x + 0.5))"
                ),
                &["1", "2.5"],
            ),
        ] {
            assert_eq!(rows(&engine, &query), expected, "{query}");
        }
    }
}
