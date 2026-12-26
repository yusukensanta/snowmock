//! Which CTE a name means, for the visitors that change a query.

use sqlparser::ast::{Cte, Query, TableAlias};

use crate::query::refers_to;

/// The CTEs that can be read at the current place of a visitor, each with
/// something known about it. The nearest one of a name counts. A CTE sees those
/// before it, and itself only when it is recursive.
///
/// The visitor has to call [`enter`](Self::enter) before each query and
/// [`leave`](Self::leave) after it.
pub(crate) struct Ctes<T>(Vec<Frame<T>>);

/// The `WITH` of a query around the current place.
struct Frame<T> {
    ctes: Vec<Entry<T>>,
    /// How many of them can be read.
    seen: usize,
}

pub(crate) struct Entry<T> {
    /// To know its query when the visitor gets there.
    query: *const Query,
    recursive: bool,
    pub(crate) alias: TableAlias,
    pub(crate) known: T,
}

impl<T> Ctes<T> {
    pub(crate) fn new() -> Self {
        Self(Vec::new())
    }

    pub(crate) fn enter(&mut self, query: &Query, known: impl Fn(&Cte) -> T) {
        if let Some((frame, at)) = self.defined_by(query) {
            frame.seen = at + usize::from(frame.ctes[at].recursive);
        }
        let mut ctes = Vec::new();
        if let Some(with) = &query.with {
            ctes.extend(with.cte_tables.iter().map(|cte| Entry {
                query: std::ptr::from_ref(&*cte.query),
                recursive: with.recursive && refers_to(&cte.query, &cte.alias.name),
                alias: cte.alias.clone(),
                known: known(cte),
            }));
        }
        let seen = ctes.len();
        self.0.push(Frame { ctes, seen });
    }

    /// Returns the CTE that `query` defines, if it does.
    pub(crate) fn leave(&mut self, query: &Query) -> Option<&mut Entry<T>> {
        self.0.pop();
        let (frame, at) = self.defined_by(query)?;
        frame.seen = at + 1;
        Some(&mut frame.ctes[at])
    }

    /// What is known about the CTE that `query` defines, if it does.
    pub(crate) fn defined(&mut self, query: &Query) -> Option<&T> {
        let (frame, at) = self.defined_by(query)?;
        Some(&frame.ctes[at].known)
    }

    fn defined_by(&mut self, query: &Query) -> Option<(&mut Frame<T>, usize)> {
        let frame = self.0.last_mut()?;
        let mut ctes = frame.ctes.iter();
        let at = ctes.position(|cte| std::ptr::eq(cte.query, query))?;
        Some((frame, at))
    }

    /// Those that can be read here, outermost first.
    pub(crate) fn visible(&self) -> impl Iterator<Item = &Entry<T>> {
        self.0
            .iter()
            .flat_map(|frame| frame.ctes[..frame.seen].iter())
    }

    pub(crate) fn get(&self, name: &str) -> Option<&T> {
        let mut seen = self
            .0
            .iter()
            .rev()
            .flat_map(|frame| frame.ctes[..frame.seen].iter().rev());
        let cte = seen.find(|cte| cte.alias.name.value == name)?;
        Some(&cte.known)
    }
}
