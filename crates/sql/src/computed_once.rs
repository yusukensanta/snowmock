//! `WITH` queries whose values differ each time they are computed (#634).
//!
//! Snowflake computes a `WITH` query once, so every place that reads it has the
//! same values. The engine plans its query in each place. With `RANDOM()`,
//! `UUID_STRING()` or a sequence in it, those places would have other
//! values, so such a statement is refused.

use std::cell::Cell;
use std::collections::HashSet;
use std::ops::ControlFlow;

use crate::walk::{Visit, visit_relations};
use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{
    Expr, FunctionArguments, Ident, ObjectName, ObjectNamePart, Query, SetExpr, Visitor,
};

use crate::ctes::Ctes;
use crate::query::canon_ident;
use crate::sequence::NEXTVAL_FUNCTION;

/// Fails when `query`, whose sequences are calls already, would compute a
/// `WITH` query with such a value more than once.
///
/// # Errors
/// Not supported.
pub(crate) fn check(query: &Query) -> SfResult<()> {
    if !has_new_values(query) {
        return Ok(());
    }
    let mut reads = Reads {
        ctes: Ctes::new(),
        next: Cell::new(0),
        known: Vec::new(),
        open: Vec::new(),
        once: HashSet::new(),
    };
    if Visit::visit(query, &mut reads).is_break() {
        return Err(SfError::not_supported(
            "a WITH query with RANDOM, UUID_STRING, SAMPLE or a sequence that is read more than once",
        ));
    }
    Ok(())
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
                Some("RANDOM" | "RAND" | "UUID" | "UUID_STRING") => bare,
                // `SEQn` counts the rows of its place, so it gives the same again.
                Some("ZIPF") => true,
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
        if self.known[number].changes && self.known[number].reads > 1 {
            return ControlFlow::Break(());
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
        self.known[number].reads += if step { 2 } else { 1 };
        if self.known[number].reads > 1 {
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    }
}
