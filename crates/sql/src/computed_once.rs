//! `WITH` queries whose values differ each time they are computed (#634).
//!
//! Snowflake computes a `WITH` query once, so every place that reads it has the
//! same values. The engine plans its query in each place. With `RANDOM()`,
//! `UUID_STRING()`, `SEQn` or a sequence in it, those places would have other
//! values, so such a statement is refused.

use std::cell::Cell;
use std::ops::ControlFlow;

use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{ObjectName, ObjectNamePart, Query, SetExpr, Visit, Visitor};

use crate::ctes::Ctes;
use crate::merge::has_new_values_each_time;
use crate::query::canon_ident;

/// Fails when `query`, whose sequences are calls already, would compute a
/// `WITH` query with such a value more than once.
///
/// # Errors
/// Not supported.
pub(crate) fn check(query: &Query) -> SfResult<()> {
    if !has_new_values_each_time(query) {
        return Ok(());
    }
    let mut reads = Reads {
        ctes: Ctes::new(),
        next: Cell::new(0),
        known: Vec::new(),
        open: Vec::new(),
    };
    if Visit::visit(query, &mut reads).is_break() {
        return Err(SfError::not_supported(
            "a WITH query with RANDOM, UUID_STRING, SEQn or a sequence that is read more than once",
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
            let recursive = matches!(*query.body, SetExpr::SetOperation { .. });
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
        if has_new_values_each_time(query) {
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
        let mut id = id.clone();
        canon_ident(&mut id);
        let Some(&number) = self.ctes.get(&id.value) else {
            return ControlFlow::Continue(());
        };
        // A recursion reading its own rows.
        if self.open.iter().any(|&(open, _)| open == number) {
            return ControlFlow::Continue(());
        }
        // Each step of a recursion computes what it reads again.
        let times = if self.open.iter().any(|&(_, recursive)| recursive) {
            2
        } else {
            1
        };
        if !self.known[number].changes {
            return ControlFlow::Continue(());
        }
        if let Some(&(reader, _)) = self.open.last() {
            self.known[reader].changes = true;
        }
        self.known[number].reads += times;
        if self.known[number].reads > 1 {
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    }
}
