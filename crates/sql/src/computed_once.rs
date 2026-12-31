//! `WITH` queries whose values differ each time they are computed (#634).
//!
//! Snowflake computes a `WITH` query once, so every place that reads it has the
//! same values. The engine plans its query in each place. With `RANDOM()`,
//! `UUID_STRING()`, `UUIDV7()` or a sequence in it, those places would have other values, so
//! such a query is marked with [`ONCE`], and `snowmock-exec` has the engine
//! compute it once (#895). A recursion that reads it at each step is refused.
//!
//! The rows of a `CONNECT BY` with `SEQn` or a seeded `RANDOM` are computed
//! once too: each step would count them anew (#1553).

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::ops::ControlFlow;

use crate::walk::{Visit, VisitMut, visit_relations};
use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{
    Expr, FunctionArguments, Ident, ObjectName, ObjectNamePart, Query, SetExpr, Statement,
    TableFactor, Visitor, VisitorMut,
};
use sqlparser::dialect::SnowflakeDialect;
use sqlparser::parser::Parser;

use crate::connect_by::SOURCE;
use crate::ctes::Ctes;
use crate::query::canon_ident;
use crate::sequence::NEXTVAL_FUNCTION;

/// The condition that marks a `WITH` query to be computed once: its query is written
/// as `SELECT * FROM (query) AS … WHERE ONCE()`.
pub const ONCE: &str = "snowmock_once";

/// Marks the `WITH` queries of `query`, whose sequences are calls already, that
/// have such a value and are read more than once, and the rows of a hierarchy
/// that count.
///
/// # Errors
/// Not supported: a recursion that would compute one at each step.
pub(crate) fn mark(query: &mut Query) -> SfResult<()> {
    if counts_in_hierarchy(query) {
        // The engine drops a `WITH` query that nothing reads, and then misses
        // the mark it was to find.
        let mut sources = Sources(read_names(query));
        let _ = VisitMut::visit(query, &mut sources);
    }
    if !has_new_values(query) {
        return Ok(());
    }
    let mut reads = Reads {
        ctes: Ctes::new(),
        next: Cell::new(0),
        known: Vec::new(),
        open: Vec::new(),
        once: HashSet::new(),
        bodies: HashMap::new(),
        twice: HashSet::new(),
    };
    let refused = || {
        SfError::not_supported(
            "a WITH query with RANDOM, UUID_STRING, SAMPLE or a sequence that a recursion reads",
        )
    };
    if Visit::visit(query, &mut reads).is_break() {
        return Err(refused());
    }
    // A recursive query has no body here: marking it would end the recursion.
    let bodies = reads.twice.iter().map(|n| reads.bodies.get(n).copied());
    let mut marks = Mark(bodies.collect::<Option<_>>().ok_or_else(refused)?);
    if !marks.0.is_empty() {
        let _ = VisitMut::visit(query, &mut marks);
    }
    Ok(())
}

/// Marks the rows of each hierarchy, and those of the subqueries of its
/// condition, which the recursion reads at each step.
struct Sources(HashSet<String>);

impl VisitorMut for Sources {
    type Break = ();

    fn post_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        for cte in query.with.iter_mut().flat_map(|with| &mut with.cte_tables) {
            let name = canonical(&cte.alias.name);
            if name.starts_with(SOURCE) && self.0.contains(&name) {
                wrap(&mut cte.query);
            }
        }
        ControlFlow::Continue(())
    }
}

/// The names that `query` reads, and those that the `WITH` queries of these
/// names read, and so on.
fn read_names(query: &Query) -> HashSet<String> {
    /// The names that `query` reads outside the `WITH` queries in it.
    fn direct(query: &Query) -> Vec<String> {
        struct Without;
        impl VisitorMut for Without {
            type Break = ();
            fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
                query.with = None;
                ControlFlow::Continue(())
            }
        }
        let mut query = query.clone();
        let _ = VisitMut::visit(&mut query, &mut Without);
        let mut names = Vec::new();
        let _ = visit_relations(&query, |relation| {
            if let [ObjectNamePart::Identifier(id)] = relation.0.as_slice() {
                names.push(canonical(id));
            }
            ControlFlow::<()>::Continue(())
        });
        names
    }
    let mut queries = Queries::default();
    let _ = Visit::visit(query, &mut queries);
    let mut read = HashSet::new();
    let mut next = direct(query);
    while let Some(name) = next.pop() {
        if read.insert(name.clone()) {
            let named = queries.0.iter().filter(|(of, _)| *of == name);
            next.extend(named.flat_map(|(_, query)| direct(query)));
        }
    }
    read
}

/// Marks the queries at these places.
struct Mark(HashSet<*const Query>);

impl VisitorMut for Mark {
    type Break = ();

    fn post_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        if self.0.contains(&std::ptr::from_ref(query)) {
            wrap(query);
        }
        ControlFlow::Continue(())
    }
}

/// Writes `query` as [`ONCE`] says.
fn wrap(query: &mut Query) {
    let text = format!("SELECT * FROM (SELECT 1) AS \"{ONCE}\" WHERE {ONCE}()");
    let Ok(mut statements) = Parser::parse_sql(&SnowflakeDialect {}, &text) else {
        return;
    };
    let Some(Statement::Query(mut outer)) = statements.pop() else {
        return;
    };
    if let SetExpr::Select(select) = outer.body.as_mut()
        && let Some(from) = select.from.first_mut()
        && let TableFactor::Derived { subquery, .. } = &mut from.relation
    {
        std::mem::swap(subquery.as_mut(), query);
        *query = *outer;
    }
}

/// Whether the rows that a `CONNECT BY` reads have a value that counts the rows
/// computed so far: `SEQn` or a seeded `RANDOM`. They would go on counting at
/// each step of the recursion, which reads the rows again, so the values would
/// differ from level to level. A plain `WITH` query that is read twice has them
/// the same.
fn counts_in_hierarchy(query: &Query) -> bool {
    let mut queries = Queries::default();
    let _ = Visit::visit(query, &mut queries);
    // The source, the subqueries of the condition and the `WITH` queries that
    // they read, by name.
    let mut names: Vec<String> = (queries.0.iter())
        .filter(|(of, _)| of.starts_with(SOURCE))
        .map(|(of, _)| of.clone())
        .collect();
    let mut next = 0;
    while let Some(name) = names.get(next).cloned() {
        next += 1;
        for body in queries
            .0
            .iter()
            .filter(|(of, _)| *of == name)
            .map(|(_, q)| q)
        {
            if has_counting(body) {
                return true;
            }
            let _ = visit_relations(body, |relation| {
                if let [ObjectNamePart::Identifier(id)] = relation.0.as_slice() {
                    let read = canonical(id);
                    if !names.contains(&read) {
                        names.push(read);
                    }
                }
                ControlFlow::<()>::Continue(())
            });
        }
    }
    false
}

/// Every `WITH` query of a statement, by name.
#[derive(Default)]
struct Queries(Vec<(String, Query)>);

impl Visitor for Queries {
    type Break = ();

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        for cte in query.with.iter().flat_map(|with| &with.cte_tables) {
            self.0
                .push((canonical(&cte.alias.name), (*cte.query).clone()));
        }
        ControlFlow::Continue(())
    }
}

/// Whether `tree` has `SEQn` or `RANDOM` with a seed.
fn has_counting(tree: &impl Visit) -> bool {
    struct Counting;
    impl Visitor for Counting {
        type Break = ();
        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            let Expr::Function(function) = expr else {
                return ControlFlow::Continue(());
            };
            let name = function.name.0.last().and_then(ObjectNamePart::as_ident);
            let seeded = matches!(
                &function.args,
                FunctionArguments::List(list) if !list.args.is_empty()
            );
            let counts = match name.map(canonical).as_deref() {
                Some("SEQ1" | "SEQ2" | "SEQ4" | "SEQ8") => true,
                Some("RANDOM" | "RAND") => seeded,
                _ => false,
            };
            if counts {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        }
    }
    tree.visit(&mut Counting).is_break()
}

/// What is known about a `WITH` query.
#[derive(Default)]
struct Known {
    /// Its values differ each time, or it reads a query whose values do.
    changes: bool,
    reads: usize,
}

struct Reads {
    /// The number of each `WITH` query that can be read here.
    ctes: Ctes<usize>,
    next: Cell<usize>,
    known: Vec<Known>,
    /// The `WITH` queries around the current place, and whether each is recursive.
    open: Vec<(usize, bool)>,
    /// The names in the anchors of the recursions, which are read once.
    once: HashSet<*const ObjectName>,
    /// The query of each `WITH` query that isn't recursive.
    bodies: HashMap<usize, *const Query>,
    /// Those with new values that are read twice.
    twice: HashSet<usize>,
}

fn canonical(id: &Ident) -> String {
    let mut id = id.clone();
    canon_ident(&mut id);
    id.value
}

/// The first part of a chain of set operations.
fn anchor(body: &SetExpr) -> Option<&SetExpr> {
    match body {
        SetExpr::SetOperation { left, .. } => Some(anchor(left).unwrap_or(left)),
        _ => None,
    }
}

/// Whether `tree`, whose sequences are calls already, has other values each
/// time the engine computes it. A seeded `RANDOM` and a `UUID_STRING` of a
/// name don't.
fn has_new_values(tree: &impl Visit) -> bool {
    struct New;
    impl Visitor for New {
        type Break = ();
        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            let Expr::Function(function) = expr else {
                return ControlFlow::Continue(());
            };
            let name = function.name.0.last().and_then(ObjectNamePart::as_ident);
            let bare = matches!(
                &function.args,
                FunctionArguments::List(list) if list.args.is_empty()
            );
            let new = match name.map(canonical).as_deref() {
                Some("RANDOM" | "RAND" | "UUID" | "UUIDV7" | "UUID_STRING") => bare,
                // `SEQn` counts the rows of its place, so it gives the same again.
                Some(other) => other.eq_ignore_ascii_case(NEXTVAL_FUNCTION),
                None => false,
            };
            if new {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        }
    }
    tree.visit(&mut New).is_break()
}

impl Reads {
    /// Whether the set operation `body` of the `WITH` query `number` reads itself.
    fn reads_itself(&self, body: &SetExpr, number: usize) -> bool {
        matches!(body, SetExpr::SetOperation { .. })
            && visit_relations(body, |relation| match relation.0.as_slice() {
                [ObjectNamePart::Identifier(id)]
                    if self.ctes.get(&canonical(id)) == Some(&number) =>
                {
                    ControlFlow::Break(())
                }
                _ => ControlFlow::Continue(()),
            })
            .is_break()
    }
}

impl Visitor for Reads {
    type Break = ();

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        // Its own, if it is that of a `WITH` query.
        let own = self.ctes.defined(query).copied();
        self.ctes.enter(query, |_| {
            let number = self.next.get();
            self.next.set(number + 1);
            number
        });
        if let Some(number) = own {
            // A plain `UNION` is computed once; a recursion's steps again.
            let recursive = self.reads_itself(&query.body, number);
            if recursive && let Some(anchor) = anchor(&query.body) {
                let _ = visit_relations(anchor, |relation| {
                    self.once.insert(std::ptr::from_ref(relation));
                    ControlFlow::<()>::Continue(())
                });
            }
            self.open.push((number, recursive));
            if !recursive {
                self.bodies.insert(number, std::ptr::from_ref(query));
            }
        }
        self.known.resize_with(self.next.get(), Known::default);
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        let Some(number) = self.ctes.leave(query).map(|cte| cte.known) else {
            return ControlFlow::Continue(());
        };
        self.open.pop();
        if has_new_values(query) {
            self.known[number].changes = true;
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_relation(&mut self, relation: &ObjectName) -> ControlFlow<()> {
        let [ObjectNamePart::Identifier(id)] = relation.0.as_slice() else {
            return ControlFlow::Continue(());
        };
        let Some(&number) = self.ctes.get(&canonical(id)) else {
            return ControlFlow::Continue(());
        };
        // A recursion reading its own rows.
        if self.open.iter().any(|&(open, _)| open == number) || !self.known[number].changes {
            return ControlFlow::Continue(());
        }
        // Each step of a recursion computes what it reads again.
        let step = !self.once.contains(&std::ptr::from_ref(relation))
            && self.open.iter().any(|&(_, recursive)| recursive);
        if let Some(&(reader, _)) = self.open.last() {
            self.known[reader].changes = true;
        }
        // Each step of the recursion would have to give the same rows again, and a
        // step is planned on its own.
        if step {
            return ControlFlow::Break(());
        }
        self.known[number].reads += 1;
        if self.known[number].reads > 1 {
            self.twice.insert(number);
        }
        ControlFlow::Continue(())
    }
}
