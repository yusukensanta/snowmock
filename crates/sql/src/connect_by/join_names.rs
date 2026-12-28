//! What Snowflake does with a column's name over a join (#661, recorded
//! 2026-12-28): the hierarchy reads its columns by name from the result.
//!
//! - `CONNECT BY` reads a name that several tables have and no column of the
//!   result has: `002028`.
//! - `START WITH`, the child's side of `CONNECT BY`, a `WHERE` after the walk or
//!   `SYS_CONNECT_BY_PATH` read `a.x` where the result's `x` is something else:
//!   `002025`.
//! - `PRIOR a.x` where the result's `x` is `b.x` reads `b.x`. Where it is an
//!   expression, Snowflake reads that, which isn't done here.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;

use snowmock_core::SfResult;
use sqlparser::ast::{Expr, Function, Ident, Query, Visitor};

use super::is_path;
use super::join::{Joined, column_of};
use crate::connect_by::{canonical, quoted, unsupported};

/// A column that an expression reads.
pub(super) struct Read {
    table: usize,
    column: String,
    written: Ident,
    /// Whether it is under `PRIOR`.
    prior: bool,
}

struct Reads<'a> {
    tables: &'a [Joined],
    found: Vec<Read>,
    queries: usize,
    prior: usize,
    root: usize,
}

fn is_root(expr: &Expr) -> bool {
    matches!(expr, Expr::Prefixed { prefix, .. }
        if prefix.value.eq_ignore_ascii_case("CONNECT_BY_ROOT"))
}

impl Visitor for Reads<'_> {
    type Break = ();

    fn pre_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
        self.queries += 1;
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
        self.queries -= 1;
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        self.prior += usize::from(matches!(expr, Expr::Prior(_)));
        self.root += usize::from(is_root(expr));
        // `CONNECT_BY_ROOT` reads its own column.
        if let Expr::CompoundIdentifier(_) = expr
            && self.queries == 0
            && self.root == 0
            && let Some((table, written)) = column_of(expr, self.tables)
        {
            self.found.push(Read {
                table,
                column: canonical(&written),
                written,
                prior: self.prior > 0,
            });
        }
        ControlFlow::Continue(())
    }

    fn post_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        self.prior -= usize::from(matches!(expr, Expr::Prior(_)));
        self.root -= usize::from(is_root(expr));
        ControlFlow::Continue(())
    }
}

/// The columns that `expr` reads, in the order of the text.
pub(super) fn reads(expr: &Expr, tables: &[Joined]) -> Vec<Read> {
    let mut reads = Reads {
        tables,
        found: Vec::new(),
        queries: 0,
        prior: 0,
        root: 0,
    };
    let _ = crate::walk::Visit::visit(expr, &mut reads);
    reads.found
}

/// The columns that the arguments of the paths in `expr` read.
pub(super) fn path_reads(expr: &Expr, tables: &[Joined]) -> Vec<Read> {
    let mut found = Vec::new();
    let mut expr = expr.clone();
    let _ = crate::walk::visit_expressions_mut(&mut expr, |e| {
        if let Expr::Function(function @ Function { .. }) = e
            && is_path(function)
        {
            found.extend(reads(e, tables));
        }
        ControlFlow::<()>::Continue(())
    });
    found
}

/// A column of the result: its name, and the table's column that it is, if it
/// is one.
pub(super) type Output = (String, Option<(usize, String)>);

/// What [`check`] has the source and the condition do.
pub(super) struct Names {
    /// The names that several tables mustn't have, which the engine finds.
    pub(super) bare: Vec<Ident>,
    /// The table's column that `PRIOR` reads in another's place.
    priors: BTreeMap<(usize, String), usize>,
}

impl Names {
    /// Writes the column that each `PRIOR` of `expr` reads.
    pub(super) fn read_priors(&self, expr: &mut Expr, tables: &[Joined]) {
        let _ = crate::walk::visit_expressions_mut(expr, |e| {
            if let Expr::Prior(inner) = e {
                let _ = crate::walk::visit_expressions_mut(&mut **inner, |e| {
                    let read = column_of(e, tables);
                    if let Some((table, written)) = read
                        && let Expr::CompoundIdentifier(_) = e
                        && let column = canonical(&written)
                        && let Some(&of) = self.priors.get(&(table, column.clone()))
                    {
                        *e = Expr::CompoundIdentifier(vec![
                            quoted(tables[of].name()),
                            quoted(&column),
                        ]);
                    }
                    ControlFlow::<()>::Continue(())
                });
            }
            ControlFlow::<()>::Continue(())
        });
    }
}

/// Fails as Snowflake does for the names that the hierarchy reads.
/// `start`, `linked` and `after` are what `START WITH`, `CONNECT BY` and the
/// `WHERE` after the walk read, and `paths` what the paths read.
pub(super) fn check(
    outputs: &[Output],
    start: &[Read],
    linked: &[Read],
    after: &[Read],
    paths: &[Read],
) -> SfResult<Names> {
    let listed = |read: &Read| outputs.iter().any(|(name, _)| *name == read.column);
    // A column of the result has the name; an expression with it doesn't count
    // (recorded 2026-12-28), but to `PRIOR`.
    let listed_column = |read: &Read| {
        outputs
            .iter()
            .any(|(name, of)| *name == read.column && of.is_some())
    };
    let exact = |read: &Read| {
        outputs.iter().any(|(name, of)| {
            *name == read.column
                && (of.as_ref())
                    .is_some_and(|(at, column)| *at == read.table && *column == read.column)
        })
    };
    let other = |read: &Read| listed_column(read) && !exact(read);

    let child = linked.iter().filter(|read| !read.prior);
    let by_name = start.iter().chain(after).chain(paths);
    let mut tables = BTreeSet::new();
    for read in by_name.clone() {
        tables.insert((&read.column, read.table));
    }
    let twice = |read: &&Read| {
        !listed_column(read)
            && tables
                .iter()
                .filter(|(column, _)| **column == read.column)
                .count()
                > 1
    };
    if let Some(read) = (by_name.chain(child.clone()))
        .find(|read| other(read))
        .or_else(|| start.iter().chain(after).chain(paths).find(twice))
    {
        return Err(crate::ddl::duplicate_column(&read.column));
    }

    let mut priors = BTreeMap::new();
    for read in linked
        .iter()
        .filter(|read| read.prior && listed(read) && !exact(read))
    {
        let of = outputs.iter().find_map(|(name, of)| match of {
            Some((table, column)) if *name == read.column && *column == read.column => Some(*table),
            _ => None,
        });
        let of = of.ok_or_else(|| {
            unsupported("over a join with PRIOR of a column whose name the result gives another")
        })?;
        priors.insert((read.table, read.column.clone()), of);
    }

    // Snowflake names the child's column first.
    let mut seen = BTreeSet::new();
    let bare = child
        .chain(linked.iter().filter(|read| read.prior))
        .filter(|read| !listed_column(read) && seen.insert(read.column.clone()))
        .map(|read| read.written.clone())
        .collect();
    Ok(Names { bare, priors })
}
