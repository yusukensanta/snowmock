//! The first branch of each chain of set operations, wrapped so that the engine
//! types the chain by another type than the branch has (#918).
//!
//! The engine gives a set operation the types of its first branch and plans what
//! reads it with them. Where Snowflake makes a `TIMESTAMP_TZ` of the branches and
//! the first one is none, `snowmock-exec` has the statement planned again with
//! that branch converted.

use std::collections::BTreeMap;
use std::ops::ControlFlow;

use sqlparser::ast::{
    Query, Select, SelectItem, SetExpr, SetOperator, SetQuantifier, Statement, TableFactor,
    VisitorMut,
};
use sqlparser::dialect::SnowflakeDialect;
use sqlparser::parser::Parser;

use crate::print::{quoted_name, sql_text};
use crate::walk::VisitMut;

/// Starts the name of the table that a wrapped branch is read from; the number of
/// its chain follows.
pub const FIRST_BRANCH: &str = "\u{1e}first";

/// The queries of `sql` whose body is a set operation, each as a statement of
/// its own with the CTEs of `sql`, to be planned where `sql` can't be.
#[must_use]
pub fn set_operation_queries(sql: &str) -> Vec<String> {
    let Some(mut statement) = parsed(sql) else {
        return Vec::new();
    };
    let with = match &statement {
        Statement::Query(query) => query.with.clone(),
        _ => None,
    };
    let mut found = Found(Vec::new());
    let _ = VisitMut::visit(&mut statement, &mut found);
    found
        .0
        .into_iter()
        .map(|mut query| {
            if query.with.is_none() {
                query.with.clone_from(&with);
            }
            sql_text(Statement::Query(Box::new(query)))
        })
        .collect()
}

struct Found(Vec<Query>);

impl VisitorMut for Found {
    type Break = ();

    fn post_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        if matches!(query.body.as_ref(), SetExpr::SetOperation { .. }) {
            self.0.push(query.clone());
        }
        ControlFlow::Continue(())
    }
}

fn parsed(sql: &str) -> Option<Statement> {
    let mut statements = Parser::new(&SnowflakeDialect {})
        .with_recursion_limit(2500)
        .try_with_sql(sql)
        .ok()?
        .parse_statements()
        .ok()?;
    matches!(statements.as_slice(), [Statement::Query(_)])
        .then(|| statements.pop())
        .flatten()
}

/// `sql`, as the engine gets it, with the first branch of each chain of set
/// operations read through a table named [`FIRST_BRANCH`] and the chain's number.
/// The columns that `scales` has for that number are converted by `function`, a
/// cast to `TIMESTAMP_TZ` of that scale. A branch whose columns aren't all named,
/// as with `*`, stays as it is. `None` when `sql` isn't one query or statement
/// that can be read again.
#[must_use]
pub fn wrap_first_branches(
    sql: &str,
    function: &str,
    scales: &BTreeMap<usize, Vec<Option<u8>>>,
) -> Option<String> {
    let mut statement = parsed(sql)?;
    let mut wrap = Wrap {
        function,
        scales,
        chains: 0,
    };
    let _ = VisitMut::visit(&mut statement, &mut wrap);
    // Each wrapper of an `INTERSECT` or `EXCEPT` holds the chain before it, so a
    // very long one takes quadratic time.
    (wrap.chains <= MOST_CHAINS).then(|| sql_text(statement))
}

/// The most chains of one statement that are wrapped.
const MOST_CHAINS: usize = 64;

struct Wrap<'a> {
    function: &'a str,
    scales: &'a BTreeMap<usize, Vec<Option<u8>>>,
    chains: usize,
}

impl VisitorMut for Wrap<'_> {
    type Break = ();

    // After the queries further in, which the wrapper around a branch would
    // otherwise hold again.
    fn post_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        self.chain(&mut query.body);
        ControlFlow::Continue(())
    }
}

impl Wrap<'_> {
    /// Wraps the first branch of the chain that `body` is, if it is one, and of
    /// the chains among its branches that no parentheses make queries of their own.
    fn chain(&mut self, body: &mut SetExpr) {
        let SetExpr::SetOperation {
            op, set_quantifier, ..
        } = body
        else {
            return;
        };
        let of = (*op, *set_quantifier);
        // `INTERSECT` and `EXCEPT` take two at a time: each has a first branch.
        if of.0 != SetOperator::Union
            && let SetExpr::SetOperation { left, right, .. } = body
        {
            self.chain(right);
            self.chain(left);
            self.wrap(left);
            return;
        }
        self.first_of(body, of);
    }

    fn wrap(&mut self, at: &mut SetExpr) {
        let number = self.chains;
        self.chains += 1;
        if number < MOST_CHAINS
            && let Some(wrapped) = self.wrapped(at, number)
        {
            *at = wrapped;
        }
    }

    fn first_of(&mut self, at: &mut SetExpr, of: (SetOperator, SetQuantifier)) {
        if let SetExpr::SetOperation {
            op,
            set_quantifier,
            left,
            right,
        } = at
            && (*op, *set_quantifier) == of
            && *op == SetOperator::Union
        {
            self.chain(right);
            self.first_of(left, of);
            return;
        }
        // A chain of another operator on the left.
        self.chain(at);
        self.wrap(at);
    }

    fn wrapped(&self, branch: &SetExpr, number: usize) -> Option<SetExpr> {
        let names = names(branch)?;
        let scales = self.scales.get(&number);
        let columns: Vec<_> = (0..names.len()).map(|i| format!("c{i}")).collect();
        let values: Vec<_> = names
            .iter()
            .enumerate()
            .map(|(i, name)| {
                let value = format!("c{i}");
                let value = match scales.and_then(|s| s.get(i).copied().flatten()) {
                    Some(scale) => format!("{}({value}, {scale}, false)", self.function),
                    None => value,
                };
                format!("{value} AS {name}")
            })
            .collect();
        let template = format!(
            "SELECT {} FROM (SELECT 1) AS {} ({})",
            values.join(", "),
            quoted_name(&format!("{FIRST_BRANCH}{number}")),
            columns.join(", ")
        );
        let mut query = Parser::new(&SnowflakeDialect {})
            .try_with_sql(&template)
            .ok()?
            .parse_query()
            .ok()?;
        let SetExpr::Select(select) = query.body.as_mut() else {
            return None;
        };
        let TableFactor::Derived { subquery, .. } = &mut select.from.first_mut()?.relation else {
            return None;
        };
        *subquery.body = branch.clone();
        Some(*query.body)
    }
}

/// The names of the columns of a branch, as SQL text, if each has one.
fn names(branch: &SetExpr) -> Option<Vec<String>> {
    match branch {
        SetExpr::Select(select) => {
            let Select { projection, .. } = select.as_ref();
            projection
                .iter()
                .map(|item| match item {
                    SelectItem::ExprWithAlias { alias, .. } => Some(quoted_name(&alias.value)),
                    _ => None,
                })
                .collect()
        }
        SetExpr::Query(query) => names(&query.body),
        SetExpr::SetOperation { left, .. } => names(left),
        _ => None,
    }
}
