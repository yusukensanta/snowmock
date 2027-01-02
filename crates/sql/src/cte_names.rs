//! Which `WITH` query or table a name means, as Snowflake has it (#360, #391).
//!
//! Of the `WITH` queries of one name that can be read at a place, Snowflake takes
//! the **first**: the one furthest out, not the nearest. A `WITH` query can be read
//! by those after it and by the query of its `WITH`, so elsewhere its name is that
//! of a table.
//!
//! The rest of snowmock and the engine take the nearest `WITH` query and have one
//! namespace for all of them. So [`settle`] gives a `WITH` query a name of its own
//! where the two would differ. After that a name means one thing in the whole query.

use std::collections::BTreeSet;
use std::ops::ControlFlow;

use crate::walk::{Visit, VisitMut};
use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{
    Ident, ObjectName, ObjectNamePart, Query, SetExpr, SetOperator, SetQuantifier, Statement,
    TableAlias, TableFactor, VisitorMut, With,
};

use crate::query::{canon_ident, is_by_name, refers_to};

/// Fails for a `WITH` query that reads its own name, when that isn't the table of
/// a recursion: `WITH a AS (SELECT * FROM a)`.
///
/// # Errors
/// `001100`, as Snowflake has it.
pub(crate) fn check(statement: &Statement) -> SfResult<()> {
    let mut queries = Vec::new();
    let _ = statement.visit(&mut Outermost::new(&mut queries));
    for mut query in queries {
        let mut walk = Walk::default();
        let _ = VisitMut::visit(&mut query, &mut walk);
        match walk.invalid {
            Some(Invalid::Recursion(name)) => {
                return Err(SfError::new(
                    "001100",
                    "42601",
                    format!("SQL compilation error:\n'{name}' is an invalid Recursive CTE"),
                ));
            }
            Some(Invalid::Distinct) => {
                return Err(SfError::not_supported("UNION in a recursive CTE"));
            }
            Some(Invalid::SameName(name)) => {
                return Err(SfError::not_supported(format!(
                    "a table named like the recursive CTE {name} in its recursive part"
                )));
            }
            None => {}
        }
    }
    Ok(())
}

/// The queries of a statement that aren't in another query.
struct Outermost<'a> {
    queries: &'a mut Vec<Query>,
    depth: usize,
}

impl<'a> Outermost<'a> {
    fn new(queries: &'a mut Vec<Query>) -> Self {
        Self { queries, depth: 0 }
    }
}

impl sqlparser::ast::Visitor for Outermost<'_> {
    type Break = ();

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        if self.depth == 0 {
            self.queries.push(query.clone());
        }
        self.depth += 1;
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
        self.depth -= 1;
        ControlFlow::Continue(())
    }
}

/// Renames the `WITH` queries of `query` whose name means something else
/// elsewhere in it, and writes `RECURSIVE` where a query reads itself without it,
/// which Snowflake allows.
pub(crate) fn settle(query: &mut Query) {
    let mut has_with = HasWith(false);
    let _ = Visit::visit(query, &mut has_with);
    if !has_with.0 {
        return;
    }
    let mut first = Walk::default();
    let _ = VisitMut::visit(query, &mut first);
    let mut second = Walk {
        tables: first.unbound.into_iter().collect(),
        recursive: first.recursive,
        rename: true,
        ..Walk::default()
    };
    let _ = VisitMut::visit(query, &mut second);
}

/// Takes off the column list after each reference to a `WITH` query, which
/// Snowflake ignores (recorded 2026-12-27), so that no later pass reads it. After
/// the columns are named: their text is found by comparing with the query as it
/// was parsed, lists and all.
pub(crate) fn drop_lists(query: &mut Query) {
    let mut has_with = HasWith(false);
    let _ = Visit::visit(query, &mut has_with);
    if has_with.0 {
        let mut walk = Walk {
            drop_lists: true,
            ..Walk::default()
        };
        let _ = VisitMut::visit(query, &mut walk);
    }
}

/// Puts in parentheses the body of a `WITH` query beside a recursive one that is
/// a `UNION` with clauses of its own and doesn't read itself. The engine plans
/// each `UNION` under `WITH RECURSIVE` from its two sides alone, and so loses its
/// `ORDER BY`, `LIMIT` and `WITH` (#1159).
pub(crate) fn keep_clauses(with: &mut With) {
    if !with.recursive {
        return;
    }
    for cte in &mut with.cte_tables {
        let query = &mut cte.query;
        let loses = query.with.is_some()
            || query.order_by.is_some()
            || query.limit_clause.is_some()
            || query.fetch.is_some();
        let union = matches!(
            *query.body,
            SetExpr::SetOperation {
                op: SetOperator::Union,
                ..
            }
        );
        // A recursion keeps them off: Snowflake ignores its `ORDER BY` and
        // `LIMIT` too (recorded 2026-12-28).
        if loses && union && !refers_to(query, &cte.alias.name) {
            let inner = query.clone();
            query.with = None;
            query.order_by = None;
            query.limit_clause = None;
            query.fetch = None;
            *query.body = SetExpr::Query(inner);
        }
    }
}

struct HasWith(bool);

impl sqlparser::ast::Visitor for HasWith {
    type Break = ();

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        self.0 |= query.with.is_some();
        ControlFlow::Continue(())
    }
}

/// Starts what [`settle`] adds to a name; a number follows.
pub(crate) const MARK: &str = "\u{1f}w";

/// One pass over a query. The first finds the names that are read as tables and
/// the recursive `WITH` queries; the second renames.
#[derive(Default)]
struct Walk {
    /// The `WITH` queries that can be read here, with their new names. No two
    /// have the same name, as the first of a name counts.
    visible: Vec<(String, Option<String>)>,
    /// The `WITH` of each query around here, taken out of it while the visitor
    /// is inside, and how many names were visible before it.
    held: Vec<(Option<With>, usize)>,
    /// The names read that no `WITH` query has.
    unbound: Vec<String>,
    /// Whether each `WITH` query is recursive, in the order they are left.
    recursive: Vec<bool>,
    /// How many `WITH` queries were left.
    left: usize,
    /// The names that are read as tables somewhere.
    tables: BTreeSet<String>,
    rename: bool,
    /// Whether the column lists after references are taken off.
    drop_lists: bool,
    /// The new names given so far.
    renamed: usize,
    /// Why the first `WITH` query that can't be run can't.
    invalid: Option<Invalid>,
    /// Whether `RECURSIVE` is written for the `WITH` around here.
    declared: bool,
}

fn canonical(ident: &Ident) -> String {
    let mut ident = ident.clone();
    canon_ident(&mut ident);
    ident.value
}

/// The first part of a chain of set operations, when `body` is one that can be a
/// recursion.
fn anchor(body: &SetExpr) -> Option<&SetExpr> {
    match body {
        SetExpr::Query(query) if query.with.is_none() => anchor(&query.body),
        SetExpr::SetOperation {
            op: SetOperator::Union,
            set_quantifier,
            left,
            ..
        } if !is_by_name(*set_quantifier) => Some(match anchor(left) {
            Some(first) => first,
            None => left,
        }),
        _ => None,
    }
}

impl Walk {
    fn with_query(&mut self, cte: &mut sqlparser::ast::Cte) -> bool {
        // The queries inside have their own.
        let declared = self.declared;
        let name = canonical(&cte.alias.name);
        let shadowed = self.visible.iter().any(|(seen, _)| *seen == name);
        // Where this one is noted, before those inside it.
        let slot = self.left;
        self.left += 1;
        // The second pass knows from the first whether the query reads itself.
        let recursion = self.rename && self.recursive.get(slot) == Some(&true);
        let new = (self.rename && (shadowed || self.tables.contains(&name))).then(|| {
            self.renamed += 1;
            // Messages show the name as written ([`crate::without_hidden`]).
            format!("{name}{MARK}{}", self.renamed)
        });
        let outer = self.visible.len();
        // To drop the list after a recursion's reference to itself (#1084), its
        // name is seen inside it.
        let own = recursion || (self.drop_lists && anchor(&cte.query.body).is_some());
        if own && !shadowed {
            self.visible.push((name.clone(), new.clone()));
        }
        if !self.rename {
            self.recursive.push(false);
        }
        let before = self.unbound.len();
        let _ = VisitMut::visit(&mut *cte.query, self);
        self.visible.truncate(outer);
        let reads_itself = !shadowed && self.unbound[before..].contains(&name);
        let recursion = recursion || (reads_itself && anchor(&cte.query.body).is_some());
        if reads_itself {
            let in_anchor =
                anchor(&cte.query.body).is_some_and(|first| refers_to_body(first, &name));
            if !recursion || in_anchor {
                self.invalid
                    .get_or_insert_with(|| Invalid::Recursion(name.clone()));
            } else {
                if !declared && !all_rows(&cte.query.body) {
                    self.invalid.get_or_insert(Invalid::Distinct);
                }
                // They are the query's own rows, not a table's.
                let mut at = 0;
                self.unbound.retain(|read| {
                    at += 1;
                    at <= before || *read != name
                });
            }
        }
        if recursion && !shadowed && reads_table(&cte.query.body, &name) {
            self.invalid
                .get_or_insert_with(|| Invalid::SameName(name.clone()));
        }
        if let Some(noted) = self.recursive.get_mut(slot) {
            *noted = recursion;
        }
        if !shadowed {
            self.visible.push((name, new.clone()));
        }
        if let Some(new) = new {
            cte.alias.name = Ident::with_quote('"', new);
        }
        recursion
    }
}

/// Why a statement can't run.
enum Invalid {
    /// The `WITH` query of this name reads itself and is no recursion.
    Recursion(String),
    /// A recursion with `UNION` and without `RECURSIVE`.
    Distinct,
    /// The recursive part of the `WITH` query of this name reads, without an
    /// alias, a table of that name: `db.s.r` beside `r`. The engine takes its
    /// columns for those of the query and returns other rows. Snowflake refuses
    /// it too, as a second reference of the query to itself (recorded
    /// 2026-12-26).
    SameName(String),
}

/// Whether the set operation `body` keeps all rows.
fn all_rows(body: &SetExpr) -> bool {
    match body {
        SetExpr::Query(query) => all_rows(&query.body),
        SetExpr::SetOperation { set_quantifier, .. } => *set_quantifier == SetQuantifier::All,
        _ => false,
    }
}

/// Whether a part of `body` after the first reads, without an alias, a table
/// whose name ends in `name`.
fn reads_table(body: &SetExpr, name: &str) -> bool {
    match body {
        SetExpr::Query(query) => reads_table(&query.body, name),
        SetExpr::SetOperation { right, .. } => {
            Visit::visit(&**right, &mut SameName(name)).is_break()
        }
        _ => false,
    }
}

struct SameName<'a>(&'a str);

impl sqlparser::ast::Visitor for SameName<'_> {
    type Break = ();

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
        if let TableFactor::Table {
            name,
            alias: None,
            args: None,
            ..
        } = factor
            && let [_, .., ObjectNamePart::Identifier(last)] = name.0.as_slice()
            && canonical(last) == self.0
        {
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    }
}

fn refers_to_body(body: &SetExpr, name: &str) -> bool {
    crate::walk::visit_relations(body, |relation| match relation.0.as_slice() {
        [ObjectNamePart::Identifier(id)] if canonical(id) == name => ControlFlow::Break(()),
        _ => ControlFlow::Continue(()),
    })
    .is_break()
}

impl VisitorMut for Walk {
    type Break = ();

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        let mut with = query.with.take();
        let outer = self.visible.len();
        if let Some(with) = &mut with {
            let mut recursive = false;
            for cte in &mut with.cte_tables {
                self.declared = with.recursive;
                recursive |= self.with_query(cte);
            }
            with.recursive |= self.rename && recursive;
        }
        self.held.push((with, outer));
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        if let Some((with, outer)) = self.held.pop() {
            query.with = with;
            self.visible.truncate(outer);
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &mut TableFactor) -> ControlFlow<()> {
        let TableFactor::Table {
            name,
            alias,
            args: None,
            ..
        } = factor
        else {
            return ControlFlow::Continue(());
        };
        let [ObjectNamePart::Identifier(id)] = name.0.as_slice() else {
            return ControlFlow::Continue(());
        };
        // `DUAL` is no `WITH` query's name, whatever one is called (`dual.rs`).
        if crate::dual::is_dual(name) {
            return ControlFlow::Continue(());
        }
        let read = canonical(id);
        let found = self.visible.iter().find(|(seen, _)| *seen == read);
        if self.drop_lists
            && found.is_some()
            && let Some(alias) = alias
        {
            alias.columns.clear();
        }
        match found {
            None => self.unbound.push(read),
            Some((_, Some(new))) => {
                if alias.is_none() {
                    *alias = Some(TableAlias {
                        explicit: true,
                        name: Ident::with_quote('"', read),
                        columns: Vec::new(),
                        at: None,
                    });
                }
                *name = ObjectName::from(vec![Ident::with_quote('"', new.clone())]);
            }
            Some((_, None)) => {}
        }
        ControlFlow::Continue(())
    }
}
