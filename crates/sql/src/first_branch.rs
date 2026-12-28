//! The first branch of each chain of set operations, wrapped so that the engine
//! types the chain by another type than the branch has (#918).
//!
//! The engine gives a set operation the types of its first branch and plans what
//! reads it with them. Where Snowflake makes a timestamp of the branches and the
//! first one is of another type, `snowmock-exec` has the statement planned again with
//! that branch converted.

use std::collections::BTreeMap;
use std::ops::ControlFlow;
use std::rc::Rc;

use sqlparser::ast::{
    Query, Select, SelectItem, SetExpr, SetOperator, SetQuantifier, Statement, TableFactor,
    VisitorMut, With,
};
use sqlparser::dialect::SnowflakeDialect;
use sqlparser::parser::Parser;

use crate::print::{quoted_name, sql_text};
use crate::walk::VisitMut;

/// Starts the name of the table that a wrapped branch is read from; the number of
/// its chain follows.
pub const FIRST_BRANCH: &str = "\u{1e}first";

/// The queries of `sql` whose body is a set operation, each as a statement of
/// its own, to be planned where `sql` can't be. Each has the CTEs that it can read, and
/// not the ones after it: those can be what fails. So can its `ORDER BY`, which it has not,
/// and a recursive CTE for what is in it, so of that its first part is there alone too.
#[must_use]
pub fn set_operation_queries(sql: &str) -> Vec<String> {
    let Some(mut statement) = parsed(sql) else {
        return Vec::new();
    };
    let mut found = Found::default();
    let _ = VisitMut::visit(&mut statement, &mut found);
    let text = |query| sql_text(Statement::Query(Box::new(query)));
    found.queries.into_iter().map(text).collect()
}

/// The first CTEs of a `WITH`, and how many of them.
type Ctes = (Rc<With>, usize);

/// A query that is visited.
struct Around {
    /// What it can read of the queries around it, from the outside in.
    outer: Vec<Ctes>,
    with: Option<Rc<With>>,
    /// How many of the queries directly in it were visited. The first are its CTEs.
    seen: usize,
    /// It is a CTE that can read itself.
    recursive: bool,
}

#[derive(Default)]
struct Found {
    queries: Vec<Query>,
    around: Vec<Around>,
}

impl VisitorMut for Found {
    type Break = ();

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        let mut recursive = false;
        let outer = self.around.last_mut().map(|around| {
            let at = around.seen;
            around.seen += 1;
            let mut outer = around.outer.clone();
            if let Some(with) = &around.with {
                let count = at.min(with.cte_tables.len());
                recursive |= with.recursive && at < with.cte_tables.len();
                if count > 0 {
                    outer.push((Rc::clone(with), count));
                }
            }
            outer
        });
        self.around.push(Around {
            outer: outer.unwrap_or_default(),
            with: query.with.clone().map(Rc::new),
            seen: 0,
            recursive,
        });
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        let Some(around) = self.around.pop() else {
            return ControlFlow::Continue(());
        };
        if let SetExpr::SetOperation { left, .. } = query.body.as_ref() {
            // One `WITH` around the other, as they were: a name can be in both.
            let within = |query: Query, (with, count): &Ctes| {
                let mut with = With::clone(with);
                with.cte_tables.truncate(*count);
                of_body(Some(with), SetExpr::Query(Box::new(query)))
            };
            let mut add = |body: &SetExpr| {
                let alone = of_body(query.with.clone(), body.clone());
                self.queries
                    .push(around.outer.iter().rev().fold(alone, within));
            };
            add(&query.body);
            if around.recursive && matches!(left.as_ref(), SetExpr::SetOperation { .. }) {
                add(left);
            }
            // The whole of it, where it can be planned.
            if around.recursive
                && let Some(parent) = self.around.last()
                && let Some(with) = &parent.with
            {
                let itself = (Rc::clone(with), parent.seen);
                let whole = within(of_body(query.with.clone(), (*query.body).clone()), &itself);
                self.queries
                    .push(parent.outer.iter().rev().fold(whole, within));
            }
        }
        ControlFlow::Continue(())
    }
}

/// The query that is only `body` with the CTEs of `with`.
fn of_body(with: Option<With>, body: SetExpr) -> Query {
    Query {
        with,
        body: Box::new(body),
        order_by: None,
        limit_clause: None,
        fetch: None,
        locks: Vec::new(),
        for_clause: None,
        settings: None,
        format_clause: None,
        pipe_operators: Vec::new(),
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

/// A column of a first branch.
#[derive(Debug, Clone)]
pub struct BranchColumn {
    /// Its name in the engine's plan.
    pub name: String,
    /// The call that converts it, with `{}` for the column, if it has to be.
    pub call: Option<String>,
    /// The branch hasn't it: another branch of a `UNION BY NAME` has.
    pub missing: bool,
}

/// `sql`, as the engine gets it, with the first branch of each chain of set
/// operations read through a table named [`FIRST_BRANCH`] and the chain's number.
/// The columns that `columns` has for that number are converted as it says. A branch whose text doesn't name all its
/// columns, as with `*`, is read whole until `columns` has them. `None` when `sql`
/// isn't one query or statement that can be read again.
#[must_use]
pub fn wrap_first_branches(
    sql: &str,
    columns: &BTreeMap<usize, Vec<BranchColumn>>,
) -> Option<String> {
    let mut statement = parsed(sql)?;
    let mut wrap = Wrap {
        columns,
        chains: 0,
        joins: 0,
    };
    let _ = VisitMut::visit(&mut statement, &mut wrap);
    wrap.fits().then(|| sql_text(statement))
}

/// The most chains of one statement that are wrapped: each can be one more time that the
/// statement is planned.
const MOST_CHAINS: usize = 256;

/// The most `INTERSECT` and `EXCEPT` among them. Each wrapper holds the chain before it, so
/// a very long one would be as many queries in each other.
const MOST_JOINS: usize = 64;

struct Wrap<'a> {
    columns: &'a BTreeMap<usize, Vec<BranchColumn>>,
    chains: usize,
    joins: usize,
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
    fn fits(&self) -> bool {
        self.chains <= MOST_CHAINS && self.joins <= MOST_JOINS
    }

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
            self.joins += 1;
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
        if self.fits()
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
        let known = self.columns.get(&number);
        let written = names(branch);
        let names = written.or_else(|| {
            let own = |c: &&Vec<BranchColumn>| {
                let own = c.iter().filter(|c| !c.missing);
                own.map(|c| quoted_name(&c.name)).collect()
            };
            known.as_ref().map(own)
        });
        let table = quoted_name(&format!("{FIRST_BRANCH}{number}"));
        let template = match names {
            Some(names) => {
                let values: Vec<_> = names
                    .iter()
                    .enumerate()
                    .map(|(i, name)| {
                        let value = format!("c{i}");
                        let column = known.and_then(|c| c.get(i));
                        let value = match column.and_then(|c| c.call.as_ref()) {
                            Some(call) => call.replace("{}", &value),
                            None => value,
                        };
                        format!("{value} AS {name}")
                    })
                    .chain(missing(known))
                    .collect();
                let columns: Vec<_> = (0..names.len()).map(|i| format!("c{i}")).collect();
                format!(
                    "SELECT {} FROM (SELECT 1) AS {table} ({})",
                    values.join(", "),
                    columns.join(", ")
                )
            }
            // Until a plan has told the columns.
            None => format!("SELECT * FROM (SELECT 1) AS {table}"),
        };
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

/// The columns that a first branch hasn't, as it has to have them if one of them is
/// converted: NULL, all of them, or their order would change.
fn missing(known: Option<&Vec<BranchColumn>>) -> Vec<String> {
    let missing: Vec<_> = known.into_iter().flatten().filter(|c| c.missing).collect();
    if missing.iter().all(|column| column.call.is_none()) {
        return Vec::new();
    }
    let value = |column: &&BranchColumn| {
        let call = column.call.as_deref().unwrap_or("{}");
        let name = quoted_name(&column.name);
        format!("{} AS {name}", call.replace("{}", "NULL"))
    };
    missing.iter().map(value).collect()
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
        // By name it has those of the other branches too.
        SetExpr::SetOperation {
            set_quantifier:
                SetQuantifier::ByName | SetQuantifier::AllByName | SetQuantifier::DistinctByName,
            ..
        } => None,
        SetExpr::SetOperation { left, .. } => names(left),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_set_operation_has_the_ctes_that_it_can_read() {
        let queries = set_operation_queries(
            "WITH a AS (SELECT 1 x), b AS (SELECT x FROM a UNION SELECT 2), c AS (SELECT 3 y) \
             SELECT y FROM c",
        );
        let [query] = queries.as_slice() else {
            panic!("{queries:?}");
        };
        assert!(query.contains(" UNION "), "{query}");
        assert!(query.starts_with("WITH a AS"), "{query}");
        assert!(!query.contains("c AS"), "{query}");
        let queries = set_operation_queries(
            "WITH RECURSIVE r AS (SELECT 1 x UNION ALL SELECT x + 1 FROM r) SELECT x FROM r",
        );
        assert!(queries[1].starts_with("WITH RECURSIVE r AS"), "{queries:?}");
        // The first part of a recursive one is planned without what reads it, and none
        // with its `ORDER BY`.
        let queries = set_operation_queries(
            "WITH RECURSIVE r AS (SELECT 1 x UNION ALL SELECT 2 UNION ALL SELECT x + 1 FROM r) \
             SELECT x FROM r UNION SELECT 3 ORDER BY abs(x)",
        );
        assert_eq!(queries.len(), 4, "{queries:?}");
        assert!(!queries[1].contains("FROM r"), "{queries:?}");
        assert!(!queries[3].contains("ORDER BY"), "{queries:?}");
    }
}
