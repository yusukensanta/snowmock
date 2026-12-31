//! Subqueries in FROM without an alias (#362).
//!
//! In Snowflake nothing outside such a subquery sees the tables inside it:
//! `a.id` beside `(SELECT id FROM a)` is the `a` of a query further out, or an
//! invalid identifier. The engine only hides them behind an alias, so each of
//! these subqueries gets one that nobody writes. [`without_hidden`] takes it
//! out of the engine's messages.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;

use crate::walk::VisitMut;
use sqlparser::ast::{
    ExcludeSelectItem, Expr, Ident, JoinOperator, Query, Select, SelectItem,
    SelectItemQualifiedWildcardKind, SetExpr, TableAlias, TableFactor, TableWithJoins, VisitorMut,
    WildcardAdditionalOptions,
};

use snowmock_core::{SfError, SfResult};

use crate::ctes::Ctes;
use crate::limits::{self, Budget, Planned};
use crate::query::{ColumnsOf, column_name, names_of_both, number_repeats, parts, repeat_name};
use crate::using::merges;

/// Starts a made-up alias; a number follows. A column's repeat has the number
/// right after U+001F ([`crate::column_name`]).
pub(crate) const HIDDEN: &str = "\u{1f}q";

/// The `n`th alias that `using.rs` makes up, which none here is.
pub(crate) fn made_up_alias(n: usize) -> String {
    format!("{HIDDEN}0{n}")
}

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
/// Not supported when the columns are too many for `budget`.
pub(crate) fn hide_inner_names(
    query: &mut Query,
    columns: &ColumnsOf<'_>,
    budget: &Budget,
) -> SfResult<()> {
    let mut hide = Hide {
        columns,
        ctes: Ctes::new(),
        planned: Vec::new(),
        targets: BTreeSet::new(),
        given: BTreeMap::new(),
        seen: 0,
        budget,
    };
    if let ControlFlow::Break(error) = VisitMut::visit(query, &mut hide) {
        return Err(error);
    }
    if budget.has_repeats() {
        limits::check(query)?;
    }
    Ok(())
}

/// A column that a SELECT list or a FROM gives.
struct Column {
    /// Its name in the engine.
    name: String,
    /// The source whose column it is, when its value can be written: many more columns are
    /// looked at than are written out.
    source: Option<usize>,
}

/// A table or subquery of a FROM: what it can be called, and its columns.
struct Source {
    qualifier: Vec<Ident>,
    /// Their engine names.
    columns: Vec<String>,
}

impl Source {
    /// Its columns, when it is the source with this number.
    fn numbered(&self, number: usize) -> impl Iterator<Item = Column> {
        let source = (!self.qualifier.is_empty()).then_some(number);
        self.columns.iter().map(move |name| Column {
            name: name.clone(),
            source,
        })
    }

    fn value(&self, column: &str) -> Expr {
        let mut ids = self.qualifier.clone();
        ids.push(Ident::with_quote('"', column));
        Expr::CompoundIdentifier(ids)
    }
}

/// The sources of a FROM, and the columns that each item of a SELECT list over it gives.
struct Lists {
    sources: Vec<Source>,
    items: Vec<Vec<Column>>,
}

struct Hide<'a> {
    columns: &'a ColumnsOf<'a>,
    ctes: Ctes<Known>,
    /// For each query around the current place.
    planned: Vec<Planned>,
    /// The CTEs and the subqueries of a FROM, down to the parts of a set
    /// operation in parentheses: what [`Hide::write_out`] is for.
    targets: BTreeSet<*const Query>,
    /// What each of them gives. It is found out while the visitor is there, as
    /// the CTEs inside it aren't known outside.
    given: BTreeMap<*const Query, Given>,
    seen: usize,
    /// The columns looked at so far, and those written out. When they are too many, nothing
    /// more is, and it fails.
    budget: &'a Budget,
}

/// What is known about a CTE.
#[derive(Default)]
struct Known {
    columns: Option<Vec<String>>,
    planned: Planned,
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
        self.ctes.enter(query, |_| Known::default());
        self.planned.push(Planned {
            repeated: 0,
            expanded: repeats_beside_wildcards(&query.body),
        });
        let with = query.with.iter();
        for cte in with.flat_map(|with| &with.cte_tables) {
            self.targets.insert(std::ptr::from_ref(&*cte.query));
        }
        ControlFlow::Continue(())
    }

    // The subqueries inside it have their aliases by now.
    fn post_visit_query(&mut self, query: &mut Query) -> ControlFlow<SfError> {
        if let Err(error) = self.hidden_columns(&mut query.body) {
            return ControlFlow::Break(error);
        }
        if let Some(name) = self.repeat_over_hierarchy(&query.body) {
            return ControlFlow::Break(crate::ddl::duplicate_column(&name));
        }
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
        let planned = self.planned.pop().unwrap_or_default();
        // The outermost query's: its columns name the statement's.
        if self.planned.is_empty() {
            self.name_set_operation(&mut query.body);
        }
        self.budget.plans(planned);
        if let Err(error) = self.budget.check() {
            return ControlFlow::Break(error);
        }
        if let Some(cte) = self.ctes.leave(query) {
            let given = || self.given.get(&id)?.columns.clone();
            cte.known = Known {
                columns: listed(&cte.alias).or_else(given),
                planned,
            };
        } else {
            self.plan(planned);
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &mut TableFactor) -> ControlFlow<SfError> {
        match factor {
            TableFactor::Derived { subquery, .. } => {
                self.targets.insert(std::ptr::from_ref(&**subquery));
            }
            TableFactor::Table { name, .. } => {
                if let [one] = parts(name).as_slice()
                    && let Some(cte) = self.ctes.get(one)
                {
                    self.plan(cte.planned);
                }
            }
            _ => {}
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
            && let Some(cte) = self.ctes.get(one)
        {
            return cte.columns.clone();
        }
        (self.columns)(name)
    }

    /// Adds `more` to the columns of the current query.
    fn plan(&mut self, more: Planned) {
        if let Some(planned) = self.planned.last_mut() {
            planned.repeated = planned.repeated.saturating_add(more.repeated);
            planned.expanded = planned.expanded.saturating_add(more.expanded);
        }
    }

    /// Counts `more` columns before they are copied. `None` when they are too many.
    fn reads(&self, more: usize) -> Option<()> {
        self.budget.reads(more).then_some(())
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

    /// The engine calls the second `id` of a wildcard in a set operation `id_1`
    /// (#391). The names are those of its leftmost SELECT, so that one is
    /// written out. A wildcard with options stays, as the engine checks them.
    fn name_set_operation(&mut self, body: &mut SetExpr) {
        if let SetExpr::SetOperation { left, .. } = body {
            self.name_leftmost(left);
        }
    }

    fn name_leftmost(&mut self, body: &mut SetExpr) {
        match body {
            SetExpr::SetOperation { left, .. } => self.name_leftmost(left),
            // In parentheses.
            SetExpr::Query(query) if query.with.is_none() => self.name_leftmost(&mut query.body),
            SetExpr::Select(select) if !select.projection.iter().any(has_options) => {
                self.write_out(body);
            }
            _ => {}
        }
    }

    /// Fails for a name in the `WHERE` of a hierarchy that is a column of its
    /// table and of an item of its list, and gives the others their name back.
    fn hidden_columns(&self, body: &mut SetExpr) -> SfResult<()> {
        let select = match body {
            SetExpr::Select(select) => select,
            SetExpr::SetOperation { left, right, .. } => {
                self.hidden_columns(left)?;
                return self.hidden_columns(right);
            }
            _ => return Ok(()),
        };
        let [
            TableWithJoins {
                relation: TableFactor::Table { name, .. },
                ..
            },
        ] = select.from.as_slice()
        else {
            return Ok(());
        };
        let name = parts(name);
        if !matches!(name.as_slice(), [name] if crate::connect_by::is_any_recursion(name)) {
            return Ok(());
        }
        let columns = self.table(&name);
        let Some(selection) = &mut select.selection else {
            return Ok(());
        };
        let mut failed = None;
        let _ = crate::walk::visit_expressions_mut(selection, |expr| {
            let id = match expr {
                Expr::Identifier(id) => Some(id),
                Expr::CompoundIdentifier(parts) => parts.last_mut(),
                _ => None,
            };
            let Some(id) = id else {
                return ControlFlow::Continue(());
            };
            let prefix = crate::connect_by::HIDDEN_COLUMN;
            let Some(name) = id.value.strip_prefix(prefix).map(str::to_string) else {
                return ControlFlow::Continue(());
            };
            match &columns {
                Some(columns) if !columns.iter().any(|c| column_name(c) == name) => {
                    id.value = name;
                    return ControlFlow::Continue(());
                }
                Some(_) => failed = Some(crate::ddl::duplicate_column(&name)),
                None => {
                    failed = Some(SfError::not_supported(
                        "CONNECT BY with this name in WHERE, over columns that aren't known",
                    ));
                }
            }
            ControlFlow::Break(())
        });
        failed.map_or(Ok(()), Err)
    }

    /// The name that two columns of a query with `CONNECT BY` have, which
    /// Snowflake refuses there (recorded 2026-12-28). `connect_by.rs` has made
    /// it a query over the recursion, which has another name when the list has
    /// an aggregate, as names may repeat then.
    fn repeat_over_hierarchy(&self, body: &SetExpr) -> Option<String> {
        let select = match body {
            SetExpr::Select(select) => select,
            // A branch in parentheses is a query, which is checked on its own.
            SetExpr::SetOperation { left, right, .. } => {
                return self
                    .repeat_over_hierarchy(left)
                    .or_else(|| self.repeat_over_hierarchy(right));
            }
            _ => return None,
        };
        let [TableWithJoins { relation, joins }] = select.from.as_slice() else {
            return None;
        };
        let TableFactor::Table { name, .. } = relation else {
            return None;
        };
        let recursion = matches!(parts(name).as_slice(), [name]
            if crate::connect_by::is_recursion(name));
        if !joins.is_empty() || !recursion {
            return None;
        }
        let mut seen = BTreeSet::new();
        self.lists(select)?
            .items
            .iter()
            .flatten()
            .map(|column| column_name(&column.name).to_string())
            .find(|name| !seen.insert(name.clone()))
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
                let items = select.projection.iter().zip(lists.items);
                items
                    .filter(|(item, _)| is_wildcard(item))
                    .any(|(_, list)| list.iter().any(|c| aliases.contains(c.name.as_str())))
            })
    }

    /// Writes out the wildcards of each SELECT in `body` that repeats a name.
    /// False when one might and its columns aren't known.
    fn write_out(&mut self, body: &mut SetExpr) -> bool {
        match body {
            SetExpr::Select(select) => {
                if !select.projection.iter().any(is_wildcard) || is_one_source(select) {
                    return true;
                }
                let Some(lists) = self.lists(select) else {
                    return false;
                };
                if distinct(lists.items.iter().flatten()) {
                    return true;
                }
                let columns = lists.items.iter().map(Vec::len).sum();
                self.plan(Planned {
                    repeated: columns,
                    expanded: columns,
                });
                if !self.budget.repeats(columns) {
                    return false;
                }
                let mut items = Vec::new();
                for (item, list) in select.projection.iter().zip(lists.items) {
                    if !is_wildcard(item) {
                        items.push(item.clone());
                        continue;
                    }
                    for column in list {
                        let Some(source) = column.source else {
                            return false;
                        };
                        items.push(SelectItem::ExprWithAlias {
                            expr: lists.sources[source].value(&column.name),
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
                let items = self.lists(select)?.items;
                let list: Vec<Column> = items.into_iter().flatten().collect();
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
            SetExpr::SetOperation {
                left,
                right,
                set_quantifier,
                ..
            } => names_of_both(*set_quantifier, self.output(left)?, || self.output(right)),
            SetExpr::Query(query) => self.columns_of(query),
            _ => None,
        }
    }

    /// The columns that each item of a SELECT list gives.
    fn lists(&self, select: &Select) -> Option<Lists> {
        let mut sources = Vec::new();
        if select.projection.iter().any(is_wildcard) {
            for tables in &select.from {
                self.tables(tables, &mut sources)?;
            }
        }
        let items = select
            .projection
            .iter()
            .map(|item| match item {
                SelectItem::ExprWithAlias { alias, .. } => Some(vec![Column {
                    name: alias.value.clone(),
                    source: None,
                }]),
                SelectItem::Wildcard(options) => {
                    self.reads(sources.iter().map(|s| s.columns.len()).sum())?;
                    let all = sources.iter().enumerate().flat_map(|(n, s)| s.numbered(n));
                    apply(all.collect(), options)
                }
                SelectItem::QualifiedWildcard(
                    SelectItemQualifiedWildcardKind::ObjectName(name),
                    options,
                ) => {
                    let written = parts(name);
                    let mut named = sources.iter().enumerate().filter(|(_, source)| {
                        let name: Vec<_> = source.qualifier.iter().map(|q| &q.value).collect();
                        name.ends_with(&written.iter().collect::<Vec<_>>())
                    });
                    match (named.next(), named.next()) {
                        (Some((n, source)), None) => {
                            self.reads(source.columns.len())?;
                            apply(source.numbered(n).collect(), options)
                        }
                        _ => None,
                    }
                }
                _ => None,
            })
            .collect::<Option<_>>()?;
        Some(Lists { sources, items })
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
        sources.push(Source { qualifier, columns });
        Some(())
    }
}

/// The columns that the list of `alias` names, if it has one.
fn listed(alias: &TableAlias) -> Option<Vec<String>> {
    let list = &alias.columns;
    (!list.is_empty()).then(|| list.iter().map(|c| c.name.value.clone()).collect())
}

/// The columns of each SELECT in `body` that repeats a name and has no wildcard: before this
/// pass `QualifyWildcards` has written out those that it could.
fn repeats_beside_wildcards(body: &SetExpr) -> usize {
    match body {
        SetExpr::Select(select) => {
            let repeats = |item: &SelectItem| {
                matches!(item, SelectItem::ExprWithAlias { alias, .. }
                    if column_name(&alias.value) != alias.value)
            };
            let items = &select.projection;
            if items.iter().any(repeats) && !items.iter().any(is_wildcard) {
                items.len()
            } else {
                0
            }
        }
        SetExpr::SetOperation { left, right, .. } => {
            repeats_beside_wildcards(left) + repeats_beside_wildcards(right)
        }
        _ => 0,
    }
}

fn is_wildcard(item: &SelectItem) -> bool {
    matches!(
        item,
        SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..)
    )
}

fn has_options(item: &SelectItem) -> bool {
    matches!(
        item,
        SelectItem::Wildcard(options) | SelectItem::QualifiedWildcard(_, options)
            if *options != WildcardAdditionalOptions::default()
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
                source: column.source.filter(|_| options.opt_replace.is_none()),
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
    // A `WITH` query keeps its name before what marks it.
    for mark in [crate::cte_names::MARK, "\\u{1f}w"] {
        while let Some(at) = out.find(mark) {
            let rest = &out[at + mark.len()..];
            let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
            out.replace_range(at..at + mark.len() + digits, "");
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
                "SELECT snowmock_digits(1, 1) AS C FROM B WHERE EXISTS (SELECT snowmock_digits(1, 1) AS C FROM \
                 (SELECT ID AS ID FROM A) AS ~q1 WHERE ID = B.ID)",
            ),
            (
                "with w as (select id from (select id from a)) select id from w, lateral (select 1 as c)",
                "WITH W AS (SELECT ID AS ID FROM (SELECT ID AS ID FROM A) AS ~q1) \
                 SELECT ID AS ID FROM W, LATERAL (SELECT snowmock_digits(1, 1) AS C) AS ~q2",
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
                "SELECT COLUMN1 AS COLUMN1 FROM (VALUES (snowmock_digits(1, 1))) AS $VALUES1 (COLUMN1)",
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
        assert!(rendered(&doubled(8, sources)).is_ok());
        for sql in [
            // 4,088 columns are written out, but the engine plans 18,432.
            doubled(9, sources),
            doubled(40, sources),
            doubled(40, "(select * from w#), w#"),
            // One SELECT that reads much more than those before it.
            doubled(8, sources) + &format!(", (select * from w8 {})", ", w8".repeat(900)),
        ] {
            let error = rendered(&sql).unwrap_err();
            assert_eq!(error.code, "SNOWMOCK-0001");
            assert!(
                error.message.contains("have so many columns"),
                "{}",
                error.message
            );
        }
    }

    /// `WIDE` has 300 columns and `SMALL` has 3.
    fn wide(table: &[String]) -> Option<Vec<String>> {
        let columns = match table.last()?.as_str() {
            "WIDE" => 300,
            "SMALL" => 3,
            _ => return None,
        };
        Some((0..columns).map(|n| format!("C{n}")).collect())
    }

    /// What a statement that isn't large is rendered as.
    fn short(sql: &str) -> Option<String> {
        let widest = if sql.contains("wide") { 300 } else { 3 };
        parsed(sql)
            .render_short(&ObjName::clone, &wide, widest)
            .unwrap()
    }

    /// The columns that are written out in `rendered`, all of which have an alias.
    fn written_out(sql: &str, rendered: &str) -> usize {
        rendered.matches(" AS ").count() - sql.matches(" as ").count()
    }

    /// `WITH` queries that each read the one before twice.
    fn doubled(first: &str, levels: usize) -> String {
        let mut sql = format!("with w0 as ({first})");
        for n in 1..=levels {
            let last = n - 1;
            sql.extend([format!(", w{n} as (select * from w{last} p, w{last} q)")]);
        }
        sql + &format!(" select 1 as c from w{levels}")
    }

    #[test]
    fn a_statement_written_out_to_many_columns_is_not_short() {
        for sql in [
            "select * from (select * from wide a, wide b)",
            "select * from (select * from (wide a join wide b on true))",
            "select * from (select * from ((wide a join small s on true) join wide b on true))",
            "select * from (select a.*, a.* from wide a)",
            "select a.*, a.* from wide a",
            "with w as (select * from (wide a join wide b on true)) select 1 as c from w",
            "select * from (select * from small union all select * from wide a, wide b)",
            "select * from ((select * from wide a, wide b) union all select * from small)",
            "select * from (select * exclude c1 from (select * from wide a, small b))
             union all select * from (select * from wide a, small b)",
            "select * rename c1 as c0 from wide
             union all select * rename c1 as c0 from wide",
            "select * from (select * replace (1 as c1) from (select a.*, a.* from wide a) q)",
            &doubled("select * from small", 8),
            &doubled("select 1 as a, 2 as b", 9),
            // 252 columns are written out, and 768 are planned.
            &doubled("select 1 as a, 2 as b", 6),
            &doubled("select * from (small a join small b on true)", 7),
            &(doubled("select 1 as a, 2 as b", 9) + " x join w9 y using (a)"),
        ] {
            assert_eq!(short(sql), None, "{sql}");
        }
    }

    /// Whether `sql` is short, when the size of its tables isn't used to estimate that.
    fn counted_short(sql: &str) -> bool {
        let short = parsed(sql).render_short(&ObjName::clone, &wide, 0);
        short.unwrap().is_some()
    }

    /// They count for whether it is short, but only repeated names have a limit.
    #[test]
    fn columns_written_out_for_a_rename_are_not_limited() {
        let renamed = "select * rename c1 as k from wide";
        assert!(counted_short(renamed));
        for sql in [
            format!("{renamed} union all {renamed}"),
            format!("{renamed} union all select *, 1 as c1 from wide"),
        ] {
            assert!(!counted_short(&sql), "{sql}");
        }
        let many = |select: &str| {
            let selects = vec![select; 50].join(" union all ");
            rendered_wide(&format!("select 1 as c from ({selects})"))
        };
        assert!(many(renamed).is_ok());
        assert_eq!(
            many("select *, 1 as c1 from wide").unwrap_err().code,
            "SNOWMOCK-0001"
        );
    }

    /// The columns of W0 are written out before the CTEs that read it are looked at.
    #[test]
    fn a_repeat_beside_a_wildcard_counts_as_often_as_it_is_read() {
        let doubled = |levels: usize| {
            let mut sql = "with w0 as (select *, 1 as c1 from wide)".to_string();
            for n in 1..=levels {
                let last = format!("select * from w{}", n - 1);
                sql.extend([format!(", w{n} as ({last} union all {last})")]);
            }
            sql + &format!(" select 1 as c from w{levels}")
        };
        assert!(counted_short(&doubled(0)));
        assert!(!counted_short(&doubled(1)));
        // 38,528 columns, but written out only once.
        assert!(rendered_wide(&doubled(7)).is_ok());
    }

    /// Each subquery reads 30,000 columns: for the names beside its wildcard, of its FROM
    /// and of the wildcard. None repeats a name.
    #[test]
    fn too_many_columns_to_look_at_are_an_error() {
        let columns: Vec<String> = (0..10_000).map(|n| format!("C{n}")).collect();
        let subqueries = |count: usize| {
            let from = vec!["(select * from huge)"; count].join(", ");
            parsed(&format!("select 1 as c from {from}"))
                .render_checked(&ObjName::clone, &|_| Some(columns.clone()))
        };
        assert!(subqueries(33).is_ok());
        let error = subqueries(34).unwrap_err();
        assert_eq!(error.code, "SNOWMOCK-0001");
        assert!(
            error.message.contains("1000000 in all"),
            "{}",
            error.message
        );
    }

    fn rendered_wide(sql: &str) -> SfResult<String> {
        parsed(sql).render_checked(&ObjName::clone, &wide)
    }

    #[test]
    fn an_ordinary_statement_over_a_wide_table_is_short() {
        let wide_nested = format!(
            "{}select * from wide{}",
            "select * from (".repeat(20),
            ")".repeat(20)
        );
        for sql in [
            "select * from wide",
            "select *, 1 as k from wide",
            "select a.*, b.c1 as k from wide a join small b on a.c1 = b.c1",
            "select * from wide a, wide b",
            "select * from (wide a join wide b on true)",
            "select * from (select * from wide) q join small s on q.c1 = s.c1",
            "select * from (select *, 1 as k from wide)",
            "with w as (select * from wide) select * from w union all select * from w",
            "select * from (select * from small a, small b)",
            &doubled("select 1 as a, 2 as b", 5),
            &wide_nested,
        ] {
            assert_eq!(
                short(sql),
                parsed(sql).render_checked(&ObjName::clone, &wide).ok(),
                "{sql}"
            );
        }
    }

    /// Every way in which the parts below fit together, three queries deep.
    #[test]
    fn no_short_statement_is_written_out_to_many_columns() {
        let tables = [
            "#",
            "# p, # q",
            "(# p join # q on true)",
            "((# p join small s on true) join # q on true)",
            "# p join small s on true",
        ];
        let lists = [
            "*",
            "*, 1 as c1",
            "p.*, p.*",
            "* exclude c2",
            "* rename c2 as c1",
        ];
        let mut layers: Vec<String> = Vec::new();
        for from in tables {
            for list in lists {
                if from != "#" || !list.contains("p.") {
                    layers.push(format!("select {list} from {from}"));
                }
            }
        }
        layers.push("select * from # union all select * from # p, # q".into());
        let (mut large, mut most) = (0, 0);
        for table in ["wide", "small", "(select 1 as c0, 2 as c1, 3 as c2)"] {
            for inner in &layers {
                for middle in &layers {
                    for outer in ["select * from #", "select * from (# p join # q on true)"] {
                        let first = inner.replace('#', table);
                        let second = middle.replace('#', "w");
                        let last = outer.replace('#', &format!("({second})"));
                        let sql = format!("with w as ({first}) {last}");
                        let query = parsed(&sql);
                        let full = query.render_checked(&ObjName::clone, &wide);
                        match query.render_short(&ObjName::clone, &wide, 0) {
                            Ok(Some(text)) => {
                                let written = written_out(&sql, &text);
                                assert!(written <= 500, "{written} columns: {sql}");
                                most = most.max(written);
                                assert_eq!(full.unwrap(), text);
                            }
                            Ok(None) => large += 1,
                            Err(error) => assert_eq!(full.unwrap_err(), error, "{sql}"),
                        }
                    }
                }
            }
        }
        assert!(large > 100 && most > 200, "{large} {most}");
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
                 (WITH W~w1 AS (SELECT Y AS Y FROM B), \
                 V AS (SELECT W.ID AS ID, A.ID AS ID~2, A.X AS X FROM W, A) \
                 SELECT V.ID AS ID, V.ID~2 AS ID~2, V.X AS X, W.ID AS ID~3 FROM V, W) Q, W",
            ),
            // Nor without knowing the columns: no alias, as the engine would
            // give the repeats other names.
            (
                "select * from (select * from a, c)",
                "SELECT * FROM (SELECT * FROM A, C)",
            ),
            // `using.rs` has written this one out.
            (
                "select * from (select * from (select * replace (0 as x) from a, b))",
                "SELECT * FROM (SELECT ~q01.ID AS ID, ~q01.X AS X, ~q01.ID~2 AS ID~2, \
                 ~q01.Y AS Y FROM (SELECT A.ID AS ID, snowmock_digits(0, 1) AS X, B.ID AS ID~2, B.Y AS Y FROM A, B) \
                 AS ~q01) AS ~q1",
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
            (
                "Recursive CTE 'a\u{1f}w1' column 1",
                "Recursive CTE 'a' column 1",
            ),
            ("value: \"A\\u{1f}w12\"", "value: \"A\""),
        ] {
            assert_eq!(without_hidden(text), want);
        }
    }
}
