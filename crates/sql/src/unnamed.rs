//! Subqueries in FROM without an alias (#362).
//!
//! In Snowflake nothing outside such a subquery sees the tables inside it:
//! `a.id` beside `(SELECT id FROM a)` is the `a` of a query further out, or an
//! invalid identifier. The engine only hides them behind an alias, so each of
//! these subqueries gets one that nobody writes. [`without_hidden`] takes it
//! out of the engine's messages.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;

use sqlparser::ast::{
    ExcludeSelectItem, Expr, Ident, JoinOperator, Query, Select, SelectItem,
    SelectItemQualifiedWildcardKind, SetExpr, TableAlias, TableFactor, TableWithJoins, VisitMut,
    VisitorMut, WildcardAdditionalOptions,
};

use snowmock_core::{SfError, SfResult};

use crate::ctes::Ctes;
use crate::limits;
use crate::query::{ColumnsOf, column_name, number_repeats, parts, repeat_name};
use crate::using::merges;

/// Starts a made-up alias; a number follows. A column's repeat has the number
/// right after U+001F ([`crate::column_name`]).
const HIDDEN: &str = "\u{1f}q";

/// Gives every subquery in a FROM of `query` that has no alias a hidden one.
/// Runs on the query as the engine gets it, with the tables' full names, so
/// that nothing before it takes the alias for a written one.
///
/// Under an alias, and in a CTE, the engine has names of its own for the
/// repeats in a wildcard (`ID:1`), so a wildcard that repeats a name is written
/// out. Where that needs columns that aren't known, a subquery without an alias
/// stays so.
///
/// # Errors
/// Not supported when the columns are too many ([`limits`]).
pub(crate) fn hide_inner_names(query: &mut Query, columns: &ColumnsOf<'_>) -> SfResult<()> {
    let mut hide = Hide {
        columns,
        ctes: Ctes::new(),
        targets: BTreeSet::new(),
        given: BTreeMap::new(),
        seen: 0,
        read: Cell::new(0),
        written: Cell::new(0),
    };
    if let ControlFlow::Break(error) = VisitMut::visit(query, &mut hide) {
        return Err(error);
    }
    if hide.written.get() > 0 {
        limits::check(query)?;
    }
    Ok(())
}

/// A column that a SELECT list or a FROM gives.
#[derive(Clone)]
struct Column {
    /// Its name in the engine.
    name: String,
    /// Its value, when that can be written.
    expr: Option<Expr>,
}

/// A table or subquery of a FROM: what it can be called, and its columns.
struct Source {
    qualifier: Vec<Ident>,
    columns: Vec<Column>,
}

struct Hide<'a> {
    columns: &'a ColumnsOf<'a>,
    /// The columns of each CTE, when known.
    ctes: Ctes<Option<Vec<String>>>,
    /// The CTEs and the subqueries of a FROM, down to the parts of a set
    /// operation in parentheses: what [`Hide::write_out`] is for.
    targets: BTreeSet<*const Query>,
    /// What each of them gives. It is found out while the visitor is there, as
    /// the CTEs inside it aren't known outside.
    given: BTreeMap<*const Query, Given>,
    seen: usize,
    /// The columns looked at so far, up to [`limits::READ`], and those written
    /// out, up to [`limits::WRITTEN`]. Then nothing more is, and it fails.
    read: Cell<usize>,
    written: Cell<usize>,
}

struct Given {
    /// See [`Hide::write_out`].
    written_out: bool,
    /// The engine names of its columns, when known.
    columns: Option<Vec<String>>,
}

impl VisitorMut for Hide<'_> {
    type Break = SfError;

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<SfError> {
        if self.targets.contains(&std::ptr::from_ref(query)) {
            self.add_targets(&query.body);
        }
        // Set when the visitor leaves it.
        self.ctes.enter(query, |_| None);
        let with = query.with.iter();
        for cte in with.flat_map(|with| &with.cte_tables) {
            self.targets.insert(std::ptr::from_ref(&*cte.query));
        }
        ControlFlow::Continue(())
    }

    // The subqueries inside it have their aliases by now.
    fn post_visit_query(&mut self, query: &mut Query) -> ControlFlow<SfError> {
        let id = std::ptr::from_ref(query);
        if self.targets.remove(&id) {
            let given = Given {
                written_out: self.write_out(&mut query.body),
                columns: self.output(&query.body),
            };
            self.given.insert(id, given);
        } else if self.numbers_twice(&query.body) {
            self.write_out(&mut query.body);
        }
        if self.read.get() > limits::READ || self.written.get() > limits::WRITTEN {
            return ControlFlow::Break(limits::too_many_columns());
        }
        if let Some(cte) = self.ctes.leave(query) {
            cte.known = listed(&cte.alias).or_else(|| self.given.get(&id)?.columns.clone());
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &mut TableFactor) -> ControlFlow<SfError> {
        if let TableFactor::Derived { subquery, .. } = factor {
            self.targets.insert(std::ptr::from_ref(&**subquery));
        }
        ControlFlow::Continue(())
    }

    // The subqueries inside it have their aliases by now.
    fn post_visit_table_factor(&mut self, factor: &mut TableFactor) -> ControlFlow<SfError> {
        if let TableFactor::Derived {
            alias, subquery, ..
        } = factor
            && alias.is_none()
            && self.is_written_out(subquery)
        {
            self.seen += 1;
            *alias = Some(TableAlias {
                explicit: true,
                name: Ident::with_quote('"', format!("{HIDDEN}{}", self.seen)),
                columns: Vec::new(),
                at: None,
            });
        }
        ControlFlow::Continue(())
    }
}

impl Hide<'_> {
    /// The columns of a table, when known: `name` is that of a CTE or a full
    /// name.
    fn table(&self, name: &[String]) -> Option<Vec<String>> {
        if let [one] = name
            && let Some(columns) = self.ctes.get(one)
        {
            return columns.clone();
        }
        (self.columns)(name)
    }

    /// Counts `more` columns before they are copied. `None` when they are too many.
    fn reads(&self, more: usize) -> Option<()> {
        self.read.set(self.read.get().saturating_add(more));
        (self.read.get() <= limits::READ).then_some(())
    }

    fn add_targets(&mut self, body: &SetExpr) {
        match body {
            SetExpr::SetOperation { left, right, .. } => {
                self.add_targets(left);
                self.add_targets(right);
            }
            SetExpr::Query(query) => {
                self.targets.insert(std::ptr::from_ref(&**query));
            }
            _ => {}
        }
    }

    fn is_written_out(&self, query: &Query) -> bool {
        let given = self.given.get(&std::ptr::from_ref(query));
        given.is_some_and(|given| given.written_out)
    }

    fn columns_of(&self, query: &Query) -> Option<Vec<String>> {
        let given = self.given.get(&std::ptr::from_ref(query))?;
        given.columns.clone()
    }

    /// Whether a wildcard in `body` gives a column the engine name that another
    /// item has as a repeat, which the engine refuses: `q.*`, with an `ID` and
    /// its repeat, beside `a.ID` and `b.ID`.
    fn numbers_twice(&self, body: &SetExpr) -> bool {
        let select = match body {
            SetExpr::Select(select) => select,
            SetExpr::SetOperation { left, right, .. } => {
                return self.numbers_twice(left) || self.numbers_twice(right);
            }
            _ => return false,
        };
        let aliases: BTreeSet<&str> = select
            .projection
            .iter()
            .filter_map(|item| match item {
                SelectItem::ExprWithAlias { alias, .. } => Some(alias.value.as_str()),
                _ => None,
            })
            .filter(|alias| column_name(alias) != *alias)
            .collect();
        !aliases.is_empty()
            && select.projection.iter().any(is_wildcard)
            && self.lists(select).is_some_and(|lists| {
                let items = select.projection.iter().zip(lists);
                items
                    .filter(|(item, _)| is_wildcard(item))
                    .any(|(_, list)| list.iter().any(|c| aliases.contains(c.name.as_str())))
            })
    }

    /// Writes out the wildcards of each SELECT in `body` that repeats a name.
    /// False when one might and its columns aren't known.
    fn write_out(&self, body: &mut SetExpr) -> bool {
        match body {
            SetExpr::Select(select) => {
                if !select.projection.iter().any(is_wildcard) || is_one_source(select) {
                    return true;
                }
                let Some(lists) = self.lists(select) else {
                    return false;
                };
                if distinct(lists.iter().flatten()) {
                    return true;
                }
                let columns = lists.iter().map(Vec::len).sum();
                self.written.set(self.written.get().saturating_add(columns));
                if self.written.get() > limits::WRITTEN {
                    return false;
                }
                let mut items = Vec::new();
                for (item, list) in select.projection.iter().zip(lists) {
                    if !is_wildcard(item) {
                        items.push(item.clone());
                        continue;
                    }
                    for column in list {
                        let Some(expr) = column.expr else {
                            return false;
                        };
                        items.push(SelectItem::ExprWithAlias {
                            expr,
                            alias: Ident::with_quote('"', column_name(&column.name)),
                        });
                    }
                }
                select.projection = number_repeats(items);
                true
            }
            SetExpr::SetOperation { left, right, .. } => {
                // Both, whatever the first gives.
                let left = self.write_out(left);
                self.write_out(right) && left
            }
            SetExpr::Query(query) => self.is_written_out(query),
            _ => true,
        }
    }

    /// The engine names of the columns that `body` gives.
    fn output(&self, body: &SetExpr) -> Option<Vec<String>> {
        match body {
            SetExpr::Select(select) => {
                let list = self.lists(select)?.concat();
                if distinct(&list) {
                    return Some(list.into_iter().map(|c| c.name).collect());
                }
                if select.projection.iter().any(replaces) {
                    return None;
                }
                // As `write_out` names them.
                let mut seen: BTreeMap<String, usize> = BTreeMap::new();
                let names = list.iter().map(|column| {
                    let name = column_name(&column.name).to_string();
                    let count = seen.entry(name.clone()).or_insert(0);
                    *count += 1;
                    repeat_name(name, *count)
                });
                Some(names.collect())
            }
            SetExpr::SetOperation { left, .. } => self.output(left),
            SetExpr::Query(query) => self.columns_of(query),
            _ => None,
        }
    }

    /// The columns that each item of a SELECT list gives.
    fn lists(&self, select: &Select) -> Option<Vec<Vec<Column>>> {
        let mut sources = Vec::new();
        if select.projection.iter().any(is_wildcard) {
            for tables in &select.from {
                self.tables(tables, &mut sources)?;
            }
        }
        select
            .projection
            .iter()
            .map(|item| match item {
                SelectItem::ExprWithAlias { alias, .. } => Some(vec![Column {
                    name: alias.value.clone(),
                    expr: None,
                }]),
                SelectItem::Wildcard(options) => {
                    self.reads(sources.iter().map(|s| s.columns.len()).sum())?;
                    let all = sources.iter().flat_map(|s| s.columns.iter().cloned());
                    apply(all.collect(), options)
                }
                SelectItem::QualifiedWildcard(
                    SelectItemQualifiedWildcardKind::ObjectName(name),
                    options,
                ) => {
                    let written = parts(name);
                    let mut named = sources.iter().filter(|source| {
                        let name: Vec<_> = source.qualifier.iter().map(|q| &q.value).collect();
                        name.ends_with(&written.iter().collect::<Vec<_>>())
                    });
                    match (named.next(), named.next()) {
                        (Some(source), None) => {
                            self.reads(source.columns.len())?;
                            apply(source.columns.clone(), options)
                        }
                        _ => None,
                    }
                }
                _ => None,
            })
            .collect()
    }

    /// Adds the sources of a FROM in the order of `*`.
    fn tables(&self, tables: &TableWithJoins, sources: &mut Vec<Source>) -> Option<()> {
        use JoinOperator as J;
        if merges(tables) {
            return None;
        }
        self.source(&tables.relation, sources)?;
        for join in &tables.joins {
            match join.join_operator {
                J::Join(_)
                | J::Inner(_)
                | J::Left(_)
                | J::LeftOuter(_)
                | J::Right(_)
                | J::RightOuter(_)
                | J::FullOuter(_)
                | J::CrossJoin(_)
                | J::AsOf { .. } => self.source(&join.relation, sources)?,
                _ => return None,
            }
        }
        Some(())
    }

    fn source(&self, factor: &TableFactor, sources: &mut Vec<Source>) -> Option<()> {
        let (name, alias, columns) = match factor {
            TableFactor::Table {
                name,
                alias,
                args: None,
                ..
            } => {
                let name = parts(name);
                let columns = self.table(&name);
                (name, alias, columns)
            }
            TableFactor::Derived {
                subquery, alias, ..
            } => (Vec::new(), alias, self.columns_of(subquery)),
            TableFactor::NestedJoin {
                table_with_joins,
                alias: None,
            } => return self.tables(table_with_joins, sources),
            _ => return None,
        };
        let columns = alias.as_ref().and_then(listed).or(columns)?;
        self.reads(columns.len())?;
        let qualifier: Vec<Ident> = match alias {
            Some(alias) => vec![alias.name.clone()],
            None => name
                .into_iter()
                .map(|part| Ident::with_quote('"', part))
                .collect(),
        };
        let columns = columns
            .into_iter()
            .map(|name| {
                let mut ids = qualifier.clone();
                ids.push(Ident::with_quote('"', &name));
                Column {
                    name,
                    expr: (!qualifier.is_empty()).then_some(Expr::CompoundIdentifier(ids)),
                }
            })
            .collect();
        sources.push(Source { qualifier, columns });
        Some(())
    }
}

/// The columns that the list of `alias` names, if it has one.
fn listed(alias: &TableAlias) -> Option<Vec<String>> {
    let list = &alias.columns;
    (!list.is_empty()).then(|| list.iter().map(|c| c.name.value.clone()).collect())
}

fn is_wildcard(item: &SelectItem) -> bool {
    matches!(
        item,
        SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..)
    )
}

/// Whether `item` is a wildcard with a REPLACE, which isn't written out.
fn replaces(item: &SelectItem) -> bool {
    matches!(
        item,
        SelectItem::Wildcard(options) | SelectItem::QualifiedWildcard(_, options)
            if options.opt_replace.is_some()
    )
}

/// Whether `select` is one wildcard over one table or subquery, which has no
/// repeats in the engine. A subquery that is still without an alias might.
fn is_one_source(select: &Select) -> bool {
    matches!(
        (select.projection.as_slice(), select.from.as_slice()),
        ([_], [from]) if from.joins.is_empty()
            && !matches!(
                from.relation,
                TableFactor::NestedJoin { .. } | TableFactor::Derived { alias: None, .. }
            )
    )
}

fn distinct<'c>(columns: impl IntoIterator<Item = &'c Column>) -> bool {
    let mut seen = BTreeSet::new();
    columns.into_iter().all(|column| seen.insert(&column.name))
}

/// The columns of a wildcard with `options`; none when they need more than
/// the names.
fn apply(columns: Vec<Column>, options: &WildcardAdditionalOptions) -> Option<Vec<Column>> {
    if options.opt_ilike.is_some()
        || options.opt_except.is_some()
        || options.opt_rename.is_some()
        || options.opt_alias.is_some()
    {
        return None;
    }
    let excluded = match &options.opt_exclude {
        Some(ExcludeSelectItem::Single(name)) => std::slice::from_ref(name),
        Some(ExcludeSelectItem::Multiple(names)) => names,
        None => &[],
    };
    let excluded: BTreeSet<String> = excluded.iter().filter_map(|n| parts(n).pop()).collect();
    // Excluding a repeated name is an error, which needs the EXCLUDE.
    let mut found = BTreeSet::new();
    if columns
        .iter()
        .map(|column| column_name(&column.name))
        .any(|name| excluded.contains(name) && !found.insert(name))
    {
        return None;
    }
    Some(
        columns
            .into_iter()
            .filter(|column| !excluded.contains(&column.name))
            .map(|column| Column {
                // The new values of a REPLACE aren't looked at.
                expr: column.expr.filter(|_| options.opt_replace.is_none()),
                ..column
            })
            .collect(),
    )
}

/// Whether `name`, that of a table in the engine, was made up here.
#[must_use]
pub fn is_hidden_alias(name: &str) -> bool {
    name.starts_with(HIDDEN)
}

/// `text`, a message of the engine, without the aliases that subqueries got
/// here: a column of such a subquery has no qualifier.
#[must_use]
pub fn without_hidden(text: &str) -> String {
    let mut out = text.to_string();
    // As they are, and as Rust's debug format writes them.
    for hidden in [HIDDEN, "\\u{1f}q"] {
        while let Some(at) = out.find(hidden) {
            let digits =
                |s: &str| s.len() - s.trim_start_matches(|c: char| c.is_ascii_digit()).len();
            let mut end = at + hidden.len();
            end += digits(&out[end..]);
            let mut start = at;
            // The quotes go only with the dot, which leaves `table: ""` readable.
            if out[..start].ends_with('"') && out[end..].starts_with("\".") {
                start -= 1;
                end += 2;
            } else if out[end..].starts_with('.') {
                end += 1;
            }
            out.replace_range(start..end, "");
        }
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use sqlparser::ast::Statement;
    use sqlparser::dialect::SnowflakeDialect;
    use sqlparser::parser::Parser;

    use snowmock_core::SfResult;

    use super::without_hidden;
    use crate::{ObjName, SqlQuery};

    fn parsed(sql: &str) -> SqlQuery {
        let Statement::Query(query) = Parser::parse_sql(&SnowflakeDialect {}, sql)
            .unwrap()
            .remove(0)
        else {
            panic!("{sql}")
        };
        SqlQuery::new(*query, sql)
    }

    fn rendered(sql: &str) -> SfResult<String> {
        parsed(sql).render_checked(&ObjName::clone, &|table| match table.last()?.as_str() {
            "A" => Some(vec!["ID".into(), "X".into()]),
            "B" => Some(vec!["ID".into(), "Y".into()]),
            _ => None,
        })
    }

    fn engine(sql: &str) -> String {
        rendered(sql)
            .unwrap()
            .replace('"', "")
            .replace('\u{1f}', "~")
    }

    #[test]
    fn subqueries_without_an_alias_get_a_hidden_one() {
        for (sql, want) in [
            (
                "select id from (select id from a)",
                "SELECT ID AS ID FROM (SELECT ID AS ID FROM A) AS ~q1",
            ),
            (
                "select * from (select * from (select id from a)), (select id from b)",
                "SELECT * FROM (SELECT * FROM (SELECT ID AS ID FROM A) AS ~q1) AS ~q2, \
                 (SELECT ID AS ID FROM B) AS ~q3",
            ),
            (
                "select 1 as c from b where exists (select 1 as c from (select id from a) where id = b.id)",
                "SELECT 1 AS C FROM B WHERE EXISTS (SELECT 1 AS C FROM \
                 (SELECT ID AS ID FROM A) AS ~q1 WHERE ID = B.ID)",
            ),
            (
                "with w as (select id from (select id from a)) select id from w, lateral (select 1 as c)",
                "WITH W AS (SELECT ID AS ID FROM (SELECT ID AS ID FROM A) AS ~q1) \
                 SELECT ID AS ID FROM W, LATERAL (SELECT 1 AS C) AS ~q2",
            ),
        ] {
            assert_eq!(engine(sql), want, "{sql}");
        }
    }

    #[test]
    fn other_sources_keep_their_names() {
        for (sql, want) in [
            (
                "select id from (select id from a) q",
                "SELECT ID AS ID FROM (SELECT ID AS ID FROM A) Q",
            ),
            (
                "select a.id from (a join b on a.id = b.id)",
                "SELECT A.ID AS ID FROM (A JOIN B ON A.ID = B.ID)",
            ),
            (
                "select column1 from (values (1))",
                "SELECT COLUMN1 AS COLUMN1 FROM (VALUES (1)) AS $VALUES1 (COLUMN1)",
            ),
        ] {
            assert_eq!(engine(sql), want, "{sql}");
        }
    }

    /// Each `WITH` query has twice the columns of the one before it.
    #[test]
    fn too_many_columns_are_an_error() {
        let doubled = |levels: usize, sources: &str| {
            let mut sql = "with w0 as (select * from a, b)".to_string();
            for n in 1..=levels {
                let sources = sources.replace('#', &(n - 1).to_string());
                sql.extend([format!(", w{n} as (select * from {sources})")]);
            }
            sql + &format!(" select 1 as c from w{levels}")
        };
        let sources = "w# p, w# q";
        assert!(rendered(&doubled(10, sources)).is_ok());
        for sql in [
            doubled(40, sources),
            doubled(40, "(select * from w#), w#"),
            // One SELECT that reads much more than those before it.
            doubled(9, sources) + &format!(", (select * from w9 {})", ", w9".repeat(900)),
        ] {
            let error = rendered(&sql).unwrap_err();
            assert_eq!(error.code, "SNOWMOCK-0001");
            assert!(
                error.message.contains("name so many columns"),
                "{}",
                error.message
            );
        }
    }

    #[test]
    fn a_wildcard_that_may_be_written_out_is_counted() {
        for (sql, want) in [
            ("select * from a, b", 0),
            ("select * from (select * from a)", 0),
            ("select 1 as c from (select x from a, b) q", 0),
            ("select * from (select * from a, b)", 40),
            ("with w as (select *, 1 as id from a) select x from w", 20),
            ("select * exclude id from a", 10),
        ] {
            assert_eq!(parsed(sql).written_columns(10), want, "{sql}");
        }
    }

    #[test]
    fn a_wildcard_that_repeats_a_name_is_written_out() {
        for (sql, want) in [
            (
                "select * from (select * from a, b)",
                "SELECT * FROM (SELECT A.ID AS ID, A.X AS X, B.ID AS ID~2, B.Y AS Y FROM A, B) AS ~q1",
            ),
            (
                "select * from (select t.*, x as y, * from (b t join (select x from a) on true))",
                "SELECT * FROM (SELECT T.ID AS ID, T.Y AS Y, X AS Y~2, T.ID AS ID~2, T.Y AS Y~3, ~q1.X AS X \
                 FROM (B T JOIN (SELECT X AS X FROM A) AS ~q1 ON true)) AS ~q2",
            ),
            (
                "with w as (select * from a, b) select * from (select * from w, a) q",
                "WITH W AS (SELECT A.ID AS ID, A.X AS X, B.ID AS ID~2, B.Y AS Y FROM A, B) \
                 SELECT * FROM (SELECT W.ID AS ID, W.X AS X, W.ID~2 AS ID~2, W.Y AS Y, \
                 A.ID AS ID~3, A.X AS X~2 FROM W, A) Q",
            ),
            // In the outermost SELECT only beside another repeat of that name.
            (
                "select q.*, a.*, b.* from (select * from a, b) q, a, b",
                "SELECT Q.ID AS ID, Q.X AS X, Q.ID~2 AS ID~2, Q.Y AS Y, A.ID AS ID~3, A.X AS X~2, \
                 B.ID AS ID~4, B.Y AS Y~2 FROM \
                 (SELECT A.ID AS ID, A.X AS X, B.ID AS ID~2, B.Y AS Y FROM A, B) Q, A, B",
            ),
            (
                "select * from (select * from a, b) q, b",
                "SELECT * FROM (SELECT A.ID AS ID, A.X AS X, B.ID AS ID~2, B.Y AS Y FROM A, B) Q, B",
            ),
            // Not when the names differ.
            (
                "select * from (select * exclude id from a, (select y from b) q)",
                "SELECT * FROM (SELECT * EXCLUDE ID FROM A, (SELECT Y AS Y FROM B) Q) AS ~q1",
            ),
            (
                "select * from (with w as (select x from a) select * from w) q, \
                 ((with w as (select * from a, b) select * from w)) r",
                "SELECT * FROM (WITH W AS (SELECT X AS X FROM A) SELECT * FROM W) Q, \
                 ((WITH W AS (SELECT A.ID AS ID, A.X AS X, B.ID AS ID~2, B.Y AS Y FROM A, B) \
                 SELECT * FROM W)) R",
            ),
            // The nearest CTE of a name is the one that is read.
            (
                "with w as (select id from a) select * from \
                 (with w as (select y from b), v as (select * from w, a) select * from v, w) q, w",
                "WITH W AS (SELECT ID AS ID FROM A) SELECT * FROM \
                 (WITH W AS (SELECT Y AS Y FROM B), V AS (SELECT * FROM W, A) \
                 SELECT V.Y AS Y, V.ID AS ID, V.X AS X, W.Y AS Y~2 FROM V, W) Q, W",
            ),
            // Nor without knowing the columns: no alias, as the engine would
            // give the repeats other names.
            (
                "select * from (select * from a, c)",
                "SELECT * FROM (SELECT * FROM A, C)",
            ),
            (
                "select * from (select * from (select * replace (0 as x) from a, b))",
                "SELECT * FROM (SELECT * FROM (SELECT * REPLACE (0 AS x) FROM A, B))",
            ),
            (
                "select * from (select * from c)",
                "SELECT * FROM (SELECT * FROM C) AS ~q1",
            ),
        ] {
            assert_eq!(engine(sql), want, "{sql}");
        }
    }

    #[test]
    fn messages_dont_show_the_alias() {
        for (text, want) in [
            ("column \"\u{1f}q1\".\"X\" must", "column \"X\" must"),
            ("column \"\u{1f}q12.X\" must", "column \"X\" must"),
            ("f(\u{1f}q1.X, \u{1f}q2.Y)", "f(X, Y)"),
            ("Bare { table: \"\\u{1f}q1\" }", "Bare { table: \"\" }"),
            ("Q.ID\u{1f}2", "Q.ID\u{1f}2"),
        ] {
            assert_eq!(without_hidden(text), want);
        }
    }
}
