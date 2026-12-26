//! Which columns of a query are a table's columns as they are.
//!
//! A view's column is `NOT NULL` only when it hands on a `NOT NULL` column of
//! a table: a constant, a `COUNT(*)` or any other computed value is nullable
//! there, although a query's result reports it as `NOT NULL` (recorded
//! 2026-12-26).

use datafusion::logical_expr::{Distinct, Expr, LogicalPlan};

/// Whether output column `i` of `plan` is a column of a table, unchanged.
/// Says no where that isn't clear.
pub(crate) fn is_table_column(plan: &LogicalPlan, i: usize) -> bool {
    // The plan can be deep, so there is no recursion.
    let (mut plan, mut i) = (plan, i);
    loop {
        plan = match plan {
            LogicalPlan::TableScan(_) => return true,
            LogicalPlan::Projection(p) => match p.expr.get(i).and_then(|e| source(e, &p.input)) {
                Some(at) => {
                    i = at;
                    &p.input
                }
                None => return false,
            },
            LogicalPlan::Aggregate(a) => {
                match a.group_expr.get(i).and_then(|e| source(e, &a.input)) {
                    Some(at) => {
                        i = at;
                        &a.input
                    }
                    None => return false,
                }
            }
            // The window functions come after the columns of the input.
            LogicalPlan::Window(w) if i < w.input.schema().fields().len() => &w.input,
            LogicalPlan::Join(join) => {
                let left = join.left.schema().fields().len();
                let both = left + join.right.schema().fields().len();
                if join.schema.fields().len() != both {
                    return false;
                }
                if i < left {
                    &join.left
                } else {
                    i -= left;
                    &join.right
                }
            }
            // `FLATTEN`: a column that isn't taken apart is the input's.
            LogicalPlan::Unnest(u) => {
                let Some(&at) = u.dependency_indices.get(i) else {
                    return false;
                };
                let taken_apart = u.struct_type_columns.contains(&at)
                    || u.list_type_columns.iter().any(|(list, _)| *list == at);
                if taken_apart {
                    return false;
                }
                i = at;
                &u.input
            }
            LogicalPlan::SubqueryAlias(s) => &s.input,
            LogicalPlan::Filter(f) => &f.input,
            LogicalPlan::Sort(s) => &s.input,
            LogicalPlan::Limit(l) => &l.input,
            LogicalPlan::Distinct(Distinct::All(input)) => input,
            _ => return false,
        };
    }
}

/// The column of `input` that `expr` is, under any number of names.
fn source(expr: &Expr, input: &LogicalPlan) -> Option<usize> {
    let mut expr = expr;
    while let Expr::Alias(alias) = expr {
        expr = &alias.expr;
    }
    let Expr::Column(column) = expr else {
        return None;
    };
    input.schema().maybe_index_of_column(column)
}
