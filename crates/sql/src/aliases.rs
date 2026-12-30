//! Aliases of the SELECT list that the rest of the SELECT reads (#544):
//! `SELECT id + 1 AS p, p * 2 AS q FROM t WHERE q > 4`.
//!
//! The engine knows such an alias in `GROUP BY`, `HAVING`, `QUALIFY` and `ORDER BY`, but not
//! in `WHERE`, in the `ON` of a join and in the items after it. There the alias is replaced
//! by its expression. As on Snowflake (recorded 2026-12-26):
//!
//! - a column of the `FROM` wins over an alias of its name;
//! - an item sees only the aliases before it, `WHERE` and `ON` see all of them;
//! - a query inside doesn't see them, and its own come before the columns further out;
//! - an alias of `RANDOM()` has one value for a row, which an expression written twice
//!   hasn't, so that is refused. A `SEQ4()` counts the same rows in every item without a
//!   window or an aggregate function, so those can read one.
//!
//! Where the columns of the `FROM` aren't known, nothing is replaced: a name that is no
//! column fails in the engine.

use std::collections::BTreeSet;
use std::ops::ControlFlow;
use std::rc::Rc;

use crate::walk::{Visit, VisitMut};
use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{
    Expr, Function, JoinConstraint, JoinOperator, OrderBy, Query, Select, SelectItem, SetExpr,
    TableAlias, TableFactor, TableWithJoins, Visitor, VisitorMut,
};

use crate::ambiguous::{Check, Columns, Found, Source, date_part, fail, output, together, written};
use crate::limits;
use crate::merge::{is_volatile, repeats_in_a_row};
use crate::query::{
    ColumnsOf, HIDDEN, canon_ident, column_name, has_new_values, is_by_name, parts, refers_to,
    repeat_name,
};
use crate::sequence::NEXTVAL_FUNCTION;

/// How much a statement may grow this way, in tenths of an operator. Planning takes much longer
/// the deeper aliases read each other: seconds for a chain of about 80.
const MOST: usize = 100_000;

/// The functions that make a query one of groups.
const AGGREGATES: [&str; 58] = [
    "ANY_VALUE",
    "APPROX_COUNT_DISTINCT",
    "APPROX_PERCENTILE",
    "APPROX_PERCENTILE_ACCUMULATE",
    "APPROX_PERCENTILE_COMBINE",
    "APPROX_TOP_K",
    "ARRAY_AGG",
    "ARRAY_UNION_AGG",
    "ARRAY_UNIQUE_AGG",
    "AVG",
    "BITAND_AGG",
    "BITMAP_AND_AGG",
    "BITMAP_CONSTRUCT_AGG",
    "BITMAP_OR_AGG",
    "BITOR_AGG",
    "BITXOR_AGG",
    "BOOLAND_AGG",
    "BOOLOR_AGG",
    "BOOLXOR_AGG",
    "CORR",
    "COUNT",
    "COUNT_IF",
    "COVAR_POP",
    "COVAR_SAMP",
    "GROUPING",
    "GROUPING_ID",
    "HASH_AGG",
    "HLL",
    "KURTOSIS",
    "LISTAGG",
    "MAX",
    "MAX_BY",
    "MEDIAN",
    "MIN",
    "MIN_BY",
    "MODE",
    "OBJECT_AGG",
    "PERCENTILE_CONT",
    "PERCENTILE_DISC",
    "REGR_AVGX",
    "REGR_AVGY",
    "REGR_COUNT",
    "REGR_INTERCEPT",
    "REGR_R2",
    "REGR_SLOPE",
    "REGR_SXX",
    "REGR_SXY",
    "REGR_SYY",
    "SKEW",
    "STDDEV",
    "STDDEV_POP",
    "STDDEV_SAMP",
    "SUM",
    "VARIANCE",
    "VARIANCE_POP",
    "VARIANCE_SAMP",
    "VAR_POP",
    "VAR_SAMP",
];

/// Puts the expressions of aliases in `query`, as the engine gets it, where the engine
/// doesn't know the aliases.
///
/// # Errors
/// `002028` for an alias that is given twice, `000990`, `002083` and `002063` for one of an
/// aggregate or window function in a condition, and not supported for one of a volatile
/// function.
pub(crate) fn expand(query: &mut Query, columns: &ColumnsOf<'_>) -> SfResult<()> {
    let mut names = Names::default();
    let _ = Visit::visit(&*query, &mut names);
    if names.aliases.is_disjoint(&names.read) {
        return Ok(());
    }
    let mut aliases = Aliases {
        check: Check::new(columns),
        written: 0,
    };
    aliases.query(query, None)?;
    if aliases.written > 0 {
        limits::check(query)?;
    }
    Ok(())
}

/// The aliases of a statement, and the names without a qualifier that it reads.
#[derive(Default)]
struct Names {
    aliases: BTreeSet<String>,
    read: BTreeSet<String>,
}

impl Visitor for Names {
    type Break = ();

    fn pre_visit_select(&mut self, select: &Select) -> ControlFlow<()> {
        let aliases = select.projection.iter().filter_map(|item| match item {
            SelectItem::ExprWithAlias { alias, .. } => Some(column_name(&alias.value).to_string()),
            _ => None,
        });
        self.aliases.extend(aliases);
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        if let Expr::Identifier(id) = expr {
            self.read.insert(id.value.clone());
        }
        ControlFlow::Continue(())
    }
}

/// An alias of the SELECT list.
struct Alias {
    name: String,
    /// What it stands for, without aliases.
    expr: Expr,
}

/// Where an alias is read.
#[derive(Clone, Copy, PartialEq)]
enum Clause {
    Item,
    /// An item with a window or an aggregate function, which is computed from other rows
    /// than the items around it, or before they are ordered.
    Rows,
    Where,
    On,
    /// `HAVING` and `QUALIFY`, which are only looked at.
    Checked,
}

struct Aliases<'a> {
    check: Check<'a>,
    /// How many parts of expressions were written so far.
    written: usize,
}

impl Aliases<'_> {
    /// Changes `query` and gives its columns. `recursive` is the alias of the CTE that it
    /// defines when it reads itself.
    fn query(&mut self, query: &mut Query, recursive: Option<&TableAlias>) -> SfResult<Columns> {
        let outer = self.check.known();
        if let Some(with) = &mut query.with {
            for cte in &mut with.cte_tables {
                let itself = with.recursive && refers_to(&cte.query, &cte.alias.name);
                let columns = self.query(&mut cte.query, itself.then_some(&cte.alias))?;
                self.check.define(&cte.alias, &columns);
            }
        }
        let columns = self.body(&mut query.body, query.order_by.as_mut(), recursive);
        self.check.forget(outer);
        columns
    }

    fn body(
        &mut self,
        body: &mut SetExpr,
        order_by: Option<&mut OrderBy>,
        recursive: Option<&TableAlias>,
    ) -> SfResult<Columns> {
        let columns = match body {
            SetExpr::Select(select) => self.select(select)?,
            SetExpr::SetOperation {
                left,
                right,
                set_quantifier,
                ..
            } => {
                let mut columns = self.body(left, None, None)?;
                if let Some(alias) = recursive {
                    self.check.define(alias, &columns);
                }
                let right = self.body(right, None, None)?;
                // `BY NAME` adds the columns that only this side has.
                if is_by_name(*set_quantifier) {
                    columns.join_by_name(right)?;
                }
                columns
            }
            SetExpr::Query(query) => self.query(query, None)?,
            other => {
                self.inside(other)?;
                Columns::unknown()
            }
        };
        if let Some(order_by) = order_by {
            self.inside(order_by)?;
        }
        Ok(columns)
    }

    fn select(&mut self, select: &mut Select) -> SfResult<Columns> {
        let mut sources = Vec::new();
        for tables in &mut select.from {
            sources.extend(self.tables(tables)?);
        }
        self.inside(&mut select.projection)?;
        self.inside(&mut select.selection)?;
        self.inside(&mut select.group_by)?;
        self.inside(&mut select.having)?;
        self.inside(&mut select.qualify)?;
        let columns = output(select, &sources)?;
        let mut aliases = Vec::new();
        for item in &mut select.projection {
            let (expr, name) = match item {
                SelectItem::UnnamedExpr(expr) => (expr, None),
                SelectItem::ExprWithAlias { expr, alias } => (expr, Some(&alias.value)),
                _ => continue,
            };
            // Its argument means a column of the tables beside it.
            if crate::flatten::is_column(expr) {
                continue;
            }
            let column = match (&*expr, name) {
                (Expr::Identifier(id), None) => Some(id.clone()),
                _ => None,
            };
            let mut kind = Kind::default();
            let _ = Visit::visit(&*expr, &mut kind);
            let clause = if kind.window || kind.aggregate {
                Clause::Rows
            } else {
                Clause::Item
            };
            let changed = self.replace(expr, &aliases, &sources, clause)?;
            if let Some(name) = name {
                let shown = column_name(name).to_string();
                if *name != repeat_name(shown.clone(), HIDDEN) {
                    aliases.push(Alias {
                        name: shown,
                        expr: expr.clone(),
                    });
                }
            } else if let Some(alias) = column.filter(|_| changed) {
                // The column keeps its name.
                let expr = expr.clone();
                *item = SelectItem::ExprWithAlias { expr, alias };
            }
        }
        // The engine reads an alias here, but takes one of two that have its name.
        self.replace(&mut select.having, &aliases, &sources, Clause::Checked)?;
        self.replace(&mut select.qualify, &aliases, &sources, Clause::Checked)?;
        for tables in &mut select.from {
            self.conditions(tables, &aliases, &sources)?;
        }
        self.replace(&mut select.selection, &aliases, &sources, Clause::Where)?;
        Ok(columns)
    }

    /// Changes the queries inside `node`.
    fn inside(&mut self, node: &mut impl VisitMut) -> SfResult<()> {
        let mut inside = Inside {
            aliases: self,
            queries: 0,
        };
        match node.visit(&mut inside) {
            ControlFlow::Break(error) => Err(error),
            ControlFlow::Continue(()) => Ok(()),
        }
    }

    fn tables(&mut self, tables: &mut TableWithJoins) -> SfResult<Vec<Source>> {
        let mut sources = self.factor(&mut tables.relation)?;
        for join in &mut tables.joins {
            sources.extend(self.factor(&mut join.relation)?);
            self.inside(&mut join.join_operator)?;
        }
        Ok(sources)
    }

    fn factor(&mut self, factor: &mut TableFactor) -> SfResult<Vec<Source>> {
        let (called, alias, columns) = match factor {
            TableFactor::Derived {
                subquery, alias, ..
            } => (Vec::new(), alias, Rc::new(self.query(subquery, None)?)),
            TableFactor::NestedJoin {
                table_with_joins,
                alias: None,
            } => return self.tables(table_with_joins),
            TableFactor::Table {
                name,
                alias,
                args: None,
                ..
            } => {
                let name = parts(name);
                let columns = self.check.table(&name);
                (name, alias, columns)
            }
            // It has no column.
            generator if crate::aggregates::is_generator(generator) => {
                (Vec::new(), &mut None, Rc::new(Columns::default()))
            }
            other => {
                self.inside(other)?;
                let columns = Rc::new(Columns::unknown());
                return Ok(vec![Source::new(Vec::new(), None, columns)]);
            }
        };
        Ok(vec![Source::new(called, alias.as_ref(), columns)])
    }

    /// Replaces the aliases in the `ON` conditions of `tables`.
    fn conditions(
        &mut self,
        tables: &mut TableWithJoins,
        aliases: &[Alias],
        sources: &[Source],
    ) -> SfResult<()> {
        use JoinOperator as J;
        let joined = tables.joins.iter_mut().map(|join| &mut join.relation);
        for factor in std::iter::once(&mut tables.relation).chain(joined) {
            if let TableFactor::NestedJoin {
                table_with_joins,
                alias: None,
            } = factor
            {
                self.conditions(table_with_joins, aliases, sources)?;
            }
        }
        for join in &mut tables.joins {
            if let J::Join(c)
            | J::Inner(c)
            | J::Left(c)
            | J::LeftOuter(c)
            | J::Right(c)
            | J::RightOuter(c)
            | J::FullOuter(c)
            | J::CrossJoin(c) = &mut join.join_operator
                && let JoinConstraint::On(on) = c
            {
                self.replace(on, aliases, sources, Clause::On)?;
            }
        }
        Ok(())
    }

    /// Puts the expressions of `aliases` in `node`. Whether there was one.
    fn replace(
        &mut self,
        node: &mut impl VisitMut,
        aliases: &[Alias],
        sources: &[Source],
        clause: Clause,
    ) -> SfResult<bool> {
        if aliases.is_empty() {
            return Ok(false);
        }
        let before = self.written;
        let mut replace = Replace {
            aliases,
            sources,
            clause,
            queries: 0,
            date_parts: BTreeSet::new(),
            parameters: Vec::new(),
            written: &mut self.written,
        };
        match node.visit(&mut replace) {
            ControlFlow::Break(error) => Err(error),
            ControlFlow::Continue(()) => Ok(self.written > before),
        }
    }
}

/// Changes the queries inside an expression, each with what is in it.
struct Inside<'i, 'a> {
    aliases: &'i mut Aliases<'a>,
    /// How many queries deep the visitor is.
    queries: usize,
}

impl VisitorMut for Inside<'_, '_> {
    type Break = SfError;

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<SfError> {
        self.queries += 1;
        if self.queries == 1
            && let Err(error) = self.aliases.query(query, None)
        {
            return ControlFlow::Break(error);
        }
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &mut Query) -> ControlFlow<SfError> {
        self.queries -= 1;
        ControlFlow::Continue(())
    }
}

/// Puts expressions in the place of aliases, but not in the queries inside.
struct Replace<'r> {
    aliases: &'r [Alias],
    sources: &'r [Source],
    clause: Clause,
    queries: usize,
    /// The expressions that name the part of a date.
    date_parts: BTreeSet<*const Expr>,
    /// The parameters of the lambdas around the current expression.
    parameters: Vec<String>,
    written: &'r mut usize,
}

impl Replace<'_> {
    /// What the name stands for, if that is an alias.
    fn alias(&self, name: &str) -> SfResult<Option<&Expr>> {
        let mut named = self.aliases.iter().filter(|alias| alias.name == name);
        let Some(alias) = named.next() else {
            return Ok(None);
        };
        let from = self.sources.iter().map(|source| source.find(name));
        if together(from) != Found::No {
            return Ok(None);
        }
        if named.next().is_some() {
            return Err(fail(name));
        }
        if self.clause == Clause::Checked {
            return Ok(None);
        }
        let mut kind = Kind::default();
        let _ = Visit::visit(&alias.expr, &mut kind);
        let repeats = self.clause == Clause::Item
            && repeats_in_a_row(&alias.expr)
            && crate::sequence::candidates(&alias.expr).is_empty();
        let changes = is_volatile(&alias.expr) || has_new_values(&alias.expr);
        if kind.next || (changes && !repeats) {
            return Err(SfError::not_supported(format!(
                "reading '{name}', an alias of a function that gives another value each time,"
            )));
        }
        let error = |code: &str, message: String| {
            Err(SfError::new(
                code,
                "42601",
                format!("SQL compilation error:{message}"),
            ))
        };
        match self.clause {
            Clause::Item | Clause::Rows => {}
            _ if kind.window => {
                return error(
                    "002063",
                    format!(
                        "\nWindow function [{}] appears outside of SELECT, QUALIFY, and ORDER BY clauses.",
                        crate::nth_from::unmarked(&alias.expr.to_string())
                    ),
                );
            }
            Clause::Where if kind.aggregate => {
                return error(
                    "000990",
                    format!(
                        " error line 0 at position -1\n\
                         aggregate function alias '{name}' cannot be used in the WHERE clause"
                    ),
                );
            }
            Clause::On if kind.aggregate => {
                return error(
                    "002083",
                    format!("\nInvalid aggregate function in ON clause [{}]", alias.expr),
                );
            }
            Clause::On if kind.found > 0 => {
                return error(
                    "000993",
                    format!(
                        " error line 0 at position -1\n\
                         SELECT alias '{name}' referring to a subquery cannot be used in the ON clause"
                    ),
                );
            }
            _ => {}
        }
        if self.parameters.iter().any(|name| kind.names.contains(name)) {
            // It would read the parameter instead of the column.
            return Err(SfError::not_supported(format!(
                "reading '{name}' in a lambda with a parameter named like one of its columns,"
            )));
        }
        Ok(Some(&alias.expr))
    }
}

impl VisitorMut for Replace<'_> {
    type Break = SfError;

    fn pre_visit_query(&mut self, _: &mut Query) -> ControlFlow<SfError> {
        self.queries += 1;
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &mut Query) -> ControlFlow<SfError> {
        self.queries -= 1;
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<SfError> {
        match expr {
            Expr::Function(function) => {
                let part = date_part(function).map(std::ptr::from_ref);
                self.date_parts.extend(part);
            }
            Expr::Lambda(lambda) => {
                self.parameters
                    .extend(lambda.params.iter().map(|parameter| {
                        let mut name = parameter.name.clone();
                        canon_ident(&mut name);
                        name.value
                    }));
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }

    /// After what is in it, so that what an alias stands for isn't looked at again.
    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<SfError> {
        if let Expr::Lambda(lambda) = expr {
            let outer = self.parameters.len() - lambda.params.len();
            self.parameters.truncate(outer);
        }
        let Expr::Identifier(id) = &*expr else {
            return ControlFlow::Continue(());
        };
        if self.queries > 0
            || !written(id)
            || self.date_parts.contains(&std::ptr::from_ref(&*expr))
            || self.parameters.contains(&id.value)
        {
            return ControlFlow::Continue(());
        }
        let by = match self.alias(&id.value) {
            Err(error) => return ControlFlow::Break(error),
            Ok(None) => return ControlFlow::Continue(()),
            Ok(Some(by)) => by.clone(),
        };
        let mut size = Size(0);
        let _ = Visit::visit(&by, &mut size);
        *self.written += size.0;
        if *self.written > MOST {
            return ControlFlow::Break(SfError::not_supported(
                "a statement whose aliases stand for this much",
            ));
        }
        *expr = match by {
            simple @ (Expr::Identifier(_) | Expr::CompoundIdentifier(_) | Expr::Nested(_)) => {
                simple
            }
            other => Expr::Nested(Box::new(other)),
        };
        ControlFlow::Continue(())
    }
}

/// How much work an expression is, in tenths of an operator.
struct Size(usize);

impl Visitor for Size {
    type Break = ();

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        // Long lists of constants are cheap.
        self.0 += if matches!(expr, Expr::Value(_)) {
            1
        } else {
            10
        };
        ControlFlow::Continue(())
    }
}

/// What the functions of an expression are, without those of queries in it.
#[derive(Default)]
pub(crate) struct Kind {
    /// How many queries deep the visitor is.
    queries: usize,
    /// Whether it takes a value of a sequence.
    next: bool,
    /// How many queries are in it.
    found: usize,
    pub(crate) aggregate: bool,
    pub(crate) window: bool,
    /// The names without a qualifier that it reads.
    names: BTreeSet<String>,
}

impl Visitor for Kind {
    type Break = ();

    fn pre_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
        self.queries += 1;
        self.found += 1;
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
        self.queries -= 1;
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        if let Expr::Identifier(id) = expr {
            self.names.insert(id.value.clone());
        }
        if let Expr::Function(function) = expr {
            self.next |= parts(&function.name) == [NEXTVAL_FUNCTION];
            if self.queries == 0 {
                self.window |= function.over.is_some();
                self.aggregate |= function.over.is_none() && is_aggregate(function);
            }
        }
        ControlFlow::Continue(())
    }
}

pub(crate) fn is_aggregate(function: &Function) -> bool {
    let name = parts(&function.name);
    let [name] = name.as_slice() else {
        return false;
    };
    let name = crate::aggregates::canonical(name).unwrap_or(name);
    AGGREGATES.contains(&name.to_ascii_uppercase().as_str())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use snowmock_core::SfResult;
    use sqlparser::ast::Statement;
    use sqlparser::dialect::SnowflakeDialect;
    use sqlparser::parser::Parser;

    use crate::{ObjName, SqlQuery};

    fn rendered(sql: &str) -> SfResult<String> {
        let parser = Parser::new(&SnowflakeDialect {}).with_recursion_limit(1000);
        let Statement::Query(query) = parser.try_with_sql(sql).unwrap().parse_statement().unwrap()
        else {
            panic!("{sql}")
        };
        SqlQuery::new(*query, sql).render_checked(&ObjName::clone, &|table| match table
            .last()?
            .as_str()
        {
            "A" => Some(vec!["ID".into(), "X".into()]),
            "B" => Some(vec!["ID".into(), "Y".into()]),
            _ => None,
        })
    }

    /// Each statement means the same as the one beside it, which has no alias to read.
    #[test]
    fn an_alias_stands_for_its_expression() {
        for (sql, same) in [
            (
                "select id + 1 as p, p * 2 as q from a where q > 4",
                "select id + 1 as p, (id + 1) * 2 as q from a where ((id + 1) * 2) > 4",
            ),
            (
                "select id as k from a where k = 1",
                "select id as k from a where id = 1",
            ),
            // A column comes first, and an alias only after its item.
            (
                "select id + 1 as x, x as z from a where x = 1",
                "select id + 1 as x, a.x as z from a where a.x = 1",
            ),
            (
                "select a.id as k, b.y as w from a join b on w = k",
                "select a.id as k, b.y as w from a join b on b.y = a.id",
            ),
            // The query inside has its own aliases.
            (
                "select id as k from a where exists (select y as x from b where x = 3)",
                "select id as k from a where exists (select y as x from b where y = 3)",
            ),
            (
                "with w as (select id as k from a where k = 1) select k as j from w where j = 1",
                "with w as (select id as k from a where id = 1) select k as j from w where k = 1",
            ),
            // A part of a date and a parameter are no aliases.
            (
                "select id as day, date_trunc(day, x) as d from a where day = 2",
                "select id as day, date_trunc(day, x) as d from a where id = 2",
            ),
            (
                "select id as k, filter(x, k -> k > 1) as f from a where k = 2",
                "select id as k, filter(x, k -> k > 1) as f from a where id = 2",
            ),
            // Not `filter(x, k -> id > 1)`.
            (
                "select id as k, filter(x, k -> k > 1) as f from a",
                "select filter(x, k -> k > 1) as f, id as k from a",
            ),
        ] {
            let plain = |sql: &str| rendered(sql).unwrap().replace("\"A\".", "");
            let items = |sql: &str| {
                let text = plain(sql);
                let (list, rest) = text.split_once(" FROM ").unwrap();
                let list = list.trim_start_matches("SELECT ");
                let mut list: Vec<_> = list.split(", ").map(str::to_string).collect();
                list.sort();
                (list, rest.to_string())
            };
            assert_eq!(items(sql), items(same), "{sql}");
        }
    }

    #[test]
    fn a_name_that_is_no_alias_there_stays() {
        for sql in [
            "select p + 1 as q, id as p from a",
            "select id as k from a where a.k = 1",
            "select id as k from a where exists (select 1 from b where b.id = k)",
            // The columns of T aren't known: K may be one.
            "select id as k from t where k = 1",
        ] {
            let name = if sql.contains("p + 1") {
                "\"P\" + 1"
            } else {
                "\"K\" = 1"
            };
            let text = rendered(sql).unwrap();
            assert!(text.contains(name) || text.contains("= \"K\""), "{text}");
        }
    }

    #[test]
    fn some_aliases_cannot_be_read() {
        for (sql, code) in [
            ("select id as k, x as k from a where k = 1", "002028"),
            ("select id as k, x as k, k + 1 as z from a", "002028"),
            ("select sum(x) as s from a where s > 1", "000990"),
            ("select sum(a.x) as s from a join b on s = 1", "002083"),
            (
                "select row_number() over (order by id) as r from a where r = 1",
                "002063",
            ),
            ("select random() as r, r as q from a", "SNOWMOCK-0001"),
            // The item K is one more column K (recorded).
            ("select id as k, k from a where k = 1", "002028"),
            ("select var_pop(x) as v from a where v > 1", "000990"),
            (
                "select (select max(y) from b) as m from a join b on b.y = m",
                "000993",
            ),
            (
                "select id as k, filter(x, id -> id > k) as f from a",
                "SNOWMOCK-0001",
            ),
        ] {
            assert_eq!(rendered(sql).unwrap_err().code, code, "{sql}");
        }
        rendered("select id as k, k + 1 as z, x as k from a").unwrap();
        rendered("select random() as r, id as q from a where q = 1").unwrap();
    }

    #[test]
    fn a_long_list_of_constants_is_no_chain() {
        let list: Vec<_> = (0..20_000).map(|n| n.to_string()).collect();
        let list = list.join(", ");
        rendered(&format!("select id in ({list}) as k from a where k")).unwrap();
    }

    /// The engine crate doubles the backslashes in the pattern that comes out.
    #[test]
    fn a_pattern_behind_an_alias_is_a_pattern() {
        let text = rendered(r"select 'a\\_b' as p, x like p as m from a").unwrap();
        assert!(
            text.contains(r"LIKE snowmock_like_pattern(('a\\_b'))"),
            "{text}"
        );
    }

    /// Each alias has the one before it twice: 2^40 parts.
    #[test]
    fn a_list_that_would_be_too_long_fails() {
        let items = (1..=40).map(|n| format!(", c{0} + c{0} as c{n}", n - 1));
        let sql = format!("select id as c0{} from a", items.collect::<String>());
        let error = rendered(&sql).unwrap_err();
        assert_eq!(error.code, "SNOWMOCK-0001", "{}", error.message);
    }
}
