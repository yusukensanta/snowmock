//! Where a query names a table, for the errors that say so.

use std::ops::ControlFlow;

use sqlparser::ast::{ObjectName, Query, TableFactor, Visitor};

use crate::SqlQuery;
use crate::names::ObjName;
use crate::walk::{Visit, visit_relations};

/// Where a table is named in the text of a statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RelationPlace {
    /// The line, counted from 1.
    pub line: u64,
    /// The characters before it in the line.
    pub position: u64,
}

/// What a `SAMPLE` takes its rows from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sampled {
    /// The table itself.
    Table,
    /// A subquery that reads it, or a named query (`WITH`) of a statement in
    /// which a named query reads it: which one isn't followed.
    Query,
}

struct Find<'a> {
    query: &'a SqlQuery,
    is: &'a dyn Fn(&ObjName) -> bool,
    /// Whether only a place with a `SAMPLE` counts.
    sampled: bool,
}

fn written(name: &ObjectName) -> ObjName {
    let parts = name.0.iter().filter_map(|part| part.as_ident());
    ObjName(parts.map(|part| part.value.clone()).collect())
}

impl Visitor for Find<'_> {
    type Break = RelationPlace;

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<RelationPlace> {
        if let TableFactor::Table { name, sample, .. } = factor
            && (sample.is_some() || !self.sampled)
            && !self.query.is_cte(name)
            && (self.is)(&written(name))
            && let Some(first) = name.0.first().and_then(|part| part.as_ident())
        {
            return ControlFlow::Break(RelationPlace {
                line: first.span.start.line,
                position: first.span.start.column.saturating_sub(1),
            });
        }
        ControlFlow::Continue(())
    }
}

struct Samples<'a> {
    query: &'a SqlQuery,
    is: &'a dyn Fn(&ObjName) -> bool,
    /// Whether a named query reads such a table.
    named: bool,
}

impl Samples<'_> {
    fn reads(&self, query: &Query) -> bool {
        let found = visit_relations(query, |name| {
            let named = self.query.is_cte(name);
            if (named && self.named) || (!named && (self.is)(&written(name))) {
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        });
        found.is_break()
    }
}

/// Finds a named query that reads such a table itself.
struct Named<'a>(&'a Samples<'a>);

impl Visitor for Named<'_> {
    type Break = ();

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        let mut named = query.with.iter().flat_map(|with| &with.cte_tables);
        if named.any(|cte| self.0.reads(&cte.query)) {
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    }
}

impl Visitor for Samples<'_> {
    type Break = Sampled;

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<Sampled> {
        match factor {
            TableFactor::Table {
                name,
                sample: Some(_),
                ..
            } => {
                if self.query.is_cte(name) {
                    if self.named {
                        return ControlFlow::Break(Sampled::Query);
                    }
                } else if (self.is)(&written(name)) {
                    return ControlFlow::Break(Sampled::Table);
                }
            }
            TableFactor::Derived {
                subquery,
                sample: Some(_),
                ..
            } => {
                if self.reads(subquery) {
                    return ControlFlow::Break(Sampled::Query);
                }
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }
}

impl SqlQuery {
    /// The first place at which the query names a table that `is` takes, or
    /// the first with a `SAMPLE` when `sampled`. `None` too when the name came
    /// from somewhere else than its text.
    #[must_use]
    pub fn place_of(&self, is: &dyn Fn(&ObjName) -> bool, sampled: bool) -> Option<RelationPlace> {
        let mut find = Find {
            query: self,
            is,
            sampled,
        };
        let place = self.query.visit(&mut find).break_value()?;
        (place.line > 0).then_some(place)
    }

    /// The first `SAMPLE` that takes rows of a table that `is` takes.
    #[must_use]
    pub fn sample_of(&self, is: &dyn Fn(&ObjName) -> bool) -> Option<Sampled> {
        let mut samples = Samples {
            query: self,
            is,
            named: false,
        };
        samples.named = self.query.visit(&mut Named(&samples)).is_break();
        self.query.visit(&mut samples).break_value()
    }
}
