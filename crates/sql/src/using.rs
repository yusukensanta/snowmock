//! The key of `JOIN … USING` and `NATURAL JOIN` (#350).
//!
//! In Snowflake the unqualified key is the first value that isn't NULL over
//! the joined tables, `a.id` is that table's own value, and `*` gives the
//! keys first. The engine keeps one side's column instead, chosen by name, so
//! the joins are rewritten before the engine sees them: `USING (id)` becomes
//! `ON a.id = b.id`, and each unqualified key and each wildcard becomes the
//! columns it stands for. Inner, left and `ASOF` joins have the left side's key
//! and right joins the right side's, as a plain column, so filters on it still
//! reach the scans; only a full join needs a `COALESCE`.
//!
//! The rewrite has to know which table gives a name. Where it doesn't (a table
//! function, for one), it fails instead of guessing.
//!
//! The options of a wildcard are applied here too, as this knows its columns: the
//! engine ignores an `ILIKE`, and a `REPLACE` of a name it doesn't find (#351). A list
//! with one of them is written out, and one with an `EXCLUDE` is checked.
//!
//! A statement without such a join or option isn't touched.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;
use std::rc::Rc;

use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{
    BinaryOperator, ExcludeSelectItem, Expr, Function, FunctionArg, FunctionArgExpr,
    FunctionArgumentList, FunctionArguments, GroupByExpr, Ident, JoinConstraint, JoinOperator,
    ObjectName, ObjectNamePart, OrderBy, Query, RenameSelectItem, Select, SelectItem,
    SelectItemQualifiedWildcardKind, SetExpr, SetOperator, Statement, TableAlias,
    TableAliasColumnDef, TableFactor, TableWithJoins, Value, Visit, VisitMut, Visitor, VisitorMut,
    WildcardAdditionalOptions, visit_expressions,
};
use sqlparser::dialect::SnowflakeDialect;
use sqlparser::parser::Parser;

use crate::ambiguous::own_alias;
use crate::limits::{self, Budget};
use crate::names::ObjName;
use crate::query::{
    ColumnsOf, HIDDEN, SqlQuery, canon_ident, column_name, is_by_name, names_of_both,
    number_repeats, parts, refers_to, repeat_name,
};
use crate::unnamed::made_up_alias;

/// Rewrites the `USING` and `NATURAL` joins of `query`, already normalised, and its
/// wildcards with `ILIKE` or `REPLACE`.
///
/// # Errors
/// `001431` for a name in a wildcard's option that isn't among its columns, `001080`
/// for a SELECT list left without any,
/// `002004` for a key that a side doesn't have, `002025` for one listed twice,
/// `002027` for an alias given to two tables, `002028` for a name that more than
/// one column could mean, and not supported where the columns that decide aren't
/// known.
pub(crate) fn rewrite(
    query: &mut Query,
    sql: &SqlQuery,
    resolve: &dyn Fn(&ObjName) -> ObjName,
    columns: &ColumnsOf<'_>,
    budget: &Budget,
) -> SfResult<()> {
    if Visit::visit(&*query, &mut FindWork).is_continue() {
        return Ok(());
    }
    let mut rewriter = Rewriter {
        sql,
        resolve,
        columns,
        empty: empty_query()?,
        ctes: Vec::new(),
        sources: Vec::new(),
        scopes: Vec::new(),
        outputs: None,
        unnamed: 0,
        names: ReadBy::Nobody,
        named: false,
        changed: false,
        equal: Vec::new(),
        budget,
    };
    let result = rewriter.query(query);
    budget.check()?;
    result?;
    limits::check(query)
}

/// Fails on a join that merges columns in the parts of `query` that aren't
/// rewritten: `LIMIT`, and the `ORDER BY` of anything but a SELECT.
fn check_clauses(query: &Query) -> SfResult<()> {
    let order_by = match &*query.body {
        SetExpr::Select(_) => &None,
        _ => &query.order_by,
    };
    if order_by.visit(&mut FindMerge).is_break()
        || query.limit_clause.visit(&mut FindMerge).is_break()
        || query.fetch.visit(&mut FindMerge).is_break()
    {
        return Err(SfError::not_supported(
            "a USING or NATURAL join in LIMIT or in the ORDER BY of a set operation",
        ));
    }
    Ok(())
}

/// The options of a wildcard.
fn options(item: &SelectItem) -> Option<&WildcardAdditionalOptions> {
    match item {
        SelectItem::Wildcard(options) | SelectItem::QualifiedWildcard(_, options) => Some(options),
        _ => None,
    }
}

/// Whether `item` is a wildcard that has to be written out, whatever its FROM.
fn is_changed(item: &SelectItem) -> bool {
    options(item).is_some_and(|o| o.opt_ilike.is_some() || o.opt_replace.is_some())
}

/// Stops at the first query that has to be rewritten.
struct FindWork;

impl Visitor for FindWork {
    type Break = ();

    fn pre_visit_select(&mut self, select: &Select) -> ControlFlow<()> {
        let excludes = |item: &SelectItem| options(item).is_some_and(|o| o.opt_exclude.is_some());
        let mut items = select.projection.iter();
        if items.any(|item| is_changed(item) || excludes(item)) {
            return ControlFlow::Break(());
        }
        FindMerge.pre_visit_select(select)
    }

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
        FindMerge.pre_visit_table_factor(factor)
    }
}

/// Stops at the first join that merges columns.
struct FindMerge;

impl Visitor for FindMerge {
    type Break = ();

    fn pre_visit_select(&mut self, select: &Select) -> ControlFlow<()> {
        if select.from.iter().any(merges) {
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
        match factor {
            TableFactor::NestedJoin {
                table_with_joins, ..
            } if merges(table_with_joins) => ControlFlow::Break(()),
            _ => ControlFlow::Continue(()),
        }
    }
}

/// The constraint of a join that can have one.
fn constraint(operator: &JoinOperator) -> Option<&JoinConstraint> {
    match operator {
        JoinOperator::Join(c)
        | JoinOperator::Inner(c)
        | JoinOperator::Left(c)
        | JoinOperator::LeftOuter(c)
        | JoinOperator::Right(c)
        | JoinOperator::RightOuter(c)
        | JoinOperator::FullOuter(c)
        | JoinOperator::CrossJoin(c)
        | JoinOperator::Semi(c)
        | JoinOperator::LeftSemi(c)
        | JoinOperator::RightSemi(c)
        | JoinOperator::Anti(c)
        | JoinOperator::LeftAnti(c)
        | JoinOperator::RightAnti(c)
        | JoinOperator::StraightJoin(c)
        | JoinOperator::AsOf { constraint: c, .. } => Some(c),
        _ => None,
    }
}

/// Whether a join of `tables`, also in parentheses, merges columns.
pub(crate) fn merges(tables: &TableWithJoins) -> bool {
    let nested = |factor: &TableFactor| matches!(factor, TableFactor::NestedJoin { table_with_joins, .. } if merges(table_with_joins));
    nested(&tables.relation)
        || tables.joins.iter().any(|join| {
            nested(&join.relation)
                || matches!(
                    constraint(&join.join_operator),
                    Some(
                        JoinConstraint::Using(_)
                            | JoinConstraint::UsingAlias(..)
                            | JoinConstraint::Natural
                    )
                )
        })
}

/// The alias of an item: every named item has one by now.
fn item_alias(item: &SelectItem) -> Option<&Ident> {
    match item {
        SelectItem::ExprWithAlias { alias, .. } => Some(alias),
        _ => None,
    }
}

/// The alias as a qualifier, empty without one.
fn alias_name(alias: Option<&TableAlias>) -> Vec<Ident> {
    alias.iter().map(|a| quoted(&a.name.value)).collect()
}

/// The name that an output column has for the SQL around its query.
fn shown(alias: &Ident) -> Ident {
    let name = column_name(&alias.value);
    if alias.value == repeat_name(name.to_string(), HIDDEN) {
        quoted(name)
    } else {
        alias.clone()
    }
}

/// The columns of a query as its alias has to name them, if
/// [`Rewriter::hide_keys`] gave any of them another name.
fn restored(body: &SetExpr) -> Option<Vec<TableAliasColumnDef>> {
    match body {
        SetExpr::Select(select) => {
            let aliases = || select.projection.iter().filter_map(item_alias);
            aliases().any(|alias| shown(alias) != *alias).then(|| {
                aliases()
                    .map(|alias| TableAliasColumnDef {
                        name: shown(alias),
                        data_type: None,
                    })
                    .collect()
            })
        }
        SetExpr::SetOperation { left, .. } => restored(left),
        SetExpr::Query(query) => restored(&query.body),
        _ => None,
    }
}

fn new_alias(name: &str) -> TableAlias {
    TableAlias {
        explicit: true,
        name: quoted(name),
        columns: Vec::new(),
        at: None,
    }
}

fn quoted(name: &str) -> Ident {
    Ident::with_quote('"', name)
}

/// `SELECT 1`: takes the place of a query while a visitor passes it, and is the
/// start of the SELECT around a subquery whose columns get their names back.
fn empty_query() -> SfResult<Query> {
    match Parser::parse_sql(&SnowflakeDialect {}, "SELECT 1")
        .ok()
        .and_then(|mut statements| statements.pop())
    {
        Some(Statement::Query(query)) => Ok(*query),
        _ => Err(SfError::internal("SELECT 1 is no query")),
    }
}

fn ambiguous(name: &str) -> SfError {
    SfError::new(
        "002028",
        "42601",
        format!("SQL compilation error:\nambiguous column name '{name}'"),
    )
}

fn invalid_key(name: &str) -> SfError {
    SfError::new(
        "002004",
        "42601",
        format!("SQL compilation error:\nInvalid identifier {name}"),
    )
}

const NOT_A_COLUMN: &str = "001431";

/// An option of a wildcard names a column that the wildcard doesn't have.
fn not_a_column(name: &str) -> SfError {
    SfError::new(
        NOT_A_COLUMN,
        "42601",
        format!("SQL compilation error:\ncolumn '{name}' does not exist"),
    )
}

fn no_columns() -> SfError {
    SfError::new(
        "001080",
        "42601",
        "SQL compilation error: error line 1 at position 0\nSELECT with no columns",
    )
}

/// `name` can't be placed because the columns of a table aren't known.
fn unknown(name: &str) -> SfError {
    SfError::not_supported(format!(
        "the column {name} over a source whose columns aren't known, in a query with a USING or NATURAL join or a wildcard with options"
    ))
}

/// A table, subquery or CTE of a FROM.
struct Source {
    /// The name that reaches it: an alias, a CTE's name or a table's full name.
    /// Empty when it can't be named.
    qualifier: Vec<Ident>,
    /// Whether `qualifier` is a table's full name.
    full: bool,
    /// Whether it is the alias written for a table or a CTE.
    aliased: bool,
    /// The engine names of its columns, when known.
    columns: Option<Rc<Vec<String>>>,
}

/// A column by its source and its engine name.
#[derive(Clone, PartialEq)]
struct Part {
    source: usize,
    column: String,
}

/// What a FROM gives, in the order of `*`.
#[derive(Clone)]
enum Entry {
    /// A column by its Snowflake name.
    Column {
        name: String,
        /// The first of these that isn't NULL is the value.
        parts: Vec<Part>,
        /// Whether a join merged it.
        key: bool,
    },
    /// The columns of a source that aren't known, less the keys taken from it.
    Rest { source: usize, less: Vec<String> },
}

/// The columns a name can mean in a FROM.
struct Found {
    columns: Vec<usize>,
    /// The entries that might give it.
    maybe: Vec<usize>,
}

fn find(entries: &[Entry], wanted: &str) -> Found {
    let mut found = Found {
        columns: Vec::new(),
        maybe: Vec::new(),
    };
    for (i, entry) in entries.iter().enumerate() {
        match entry {
            Entry::Column { name, .. } if name == wanted => found.columns.push(i),
            Entry::Rest { less, .. } if !less.iter().any(|l| l == wanted) => found.maybe.push(i),
            _ => {}
        }
    }
    found
}

/// What an expression of a SELECT can name.
#[derive(Default)]
struct Scope {
    /// What the FROM gives, in pieces that together are one scope.
    entries: Vec<Vec<Entry>>,
    /// The names the SELECT list makes up, which its other clauses can use.
    aliases: BTreeSet<String>,
}

/// The names a SELECT list gives, which `ORDER BY` reads first.
struct Outputs {
    names: BTreeSet<String>,
    /// Whether `names` is all of them.
    complete: bool,
    /// Whether the SELECT is a `SELECT DISTINCT`.
    distinct: bool,
    /// Whether it has a `GROUP BY`.
    grouped: bool,
    one_key: OneKey,
    /// The SELECT list, when the FROM merges.
    items: Vec<SelectItem>,
}

impl Outputs {
    /// The output column whose value is `expr`.
    fn of(&self, expr: &Expr) -> Option<&Ident> {
        self.items.iter().find_map(|item| match item {
            SelectItem::ExprWithAlias { expr: e, alias } if e == expr => Some(alias),
            _ => None,
        })
    }
}

/// Where in an `ORDER BY` a name stands.
#[derive(Clone, Copy, PartialEq)]
enum Place {
    /// It is all of an expression.
    Alone,
    Expression,
    /// In a call of a window function.
    Window,
}

/// Which side of a join its key comes from.
#[derive(Clone, Copy, PartialEq)]
enum Keeps {
    Left,
    Right,
    Both,
}

/// An item of an expanded wildcard.
enum Item {
    Column {
        name: String,
        /// Its name in the engine when the wildcard isn't written out.
        engine: String,
        /// Its value, unless its source can't be named.
        expr: Option<Box<Expr>>,
    },
    /// The wildcard of a source whose columns aren't known.
    Wildcard(Box<SelectItem>),
}

/// What reads the names of a query's columns, which decides how a name from
/// [`Rewriter::hide_keys`] is turned back.
#[derive(Clone, Copy, PartialEq)]
enum ReadBy {
    /// Nothing in the statement. The result's names go through [`column_name`].
    Nobody,
    /// Only the engine, which joins the sides of an `INTERSECT` or `EXCEPT` by
    /// name.
    Engine,
    /// The FROM that the query, or the CTE it defines, is in: the names can be
    /// given in its alias.
    Alias,
    /// The clause around the query. A SELECT around it gives the names, which
    /// costs an `ORDER BY` without `LIMIT`: it has no meaning in these places.
    Clause,
}

struct Rewriter<'a> {
    sql: &'a SqlQuery,
    resolve: &'a dyn Fn(&ObjName) -> ObjName,
    columns: &'a ColumnsOf<'a>,
    empty: Query,
    /// The CTEs in scope, innermost last, with their columns when known.
    ctes: Vec<(String, Option<Rc<Vec<String>>>)>,
    /// The sources of the FROMs in progress, outermost first.
    sources: Vec<Source>,
    /// The scopes around the current expression, outermost first.
    scopes: Vec<Scope>,
    /// Set while an `ORDER BY` is visited.
    outputs: Option<Outputs>,
    /// The subqueries given a made-up name so far.
    unnamed: usize,
    /// What reads the names that the next query gives.
    names: ReadBy,
    /// Whether the sources of the current FROM need a name, to write out a
    /// wildcard with.
    named: bool,
    /// Whether the wildcards of the current SELECT are written out for their options.
    changed: bool,
    /// The key columns that the inner joins of the current FROM make equal: the
    /// left side's key and the right side's column.
    equal: Vec<(Vec<Part>, Part)>,
    /// The columns that keys of full joins became so far, and the others that were named.
    /// When they are too many, nothing more is written, and the rewrite fails.
    budget: &'a Budget,
}

impl ReadBy {
    /// For a query whose alias has the column list `list`.
    fn alias(list: Option<&Rc<Vec<String>>>) -> Self {
        match list {
            Some(_) => Self::Nobody,
            None => Self::Alias,
        }
    }
}

impl Rewriter<'_> {
    /// Rewrites `query`, whose names `names` reads.
    fn subquery(&mut self, query: &mut Query, names: ReadBy) -> SfResult<Option<Rc<Vec<String>>>> {
        self.names = match names {
            ReadBy::Clause => ReadBy::Alias,
            names => names,
        };
        let columns = self.query(query)?;
        if names == ReadBy::Clause {
            self.restore_names(query);
        }
        Ok(columns)
    }

    /// Rewrites `query`; returns the engine names of its columns when known.
    fn query(&mut self, query: &mut Query) -> SfResult<Option<Rc<Vec<String>>>> {
        check_clauses(query)?;
        let names = self.names;
        let outputs = self.outputs.take();
        let (ctes, sources) = (self.ctes.len(), self.sources.len());
        if let Some(with) = &mut query.with {
            // A CTE doesn't see the query around it.
            let scopes = std::mem::take(&mut self.scopes);
            for cte in &mut with.cte_tables {
                let name = cte.alias.name.value.clone();
                let list = alias_columns(Some(&cte.alias));
                let recursive = with.recursive && refers_to(&cte.query, &cte.alias.name);
                self.names = ReadBy::alias(list.as_ref());
                let columns = if recursive {
                    self.recursive(&name, list.as_ref(), &mut cte.query)?
                } else {
                    self.query(&mut cte.query)?
                };
                if let (None, Some(names)) = (&list, restored(&cte.query.body)) {
                    cte.alias.columns = names;
                }
                self.ctes.push((name, list.or(columns)));
            }
            self.scopes = scopes;
        }
        let columns = self.body(&mut query.body, query.order_by.as_mut(), names)?;
        self.ctes.truncate(ctes);
        self.sources.truncate(sources);
        self.outputs = outputs;
        Ok(columns)
    }

    /// For `ORDER BY a.id` the engine adds `a.id` to what the SELECT gives, and
    /// refuses it beside an unqualified `id`. So a key that `order_by` reads a
    /// column of the same name with gets another name, one that
    /// [`column_name`] turns back in the result.
    fn hide_keys(&self, select: &mut Select, order_by: &mut OrderBy, read_by: ReadBy) {
        let items = &mut select.projection;
        if matches!(read_by, ReadBy::Alias | ReadBy::Clause)
            && items.iter().any(|item| item_alias(item).is_none())
        {
            // The names couldn't all be given back.
            return;
        }
        let mut sorted = Qualified {
            items: if select.distinct.is_some() {
                &[]
            } else {
                items
            },
            given: 0,
            names: BTreeSet::new(),
        };
        let _ = Visit::visit(&*order_by, &mut sorted);
        let mut names = sorted.names;
        names.retain(|name| {
            // The engine keeps `a.id AS id` as the qualified column it is.
            let refused = |item: &SelectItem| {
                matches!(item, SelectItem::ExprWithAlias { expr, alias } if alias.value == *name
                    && !matches!(expr, Expr::CompoundIdentifier(ids) if ids.last() == Some(alias)))
            };
            items.iter().any(refused) && self.merged(self.scopes.len(), name)
        });
        if names.is_empty() {
            return;
        }
        let mut given: BTreeMap<String, usize> = BTreeMap::new();
        for alias in items.iter().filter_map(item_alias) {
            *given
                .entry(column_name(&alias.value).to_string())
                .or_insert(0) += 1;
        }
        for item in items {
            if let SelectItem::ExprWithAlias { alias, .. } = item
                && names.contains(&alias.value)
            {
                alias.value = repeat_name(std::mem::take(&mut alias.value), HIDDEN);
            }
        }
        // A name given twice stays, to be reported as ambiguous.
        names.retain(|name| given.get(name) == Some(&1));
        let _ = VisitMut::visit(order_by, &mut Hide { names, queries: 0 });
    }

    /// Puts a SELECT around a query with names from `hide_keys`, which the
    /// clause around it doesn't know.
    fn restore_names(&mut self, query: &mut Query) {
        let Some(names) = restored(&query.body) else {
            return;
        };
        self.unnamed += 1;
        let mut alias = new_alias(&made_up_alias(self.unnamed));
        let projection = names
            .iter()
            .map(|column| SelectItem::ExprWithAlias {
                expr: Expr::CompoundIdentifier(vec![alias.name.clone(), column.name.clone()]),
                alias: column.name.clone(),
            })
            .collect();
        alias.columns = names;
        let inner = std::mem::replace(query, self.empty.clone());
        if let SetExpr::Select(select) = &mut *query.body {
            select.projection = projection;
            select.from = vec![TableWithJoins {
                relation: TableFactor::Derived {
                    lateral: false,
                    subquery: Box::new(inner),
                    alias: Some(alias),
                    sample: None,
                },
                joins: Vec::new(),
            }];
        }
    }

    /// Gives a subquery in FROM an alias if it needs one, for its columns or for
    /// their names from [`restored`].
    fn name_columns(
        &mut self,
        alias: &mut Option<TableAlias>,
        names: Option<Vec<TableAliasColumnDef>>,
    ) {
        if alias.is_none() && (self.named || names.is_some()) {
            self.unnamed += 1;
            *alias = Some(new_alias(&made_up_alias(self.unnamed)));
        }
        if let (Some(alias), Some(names)) = (alias, names)
            && alias.columns.is_empty()
        {
            alias.columns = names;
        }
    }

    /// A recursive CTE: its first branch gives the columns that the others read.
    fn recursive(
        &mut self,
        name: &str,
        list: Option<&Rc<Vec<String>>>,
        query: &mut Query,
    ) -> SfResult<Option<Rc<Vec<String>>>> {
        check_clauses(query)?;
        let names = self.names;
        let ctes = self.ctes.len();
        let columns = match &mut *query.body {
            SetExpr::SetOperation { left, right, .. } if query.with.is_none() => {
                let columns = self.body(left, None, names)?;
                self.ctes
                    .push((name.to_string(), list.cloned().or_else(|| columns.clone())));
                self.body(right, None, ReadBy::Nobody)?;
                columns
            }
            _ => {
                self.ctes.push((name.to_string(), list.cloned()));
                self.query(query)?
            }
        };
        self.ctes.truncate(ctes);
        Ok(columns)
    }

    /// Rewrites `body`, whose names `names` reads.
    fn body(
        &mut self,
        body: &mut SetExpr,
        order_by: Option<&mut OrderBy>,
        names: ReadBy,
    ) -> SfResult<Option<Rc<Vec<String>>>> {
        match body {
            SetExpr::Select(select) => {
                let (columns, outputs) = self.select(select, order_by.is_some(), names)?;
                if let Some(order_by) = order_by {
                    self.outputs = Some(outputs);
                    self.visit(order_by)?;
                    if let Some(mut outputs) = self.outputs.take() {
                        outputs.one_key.put(order_by)?;
                    }
                    self.hide_keys(select, order_by, names);
                }
                self.scopes.pop();
                Ok(columns.map(Rc::new))
            }
            SetExpr::SetOperation {
                op,
                left,
                right,
                set_quantifier,
            } => {
                let by_place = !is_by_name(*set_quantifier);
                let unread = match op {
                    SetOperator::Union => ReadBy::Nobody,
                    _ => ReadBy::Engine,
                };
                // The result has the names of the left side, and `BY NAME` those that
                // only the right side has too.
                let (left_names, right_names) = match (by_place, order_by) {
                    (false, _) => (ReadBy::Clause, ReadBy::Clause),
                    (true, Some(_)) => (ReadBy::Clause, unread),
                    (true, None) if names == ReadBy::Nobody => (unread, unread),
                    (true, None) => (names, unread),
                };
                let left = self.body(left, None, left_names)?;
                let right = self.body(right, None, right_names)?;
                if by_place {
                    return Ok(left);
                }
                let both = left.and_then(|left| {
                    names_of_both(*set_quantifier, left.to_vec(), || Some(right?.to_vec()))
                });
                Ok(both.map(Rc::new))
            }
            SetExpr::Query(query) => {
                if names == ReadBy::Clause || order_by.is_some() {
                    self.subquery(query, ReadBy::Clause)
                } else {
                    self.subquery(query, names)
                }
            }
            SetExpr::Values(values) => {
                self.visit(values)?;
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    /// Resolves the names in `node` and rewrites the subqueries in it, whose own
    /// names nothing reads.
    fn visit<T: VisitMut>(&mut self, node: &mut T) -> SfResult<()> {
        self.visit_as(node, ReadBy::Nobody)
    }

    fn visit_as<T: VisitMut>(&mut self, node: &mut T, read_by: ReadBy) -> SfResult<()> {
        let mut names = Names {
            rewriter: self,
            read_by,
            depth: 0,
            windows: 0,
            queries: Vec::new(),
        };
        match VisitMut::visit(node, &mut names) {
            ControlFlow::Break(e) => Err(e),
            ControlFlow::Continue(()) => Ok(()),
        }
    }

    /// Rewrites `select` and leaves its scope on the stack. Returns the engine
    /// names of its columns when known, and what `ORDER BY` can name.
    fn select(
        &mut self,
        select: &mut Select,
        ordered: bool,
        read_by: ReadBy,
    ) -> SfResult<(Option<Vec<String>>, Outputs)> {
        let mut from = std::mem::take(&mut select.from);
        let merged = from.iter().any(merges);
        let wildcard = select
            .projection
            .iter()
            .any(|item| item_alias(item).is_none());
        let changed = select.projection.iter().any(is_changed);
        let written_out = merged || changed || (wildcard && read_by != ReadBy::Nobody);
        let around = std::mem::replace(&mut self.named, written_out);
        let around_changed = std::mem::replace(&mut self.changed, changed);
        let around_equal = std::mem::take(&mut self.equal);
        let first = self.sources.len();
        let mut entries = Vec::new();
        for tables in &mut from {
            let given = self.tables(tables, merged, &mut entries)?;
            entries.push(given);
        }
        let equal = std::mem::replace(&mut self.equal, around_equal);
        self.named = around;
        self.changed = around_changed;
        let sources = first..self.sources.len();
        if merged {
            self.check_names(sources.clone())?;
        }
        let aliases = select.projection.iter().filter_map(own_alias);
        self.scopes.push(Scope {
            entries,
            aliases: aliases.collect(),
        });

        // With the FROM set aside, this reaches the select list and every clause.
        self.visit(select)?;
        let mut one_key = self.one_key(&equal);
        one_key.put(select)?;
        select.from = from;
        let grouped = !matches!(&select.group_by, GroupByExpr::Expressions(by, _) if by.is_empty());

        let names = self.expand(&mut select.projection, merged || changed, read_by, sources)?;
        // With the columns of the wildcards.
        one_key.put(&mut select.projection)?;
        let outputs = Outputs {
            distinct: select.distinct.is_some(),
            grouped,
            one_key,
            items: if merged && ordered {
                select.projection.clone()
            } else {
                Vec::new()
            },
            complete: names.is_some(),
            names: match &names {
                Some(names) => names.iter().map(|n| column_name(n).to_string()).collect(),
                None => select
                    .projection
                    .iter()
                    .filter_map(item_alias)
                    .map(|alias| column_name(&alias.value).to_string())
                    .collect(),
            },
        };
        Ok((names.map(distinct), outputs))
    }

    /// Expands the wildcards of a SELECT list that has to be written out (`write`), or
    /// that repeats a name the query around it could read: the engine has other names for
    /// the repeats in a wildcard. Returns the names the list gives, when known.
    fn expand(
        &self,
        projection: &mut Vec<SelectItem>,
        write: bool,
        read_by: ReadBy,
        sources: std::ops::Range<usize>,
    ) -> SfResult<Option<Vec<String>>> {
        // The list with its wildcards written out, or the column it can't name.
        let mut items = Ok(Vec::with_capacity(projection.len()));
        let mut names = Some(Vec::new());
        let mut wildcards = false;
        for item in projection.iter() {
            let list = match item {
                SelectItem::Wildcard(options) => Some((self.all(), options)),
                SelectItem::QualifiedWildcard(
                    SelectItemQualifiedWildcardKind::ObjectName(name),
                    options,
                ) => self
                    .named(name, sources.clone())
                    .map(|source| (self.of(source), options)),
                _ => None,
            };
            // Otherwise only the names are of interest, and options that can't be
            // applied make them unknown.
            let list = match list {
                Some((list, options)) if write => Some(apply(list, options)?),
                Some((list, options)) => match apply(list, options) {
                    Err(e) if [NOT_A_COLUMN, "002028"].contains(&&*e.code) => return Err(e),
                    applied => applied.ok(),
                },
                None => None,
            };
            let Some(list) = list else {
                match (item_alias(item), &mut names) {
                    (Some(alias), Some(names)) => names.push(alias.value.clone()),
                    _ => names = None,
                }
                if let Ok(items) = &mut items {
                    items.push(item.clone());
                }
                continue;
            };
            wildcards = true;
            self.budget.check()?;
            for column in list {
                match (&column, &mut names) {
                    (Item::Column { engine, .. }, Some(names)) => names.push(engine.clone()),
                    _ => names = None,
                }
                let written = match column {
                    Item::Column { name, expr, .. } => match expr {
                        Some(expr) => Ok(SelectItem::ExprWithAlias {
                            expr: *expr,
                            alias: quoted(&name),
                        }),
                        None => Err(name),
                    },
                    Item::Wildcard(item) => Ok(*item),
                };
                match (written, &mut items) {
                    (Ok(item), Ok(items)) => items.push(item),
                    (Err(name), Ok(_)) => items = Err(name),
                    (_, Err(_)) => {}
                }
            }
        }
        if names.as_ref().is_some_and(Vec::is_empty) {
            return Err(no_columns());
        }
        if !wildcards {
            return Ok(names);
        }
        if write {
            *projection = number_repeats(items.map_err(|name| unknown(&name))?);
        } else if read_by != ReadBy::Nobody
            && names.as_ref().is_some_and(|n| distinct(n.clone()) != *n)
        {
            match items {
                Ok(items) => *projection = number_repeats(items),
                Err(_) => return Ok(None),
            }
        }
        Ok(names)
    }

    /// Two sources by one name would make a qualified key mean either.
    fn check_names(&self, sources: std::ops::Range<usize>) -> SfResult<()> {
        let mut seen: BTreeMap<&str, &Source> = BTreeMap::new();
        for source in &self.sources[sources] {
            let Some(last) = source.qualifier.last() else {
                continue;
            };
            if let Some(other) = seen.insert(&last.value, source)
                && !(other.full && source.full && other.qualifier != source.qualifier)
            {
                if other.aliased && source.aliased {
                    return Err(SfError::new(
                        "002027",
                        "42601",
                        format!("SQL compilation error:\nduplicate alias '{}'", last.value),
                    ));
                }
                return Err(SfError::not_supported(format!(
                    "a USING or NATURAL join of two tables named {}",
                    last.value
                )));
            }
        }
        Ok(())
    }

    /// The source of the current FROM that `name.*` names.
    fn named(&self, name: &ObjectName, mut sources: std::ops::Range<usize>) -> Option<usize> {
        let written = parts(name);
        sources.find(|&i| {
            let source = &self.sources[i];
            source.qualifier.len() >= written.len()
                && source
                    .qualifier
                    .iter()
                    .rev()
                    .zip(written.iter().rev())
                    .all(|(id, part)| id.value == *part)
        })
    }

    /// The columns of `*` in the innermost scope.
    fn all(&self) -> Option<Vec<Item>> {
        self.scopes
            .last()?
            .entries
            .iter()
            .flatten()
            .map(|entry| match entry {
                Entry::Column { name, parts, .. } => {
                    let engine = match parts.as_slice() {
                        [part] => &part.column,
                        _ => name,
                    };
                    Some(Item::Column {
                        name: name.clone(),
                        engine: engine.clone(),
                        expr: self.value(parts).map(Box::new),
                    })
                }
                Entry::Rest { source, less } => self.rest(*source, less),
            })
            .collect()
    }

    /// The columns of `t.*`.
    fn of(&self, source: usize) -> Option<Vec<Item>> {
        match &self.sources[source].columns {
            Some(columns) => columns
                .iter()
                .map(|column| {
                    let part = Part {
                        source,
                        column: column.clone(),
                    };
                    Some(Item::Column {
                        name: column_name(column).to_string(),
                        engine: column.clone(),
                        expr: self.value(&[part]).map(Box::new),
                    })
                })
                .collect(),
            None => Some(vec![self.rest(source, &[])?]),
        }
    }

    fn rest(&self, source: usize, less: &[String]) -> Option<Item> {
        let qualifier = &self.sources[source].qualifier;
        if qualifier.is_empty() || !self.budget.writes(1 + less.len()) {
            return None;
        }
        let exclude = less
            .iter()
            .map(|name| ObjectName::from(vec![quoted(name)]))
            .collect::<Vec<_>>();
        Some(Item::Wildcard(Box::new(SelectItem::QualifiedWildcard(
            SelectItemQualifiedWildcardKind::ObjectName(ObjectName::from(qualifier.clone())),
            WildcardAdditionalOptions {
                opt_exclude: (!exclude.is_empty()).then_some(ExcludeSelectItem::Multiple(exclude)),
                ..WildcardAdditionalOptions::default()
            },
        ))))
    }

    /// The columns that the inner joins of `equal` replace, and by what.
    fn one_key(&self, equal: &[(Vec<Part>, Part)]) -> OneKey {
        let named = |part: &Part| {
            let ids = &self.sources[part.source].qualifier;
            let ids = ids.iter().map(|id| id.value.clone());
            ids.chain([part.column.clone()]).collect::<Vec<_>>()
        };
        let mut one_key = OneKey::default();
        for (left, right) in equal {
            // The left key can be a right column of a join in parentheses.
            let mut left = left.as_slice();
            while let [one] = left
                && let Some((further, _)) = equal.iter().find(|(_, right)| right == one)
            {
                left = further;
            }
            let Some(value) = self.value(left) else {
                continue;
            };
            one_key.keys.push((named(right), value));
            let source = &self.sources[right.source];
            let qualifier = source.qualifier.iter().map(|id| id.value.clone());
            let columns = source.columns.clone();
            one_key.tables.push((qualifier.collect(), columns));
        }
        one_key
    }

    /// Puts the left keys in `node`, a part of the FROM being rewritten.
    fn put_one_key(&self, node: &mut impl VisitMut) -> SfResult<()> {
        self.one_key(&self.equal).put(node)
    }

    /// The first of `parts` that isn't NULL. `None` when one can't be named.
    fn value(&self, parts: &[Part]) -> Option<Expr> {
        if parts.len() > 1 {
            self.budget.merges(parts.len());
        }
        if !self.budget.writes(1) {
            return None;
        }
        let mut columns = parts
            .iter()
            .map(|part| {
                let mut ids = self.sources[part.source].qualifier.clone();
                if ids.is_empty() {
                    return None;
                }
                ids.push(quoted(&part.column));
                Some(Expr::CompoundIdentifier(ids))
            })
            .collect::<Option<Vec<_>>>()?;
        if columns.len() == 1 {
            return columns.pop();
        }
        Some(Expr::Function(Function {
            name: ObjectName::from(vec![Ident::new("coalesce")]),
            uses_odbc_syntax: false,
            parameters: FunctionArguments::None,
            args: FunctionArguments::List(FunctionArgumentList {
                duplicate_treatment: None,
                args: columns
                    .into_iter()
                    .map(|column| FunctionArg::Unnamed(FunctionArgExpr::Expr(column)))
                    .collect(),
                clauses: vec![],
            }),
            filter: None,
            null_treatment: None,
            over: None,
            within_group: vec![],
        }))
    }

    /// What an unqualified name stands for, or `None` when it can stay.
    fn name(&self, name: &str, place: Place) -> SfResult<Option<Expr>> {
        let Some(outputs) = &self.outputs else {
            return self.input(name);
        };
        if outputs.names.contains(name) {
            return Ok(self.output(name, place, outputs));
        }
        if !outputs.complete && self.merged(self.scopes.len(), name) {
            return Err(unknown(name));
        }
        let key = self.input(name)?;
        // The engine sorts a `SELECT DISTINCT` by its outputs only.
        Ok(key.map(|key| match outputs.of(&key) {
            Some(alias) if outputs.distinct => Expr::Identifier(alias.clone()),
            _ => key,
        }))
    }

    /// What the name of an output column stands for in `ORDER BY`. The engine
    /// finds it by itself, but not inside an expression when it is a key too.
    fn output(&self, name: &str, place: Place, outputs: &Outputs) -> Option<Expr> {
        if place == Place::Alone || outputs.distinct {
            return None;
        }
        let key = self.input(name).ok().flatten()?;
        let mut called = outputs.items.iter().filter_map(|item| match item {
            SelectItem::ExprWithAlias { expr, alias } if column_name(&alias.value) == name => {
                Some(expr)
            }
            _ => None,
        });
        let (Some(output), None) = (called.next(), called.next()) else {
            return None;
        };
        // `SELECT a.id … ORDER BY ABS(id)` reads the output (recorded 2026-12-24).
        // A window or a grouped SELECT is left to the engine, which reads the
        // output too or fails.
        let other = place == Place::Expression
            && outputs.complete
            && !outputs.grouped
            && matches!(output, Expr::CompoundIdentifier(_));
        (*output == key || other).then(|| output.clone())
    }

    /// What an unqualified name stands for in the FROMs around it.
    fn input(&self, name: &str) -> SfResult<Option<Expr>> {
        for (depth, scope) in self.scopes.iter().enumerate().rev() {
            let mut keys = None;
            let (mut found, mut maybe) = (0, 0);
            for entries in &scope.entries {
                let here = find(entries, name);
                found += here.columns.len();
                maybe += here.maybe.len();
                for i in here.columns {
                    if let Entry::Column {
                        parts, key: true, ..
                    } = &entries[i]
                    {
                        keys = Some(parts);
                    }
                }
            }
            if let Some(parts) = keys {
                if found > 1 {
                    return Err(ambiguous(name));
                }
                if maybe > 0 {
                    return Err(unknown(name));
                }
                return self.value(parts).map(Some).ok_or_else(|| unknown(name));
            }
            if found > 0 {
                return Ok(None);
            }
            if maybe > 0 {
                return if self.merged(depth, name) {
                    Err(unknown(name))
                } else {
                    Ok(None)
                };
            }
            if scope.aliases.contains(name) {
                return Ok(None);
            }
        }
        Ok(None)
    }

    /// Whether `name` is a key in one of the outermost `depth` scopes.
    fn merged(&self, depth: usize, wanted: &str) -> bool {
        self.scopes[..depth]
            .iter()
            .flat_map(|scope| scope.entries.iter().flatten())
            .any(|entry| matches!(entry, Entry::Column { name, key: true, .. } if name == wanted))
    }

    /// Rewrites the joins of `tables`; returns what they give. `prior` is what the
    /// FROM gives before them, which a `LATERAL` subquery sees.
    fn tables(
        &mut self,
        tables: &mut TableWithJoins,
        merged: bool,
        prior: &mut Vec<Vec<Entry>>,
    ) -> SfResult<Vec<Entry>> {
        let mut left = self.factor(&mut tables.relation, merged, false, prior)?;
        for join in &mut tables.joins {
            let apply = matches!(
                join.join_operator,
                JoinOperator::CrossApply | JoinOperator::OuterApply
            );
            prior.push(left);
            let right = self.factor(&mut join.relation, merged, apply, prior);
            left = prior.pop().unwrap_or_default();
            left = self.join(&mut join.join_operator, left, right?)?;
        }
        Ok(left)
    }

    /// Runs `f` with `entries` as the innermost scope.
    fn within<T>(
        &mut self,
        entries: &mut Vec<Vec<Entry>>,
        f: impl FnOnce(&mut Self) -> SfResult<T>,
    ) -> SfResult<T> {
        self.scopes.push(Scope {
            entries: std::mem::take(entries),
            aliases: BTreeSet::new(),
        });
        let result = f(self);
        if let Some(scope) = self.scopes.pop() {
            *entries = scope.entries;
        }
        result
    }

    /// Rewrites one table, subquery or join in parentheses; returns what it
    /// gives. `merged` says whether its columns may have to be qualified.
    fn factor(
        &mut self,
        factor: &mut TableFactor,
        merged: bool,
        apply: bool,
        prior: &mut Vec<Vec<Entry>>,
    ) -> SfResult<Vec<Entry>> {
        let source = match factor {
            TableFactor::Table {
                name,
                alias,
                args: None,
                ..
            } => self.table(name, alias, merged || self.changed),
            TableFactor::Derived {
                lateral,
                subquery,
                alias,
                ..
            } => {
                self.names = ReadBy::alias(alias_columns(alias.as_ref()).as_ref());
                let columns = if *lateral || apply {
                    let columns = self.within(prior, |this| this.query(subquery))?;
                    self.put_one_key(subquery.as_mut())?;
                    columns
                } else {
                    // It sees neither its neighbours nor the outer query.
                    let scopes = std::mem::take(&mut self.scopes);
                    let columns = self.query(subquery)?;
                    self.scopes = scopes;
                    columns
                };
                self.name_columns(alias, restored(&subquery.body));
                Source {
                    qualifier: alias_name(alias.as_ref()),
                    full: false,
                    aliased: false,
                    columns: alias_columns(alias.as_ref()).or(columns),
                }
            }
            TableFactor::NestedJoin {
                table_with_joins,
                alias: None,
            } => return self.tables(table_with_joins, merged, prior),
            TableFactor::NestedJoin {
                table_with_joins,
                alias,
            } => {
                if merged {
                    // Snowflake takes no alias here (recorded 2026-12-24).
                    return Err(SfError::new(
                        "000989",
                        "42601",
                        "SQL compilation error:\n[TOK_JOIN] is not a valid FROM item",
                    ));
                }
                let first = self.sources.len();
                self.tables(table_with_joins, false, prior)?;
                self.sources.truncate(first);
                Source {
                    qualifier: alias_name(alias.as_ref()),
                    full: false,
                    aliased: false,
                    columns: None,
                }
            }
            other => {
                self.within(prior, |this| this.visit_as(other, ReadBy::Clause))?;
                self.put_one_key(other)?;
                let (alias, columns) = match other {
                    TableFactor::Table { alias, .. }
                    | TableFactor::Function { alias, .. }
                    | TableFactor::TableFunction { alias, .. } => {
                        (alias.as_ref(), alias_columns(alias.as_ref()))
                    }
                    TableFactor::UNNEST { alias, .. }
                    | TableFactor::Pivot { alias, .. }
                    | TableFactor::Unpivot { alias, .. }
                    | TableFactor::MatchRecognize { alias, .. } => (alias.as_ref(), None),
                    _ => (None, None),
                };
                Source {
                    qualifier: alias_name(alias),
                    full: false,
                    aliased: false,
                    columns,
                }
            }
        };
        let id = self.sources.len();
        let entries = match &source.columns {
            Some(columns) => columns
                .iter()
                .map(|column| Entry::Column {
                    name: column_name(column).to_string(),
                    parts: vec![Part {
                        source: id,
                        column: column.clone(),
                    }],
                    key: false,
                })
                .collect(),
            None => vec![Entry::Rest {
                source: id,
                less: Vec::new(),
            }],
        };
        self.sources.push(source);
        Ok(entries)
    }

    /// A table or a CTE.
    fn table(&self, name: &ObjectName, alias: &mut Option<TableAlias>, qualified: bool) -> Source {
        let written = parts(name);
        let aliased = alias.is_some();
        let cte = match written.as_slice() {
            [one] => self.ctes.iter().rev().find(|(cte, _)| cte == one),
            _ => None,
        };
        let (full, columns) = match cte {
            Some((cte, columns)) => {
                if qualified && alias.is_none() {
                    // The engine can't qualify the columns of a recursive CTE by
                    // its name inside the CTE itself, only by an alias (#352).
                    *alias = Some(new_alias(cte));
                }
                (None, columns.clone())
            }
            // A CTE that isn't in scope here: the engine decides.
            None if self.sql.is_cte(name) => (None, None),
            None => {
                let full = (self.resolve)(&ObjName(written.clone())).0;
                let columns = (self.columns)(&full).map(Rc::new);
                (Some(full), columns)
            }
        };
        let columns = alias_columns(alias.as_ref()).or(columns);
        if alias.is_some() {
            return Source {
                qualifier: alias_name(alias.as_ref()),
                full: false,
                aliased,
                columns,
            };
        }
        let path = full.as_ref().unwrap_or(&written);
        Source {
            qualifier: path.iter().map(|part| quoted(part)).collect(),
            full: full.is_some(),
            aliased: false,
            columns,
        }
    }

    /// Rewrites one join; returns what it gives.
    fn join(
        &mut self,
        operator: &mut JoinOperator,
        left: Vec<Entry>,
        right: Vec<Entry>,
    ) -> SfResult<Vec<Entry>> {
        let keeps = match operator {
            JoinOperator::Join(_)
            | JoinOperator::Inner(_)
            | JoinOperator::Left(_)
            | JoinOperator::LeftOuter(_)
            | JoinOperator::AsOf { .. } => Some(Keeps::Left),
            JoinOperator::Right(_) | JoinOperator::RightOuter(_) => Some(Keeps::Right),
            JoinOperator::FullOuter(_) => Some(Keeps::Both),
            _ => None,
        };
        // A semi or anti join gives one side's columns as they are.
        let only = match operator {
            JoinOperator::LeftSemi(_) | JoinOperator::LeftAnti(_) => Some(Keeps::Left),
            JoinOperator::RightSemi(_) | JoinOperator::RightAnti(_) => Some(Keeps::Right),
            _ => None,
        };
        let asof = matches!(operator, JoinOperator::AsOf { .. });
        let written = match constraint(operator) {
            Some(JoinConstraint::Using(columns)) => Some(Some(columns.clone())),
            Some(JoinConstraint::Natural) if !asof => Some(None),
            Some(JoinConstraint::UsingAlias(..)) => {
                return Err(SfError::not_supported("USING (…) AS"));
            }
            _ => None,
        };
        let Some(written) = written else {
            let mut entries = vec![left, right];
            self.within(&mut entries, |this| this.visit(operator))?;
            self.put_one_key(operator)?;
            if let Some(only) = only {
                return Ok(entries.swap_remove(usize::from(only == Keeps::Right)));
            }
            return Ok(entries.into_iter().flatten().collect());
        };
        let Some(keeps) = keeps.or(only) else {
            return Err(SfError::not_supported(
                "USING or NATURAL with this kind of join",
            ));
        };
        let keys = match written {
            Some(columns) => Self::listed(&columns)?,
            None => common(&left, &right)?,
        };
        let kept = only.map(|only| if only == Keeps::Left { &left } else { &right }.clone());
        let inner = matches!(operator, JoinOperator::Join(_) | JoinOperator::Inner(_));
        let (on, entries) = self.merge(&keys, keeps, inner, left, right)?;
        let on = JoinConstraint::On(on);
        match operator {
            JoinOperator::Join(c)
            | JoinOperator::Inner(c)
            | JoinOperator::Left(c)
            | JoinOperator::LeftOuter(c)
            | JoinOperator::Right(c)
            | JoinOperator::RightOuter(c)
            | JoinOperator::FullOuter(c)
            | JoinOperator::LeftSemi(c)
            | JoinOperator::LeftAnti(c)
            | JoinOperator::RightSemi(c)
            | JoinOperator::RightAnti(c)
            | JoinOperator::AsOf { constraint: c, .. } => *c = on,
            _ => {}
        }
        if let Some(kept) = kept {
            return Ok(kept);
        }
        let mut entries = vec![entries];
        if let JoinOperator::AsOf {
            match_condition, ..
        } = operator
        {
            self.within(&mut entries, |this| this.visit(match_condition))?;
            self.put_one_key(match_condition)?;
        }
        Ok(entries.pop().unwrap_or_default())
    }

    /// The names in a `USING` list. A qualifier changes nothing, not even one that
    /// names no table (`using (zz.id)`, recorded 2026-12-24).
    fn listed(columns: &[ObjectName]) -> SfResult<Vec<String>> {
        let mut keys: Vec<String> = Vec::new();
        for column in columns {
            let Some(key) = parts(column).pop() else {
                return Err(invalid_key(&column.to_string()));
            };
            if keys.contains(&key) {
                return Err(SfError::new(
                    "002025",
                    "42S21",
                    format!("SQL compilation error:\nduplicate column name '{key}'"),
                ));
            }
            keys.push(key);
        }
        Ok(keys)
    }

    /// Takes the column `key` out of one side of a join.
    fn take(key: &str, side: &mut [Option<Entry>], found: &Found) -> SfResult<Vec<Part>> {
        match (found.columns.as_slice(), found.maybe.as_slice()) {
            ([], []) => Err(invalid_key(key)),
            ([one], []) => match side[*one].take() {
                Some(Entry::Column { parts, .. }) => Ok(parts),
                _ => Err(invalid_key(key)),
            },
            // Only this source can have it; the engine will say if it doesn't.
            ([], [one]) => match &mut side[*one] {
                Some(Entry::Rest { source, less }) => {
                    less.push(key.to_string());
                    Ok(vec![Part {
                        source: *source,
                        column: key.to_string(),
                    }])
                }
                _ => Err(unknown(key)),
            },
            ([_, _, ..], _) => Err(ambiguous(key)),
            _ => Err(unknown(key)),
        }
    }

    /// Merges `keys`: the join condition, and what the join gives.
    fn merge(
        &mut self,
        keys: &[String],
        keeps: Keeps,
        inner: bool,
        left: Vec<Entry>,
        right: Vec<Entry>,
    ) -> SfResult<(Expr, Vec<Entry>)> {
        // Found before any is taken out, so that the positions hold.
        let places: Vec<(Found, Found)> = keys
            .iter()
            .map(|key| (find(&left, key), find(&right, key)))
            .collect();
        let mut left: Vec<Option<Entry>> = left.into_iter().map(Some).collect();
        let mut right: Vec<Option<Entry>> = right.into_iter().map(Some).collect();
        let mut merged = Vec::with_capacity(left.len() + right.len());
        let mut conditions = Vec::with_capacity(keys.len());
        for (key, (in_left, in_right)) in keys.iter().zip(&places) {
            let mut l = Self::take(key, &mut left, in_left)?;
            let r = Self::take(key, &mut right, in_right)?;
            conditions.push(Expr::BinaryOp {
                left: Box::new(self.value(&l).ok_or_else(|| unknown(key))?),
                op: BinaryOperator::Eq,
                right: Box::new(self.value(&r).ok_or_else(|| unknown(key))?),
            });
            if let ([r], true) = (r.as_slice(), inner) {
                self.equal.push((l.clone(), r.clone()));
            }
            merged.push(Entry::Column {
                name: key.clone(),
                parts: match keeps {
                    Keeps::Left => l,
                    Keeps::Right => r,
                    Keeps::Both => {
                        l.extend(r);
                        l
                    }
                },
                key: true,
            });
        }
        merged.extend(left.into_iter().chain(right).flatten());
        Ok((all_of(conditions), merged))
    }
}

/// The column list of an alias (`t(a, b)`), when it has one.
fn alias_columns(alias: Option<&TableAlias>) -> Option<Rc<Vec<String>>> {
    let columns = &alias?.columns;
    if columns.is_empty() {
        return None;
    }
    let names = columns.iter().map(|column| {
        let mut id = column.name.clone();
        canon_ident(&mut id);
        id.value
    });
    Some(Rc::new(names.collect()))
}

/// The keys of a `NATURAL` join: the names both sides have, in the order of the
/// left side.
fn common(left: &[Entry], right: &[Entry]) -> SfResult<Vec<String>> {
    let mut there = BTreeSet::new();
    for entry in right {
        match entry {
            Entry::Column { name, .. } => there.insert(name.as_str()),
            Entry::Rest { .. } => return Err(natural()),
        };
    }
    let mut keys: Vec<String> = Vec::new();
    let mut seen = BTreeSet::new();
    for entry in left {
        match entry {
            Entry::Column { name, .. } => {
                if there.contains(name.as_str()) && seen.insert(name.as_str()) {
                    keys.push(name.clone());
                }
            }
            Entry::Rest { .. } => return Err(natural()),
        }
    }
    Ok(keys)
}

fn natural() -> SfError {
    SfError::not_supported("a NATURAL join over a source whose columns aren't known")
}

/// `conditions` joined by `AND` as a balanced tree, which stays shallow however
/// many there are; `TRUE` for none.
fn all_of(mut conditions: Vec<Expr>) -> Expr {
    while conditions.len() > 1 {
        let mut pairs = Vec::with_capacity(conditions.len().div_ceil(2));
        let mut rest = conditions.into_iter();
        while let Some(left) = rest.next() {
            pairs.push(match rest.next() {
                Some(right) => Expr::Nested(Box::new(Expr::BinaryOp {
                    left: Box::new(left),
                    op: BinaryOperator::And,
                    right: Box::new(right),
                })),
                None => left,
            });
        }
        conditions = pairs;
    }
    match conditions.pop() {
        Some(Expr::Nested(inner)) => *inner,
        Some(one) => one,
        None => Expr::value(Value::Boolean(true)),
    }
}

/// The engine names of a SELECT list: the second `A` gets the suffix that
/// [`number_repeats`] gives it.
fn distinct(names: Vec<String>) -> Vec<String> {
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    names
        .into_iter()
        .map(|name| {
            let name = column_name(&name).to_string();
            let count = seen.entry(name.clone()).or_insert(0);
            *count += 1;
            crate::query::repeat_name(name, *count)
        })
        .collect()
}

/// A part of the pattern of a wildcard's `ILIKE`.
#[derive(PartialEq)]
enum Like {
    Any,
    One,
    Char(char),
}

/// The parts of `pattern`, in upper case. A backslash takes `%` and `_` for themselves.
fn like_pattern(pattern: &str) -> Vec<Like> {
    let mut parts = Vec::new();
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        match c {
            '%' => parts.push(Like::Any),
            '_' => parts.push(Like::One),
            c => {
                let c = if c == '\\' {
                    chars.next().unwrap_or(c)
                } else {
                    c
                };
                parts.extend(c.to_uppercase().map(Like::Char));
            }
        }
    }
    parts
}

fn is_like(pattern: &[Like], name: &str) -> bool {
    let name: Vec<char> = name.chars().flat_map(char::to_uppercase).collect();
    // For each number of characters, whether the parts so far match them.
    let mut matched = vec![false; name.len() + 1];
    matched[0] = true;
    for part in pattern {
        if *part == Like::Any {
            for end in 1..matched.len() {
                matched[end] |= matched[end - 1];
            }
            continue;
        }
        for end in (1..matched.len()).rev() {
            matched[end] = matched[end - 1]
                && match part {
                    Like::Char(c) => *c == name[end - 1],
                    _ => true,
                };
        }
        matched[0] = false;
    }
    matched[name.len()]
}

/// Leaves the columns whose names match `pattern`.
fn keep_like(list: &mut Vec<Item>, pattern: &str) {
    let pattern = like_pattern(pattern);
    list.retain(|item| match item {
        Item::Column { name, .. } => is_like(&pattern, name),
        Item::Wildcard(_) => true,
    });
}

/// The new values that a `REPLACE` gives, by the columns' names.
fn replacements(options: &WildcardAdditionalOptions) -> SfResult<BTreeMap<String, &Expr>> {
    let mut replaced = BTreeMap::new();
    for item in options.opt_replace.iter().flat_map(|r| &r.items) {
        let mut id = item.column_name.clone();
        canon_ident(&mut id);
        if replaced.contains_key(&id.value) {
            return Err(SfError::new(
                "002025",
                "42S21",
                format!(
                    "SQL compilation error:\nduplicate column name '{}'",
                    id.value
                ),
            ));
        }
        replaced.insert(id.value, &item.expr);
    }
    Ok(replaced)
}

/// The columns of a wildcard with its options applied.
fn apply(list: Option<Vec<Item>>, options: &WildcardAdditionalOptions) -> SfResult<Vec<Item>> {
    let unsupported = |what: &str| {
        SfError::not_supported(format!(
            "{what} in a wildcard over a USING or NATURAL join, or with ILIKE or REPLACE"
        ))
    };
    if options.opt_except.is_some() || options.opt_alias.is_some() {
        return Err(unsupported("EXCEPT or AS"));
    }
    let Some(mut list) = list else {
        return Err(unsupported("a table without a name"));
    };
    if let Some(ilike) = &options.opt_ilike {
        if list.iter().any(|item| matches!(item, Item::Wildcard(_))) {
            return Err(unsupported("ILIKE over columns that aren't known"));
        }
        keep_like(&mut list, &ilike.pattern);
    }
    let excluded = match &options.opt_exclude {
        Some(ExcludeSelectItem::Single(name)) => std::slice::from_ref(name),
        Some(ExcludeSelectItem::Multiple(names)) => names,
        None => &[],
    };
    let excluded = excluded
        .iter()
        .map(|name| match parts(name).as_slice() {
            [one] => Ok(one.clone()),
            _ => Err(unsupported("EXCLUDE of a qualified name")),
        })
        .collect::<SfResult<BTreeSet<String>>>()?;
    let renamed: BTreeMap<String, String> = match &options.opt_rename {
        Some(RenameSelectItem::Single(r)) => {
            [(r.ident.value.clone(), r.alias.value.clone())].into()
        }
        Some(RenameSelectItem::Multiple(rs)) => rs
            .iter()
            .map(|r| (r.ident.value.clone(), r.alias.value.clone()))
            .collect(),
        None => BTreeMap::new(),
    };
    let replaced = replacements(options)?;
    let named: BTreeSet<&String> = excluded
        .iter()
        .chain(renamed.keys())
        .chain(replaced.keys())
        .collect();
    if named.is_empty() {
        return Ok(list);
    }
    let mut seen: BTreeMap<&String, usize> = named.iter().map(|name| (*name, 0)).collect();
    for item in &list {
        match item {
            Item::Column { name, .. } => {
                if let Some(count) = seen.get_mut(name) {
                    *count += 1;
                }
            }
            Item::Wildcard(_) => {
                return Err(unsupported(
                    "EXCLUDE, RENAME or REPLACE of columns that aren't known",
                ));
            }
        }
    }
    if let Some((name, _)) = seen.iter().find(|(_, count)| **count > 1) {
        return Err(ambiguous(name));
    }
    if let Some((name, _)) = seen.iter().find(|(_, count)| **count == 0) {
        return Err(not_a_column(name));
    }
    let mut changed = renamed.keys().chain(replaced.keys());
    if let Some(name) = changed.find(|name| excluded.contains(*name)) {
        return Err(not_a_column(name));
    }
    Ok(list
        .into_iter()
        .filter_map(|item| match item {
            Item::Column { name, .. } if excluded.contains(&name) => None,
            Item::Column { name, engine, expr } => {
                let expr = replaced
                    .get(&name)
                    .map_or(expr, |new| Some(Box::new((*new).clone())));
                let (name, engine) = match renamed.get(&name) {
                    Some(new) => (new.clone(), new.clone()),
                    None => (name, engine),
                };
                Some(Item::Column { name, engine, expr })
            }
            other @ Item::Wildcard(_) => Some(other),
        })
        .collect())
}

/// Collects the names of the qualified columns in an `ORDER BY` that the engine
/// has to add to the SELECT list.
struct Qualified<'a> {
    items: &'a [SelectItem],
    /// How many expressions around the place reached are in the list.
    given: usize,
    names: BTreeSet<String>,
}

impl Qualified<'_> {
    fn is_given(&self, expr: &Expr) -> bool {
        self.items
            .iter()
            .any(|item| matches!(item, SelectItem::ExprWithAlias { expr: e, .. } if e == expr))
    }
}

impl Visitor for Qualified<'_> {
    type Break = ();

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        self.given += usize::from(self.is_given(expr));
        if self.given == 0
            && let Expr::CompoundIdentifier(ids) = expr
            && let Some(id) = ids.last()
        {
            self.names.insert(id.value.clone());
        }
        ControlFlow::Continue(())
    }

    fn post_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        self.given -= usize::from(self.is_given(expr));
        ControlFlow::Continue(())
    }
}

/// The name of a source, and its columns when known.
type Replaced = (Vec<String>, Option<Rc<Vec<String>>>);

/// Puts the left key in the place of the right column of an inner `USING` or
/// `NATURAL` join. To Snowflake they are one column, with the left one's value and
/// type, in every clause and subquery (recorded 2026-12-26, #551, #582). Other
/// joins, and an `ON` that the query writes, keep both.
#[derive(Default)]
struct OneKey {
    /// Each right column by its full name, and what stands for it.
    keys: Vec<(Vec<String>, Expr)>,
    /// The sources of those columns: their names and columns, for `f(t.*)`.
    tables: Vec<Replaced>,
    /// The names of the tables in each subquery around, which hide those of the keys.
    inner: Vec<BTreeSet<String>>,
    /// The subqueries' tables given another name so far.
    renamed: usize,
    /// The first place where a key couldn't be put.
    failed: Option<SfError>,
}

/// Whether `ids` can name `full`.
fn ends(full: &[String], ids: &[Ident]) -> bool {
    full.len() >= ids.len()
        && full
            .iter()
            .rev()
            .zip(ids.iter().rev())
            .all(|(n, id)| *n == id.value)
}

/// The key can't be written in a subquery whose tables hide the left side's,
/// and can't be given another name.
fn hidden_key() -> SfError {
    SfError::not_supported(
        "the right side's key of a USING or NATURAL join in a subquery with a table that is called like one of the join's",
    )
}

/// Whether `ids` name the table that is written `table`, by as many parts of its
/// name as both have.
fn longer(table: &[String], ids: &[Ident]) -> bool {
    let pairs = table.iter().rev().zip(ids.iter().rev());
    pairs.into_iter().all(|(part, id)| *part == id.value)
}

/// The text of an error without the made-up names that
/// [`rename_table`] and the keys of a `USING` join give tables.
#[must_use]
pub fn written_names(message: &str) -> String {
    let mut text = message.replace(TABLE_SUFFIX, "");
    while let Some(at) = text.find(KEY_SUFFIX) {
        let rest = &text[at + KEY_SUFFIX.len()..];
        let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        text.replace_range(at..at + KEY_SUFFIX.len() + digits, "");
    }
    text
}

const TABLE_SUFFIX: &str = "__SNOWMOCK_TABLE";
const KEY_SUFFIX: &str = "__SNOWMOCK_KEY";

/// Gives every table of `query` that is called `name` another name, and with it
/// the columns that name it. Which column is which table's stays, and a column
/// that is called `name` is out of the way (#567).
pub(crate) fn rename_table(query: &mut Query, name: &str) {
    let to = format!("{name}{TABLE_SUFFIX}");
    let mut tables = Unaliased {
        name,
        found: Vec::new(),
    };
    let _ = Visit::visit(&*query, &mut tables);
    let mut rename = Rename {
        from: name,
        to: &to,
        everywhere: true,
        shadowed: Vec::new(),
        tables: tables.found,
    };
    let _ = VisitMut::visit(query, &mut rename);
}

/// The names of the tables without an alias that are called `name`.
struct Unaliased<'n> {
    name: &'n str,
    found: Vec<Vec<String>>,
}

impl Visitor for Unaliased<'_> {
    type Break = ();

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
        if let TableFactor::Table {
            name, alias: None, ..
        } = factor
            && parts(name).last().is_some_and(|n| n == self.name)
        {
            self.found.push(parts(name));
        }
        ControlFlow::Continue(())
    }
}

/// Gives the table `from` of a subquery the name `to`.
struct Rename<'n> {
    from: &'n str,
    to: &'n str,
    /// Whether the tables of subqueries with that name are renamed too.
    everywhere: bool,
    /// Whether each query around has a table of that name of its own.
    shadowed: Vec<bool>,
    /// The names of the tables that get an alias here, whose longer names are
    /// written with it.
    tables: Vec<Vec<String>>,
}

impl Rename<'_> {
    fn is_off(&self) -> bool {
        !self.everywhere && self.shadowed.iter().skip(1).any(|shadowed| *shadowed)
    }

    /// The name in a `t.*`.
    fn name(&self, name: &mut ObjectName) {
        let ids: Vec<Ident> = name
            .0
            .iter()
            .filter_map(|p| p.as_ident().cloned())
            .collect();
        if ids.len() == name.0.len()
            && ids.last().is_some_and(|id| id.value == self.from)
            && (ids.len() == 1 || self.tables.iter().any(|table| longer(table, &ids)))
        {
            *name = ObjectName::from(vec![quoted(self.to)]);
        }
    }
}

impl VisitorMut for Rename<'_> {
    type Break = ();

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        let mut names = BTreeSet::new();
        table_names(&query.body, &mut names);
        self.shadowed.push(names.contains(self.from));
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &mut Query) -> ControlFlow<()> {
        self.shadowed.pop();
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &mut TableFactor) -> ControlFlow<()> {
        if self.is_off() {
            return ControlFlow::Continue(());
        }
        match factor {
            TableFactor::Table {
                alias: Some(alias), ..
            }
            | TableFactor::Derived {
                alias: Some(alias), ..
            }
            | TableFactor::Function {
                alias: Some(alias), ..
            }
            | TableFactor::TableFunction {
                alias: Some(alias), ..
            } if alias.name.value == self.from => alias.name = quoted(self.to),
            TableFactor::Table { name, alias, .. }
                if alias.is_none() && parts(name).last().is_some_and(|n| n == self.from) =>
            {
                *alias = Some(new_alias(self.to));
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, select: &mut Select) -> ControlFlow<()> {
        if !self.is_off() {
            for item in &mut select.projection {
                if let SelectItem::QualifiedWildcard(
                    SelectItemQualifiedWildcardKind::ObjectName(name),
                    _,
                ) = item
                {
                    self.name(name);
                }
            }
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        if self.is_off() {
            return ControlFlow::Continue(());
        }
        match expr {
            Expr::CompoundIdentifier(ids) if ids.len() >= 2 => {
                let at = ids.len() - 2;
                if ids[at].value == self.from {
                    // A longer name of another table is left as it is.
                    if at == 0 || self.tables.iter().any(|table| longer(table, &ids[..=at])) {
                        ids.drain(..at);
                        ids[0] = quoted(self.to);
                    }
                }
            }
            Expr::Function(Function {
                args: FunctionArguments::List(list),
                ..
            }) => {
                for arg in &mut list.args {
                    if let FunctionArg::Unnamed(FunctionArgExpr::QualifiedWildcard(name)) = arg {
                        self.name(name);
                    }
                }
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }
}

impl OneKey {
    fn put(&mut self, node: &mut impl VisitMut) -> SfResult<()> {
        if !self.keys.is_empty() {
            let _ = node.visit(self);
        }
        self.failed.take().map_or(Ok(()), Err)
    }

    /// Whether `query` reads a column that a left key stands for.
    fn reads_a_key(&self, query: &Query) -> bool {
        let read = visit_expressions(query, |expr| match expr {
            Expr::CompoundIdentifier(ids) if self.keys.iter().any(|(n, _)| ends(n, ids)) => {
                ControlFlow::Break(())
            }
            _ => ControlFlow::Continue(()),
        });
        read.is_break()
    }

    /// The names of the tables in what stands for the keys.
    fn targets(&self) -> BTreeSet<String> {
        let mut targets = BTreeSet::new();
        for (_, one) in &self.keys {
            let _ = visit_expressions(one, |expr| {
                if let Expr::CompoundIdentifier(ids) = expr {
                    targets.extend(ids.iter().rev().nth(1).map(|id| id.value.clone()));
                }
                ControlFlow::<()>::Continue(())
            });
        }
        targets
    }

    fn is_inner(&self, name: &str) -> bool {
        self.inner.iter().any(|inner| inner.contains(name))
    }

    /// Puts the left key in the place of `expr`, a qualified column.
    fn column(&mut self, expr: &mut Expr) {
        let Expr::CompoundIdentifier(ids) = expr else {
            return;
        };
        let Some((_, one)) = self.keys.iter().find(|(name, _)| ends(name, ids)) else {
            return;
        };
        let table = ids.iter().rev().nth(1).map(|id| id.value.as_str());
        if table.is_some_and(|t| self.is_inner(t)) {
            // It names the subquery's own table, unless a longer name does.
            if ids.len() > 2 {
                self.failed.get_or_insert_with(hidden_key);
            }
            return;
        }
        let hidden = visit_expressions(one, |expr| match expr {
            Expr::CompoundIdentifier(ids)
                if ids
                    .iter()
                    .rev()
                    .nth(1)
                    .is_some_and(|t| self.is_inner(&t.value)) =>
            {
                ControlFlow::Break(())
            }
            _ => ControlFlow::Continue(()),
        });
        if hidden.is_break() {
            self.failed.get_or_insert_with(hidden_key);
            return;
        }
        *expr = one.clone();
    }

    /// Writes out `t.*` in the arguments of `function` when `t` has a key that
    /// stands for another: as names and values in an `OBJECT_CONSTRUCT`.
    fn star(&mut self, function: &mut Function) {
        let FunctionArguments::List(list) = &mut function.args else {
            return;
        };
        let object = parts(&function.name)
            .last()
            .is_some_and(|name| name.starts_with("object_construct"));
        let mut args = Vec::with_capacity(list.args.len());
        let mut written = false;
        for arg in &list.args {
            let FunctionArg::Unnamed(FunctionArgExpr::QualifiedWildcard(table)) = arg else {
                args.push(arg.clone());
                continue;
            };
            let ids: Vec<Ident> = table
                .0
                .iter()
                .filter_map(|p| p.as_ident().cloned())
                .collect();
            let found = self.tables.iter().find(|(name, _)| ends(name, &ids));
            let Some((_, columns)) = found else {
                args.push(arg.clone());
                continue;
            };
            if ids.last().is_some_and(|t| self.is_inner(&t.value)) {
                args.push(arg.clone());
                continue;
            }
            let Some(columns) = columns.clone() else {
                self.failed.get_or_insert_with(|| unknown("*"));
                return;
            };
            written = true;
            for column in columns.iter() {
                if object {
                    let name = Value::SingleQuotedString(column_name(column).to_string());
                    args.push(FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::value(
                        name,
                    ))));
                }
                let mut path = ids.clone();
                path.push(quoted(column));
                let mut value = Expr::CompoundIdentifier(path);
                self.column(&mut value);
                args.push(FunctionArg::Unnamed(FunctionArgExpr::Expr(value)));
            }
        }
        if written {
            list.args = args;
        }
    }
}

/// The names of the tables in the FROMs of one query that have no alias and
/// are called `name`.
fn unaliased(body: &SetExpr, name: &str) -> Vec<Vec<String>> {
    fn of(tables: &TableWithJoins, name: &str, found: &mut Vec<Vec<String>>) {
        let joined = tables.joins.iter().map(|join| &join.relation);
        for factor in std::iter::once(&tables.relation).chain(joined) {
            match factor {
                TableFactor::Table {
                    name: table,
                    alias: None,
                    ..
                } if parts(table).last().is_some_and(|n| n == name) => found.push(parts(table)),
                TableFactor::NestedJoin {
                    table_with_joins, ..
                } => of(table_with_joins, name, found),
                _ => {}
            }
        }
    }
    let mut found = Vec::new();
    match body {
        SetExpr::Select(select) => {
            for tables in &select.from {
                of(tables, name, &mut found);
            }
        }
        SetExpr::SetOperation { left, right, .. } => {
            found = unaliased(left, name);
            found.extend(unaliased(right, name));
        }
        SetExpr::Query(query) => found = unaliased(&query.body, name),
        _ => {}
    }
    found
}

/// The names that the tables and subqueries in the FROMs of one query can be
/// called by, without those further in.
fn table_names(body: &SetExpr, names: &mut BTreeSet<String>) {
    fn of(tables: &TableWithJoins, names: &mut BTreeSet<String>) {
        let joined = tables.joins.iter().map(|join| &join.relation);
        for factor in std::iter::once(&tables.relation).chain(joined) {
            match factor {
                TableFactor::Table { alias: Some(a), .. }
                | TableFactor::Derived { alias: Some(a), .. }
                | TableFactor::Function { alias: Some(a), .. }
                | TableFactor::TableFunction { alias: Some(a), .. } => {
                    names.insert(a.name.value.clone());
                }
                TableFactor::Table { name, .. } => names.extend(parts(name).pop()),
                TableFactor::NestedJoin {
                    table_with_joins, ..
                } => of(table_with_joins, names),
                _ => {}
            }
        }
    }
    match body {
        SetExpr::Select(select) => select.from.iter().for_each(|tables| of(tables, names)),
        SetExpr::SetOperation { left, right, .. } => {
            table_names(left, names);
            table_names(right, names);
        }
        SetExpr::Query(query) => table_names(&query.body, names),
        _ => {}
    }
}

impl VisitorMut for OneKey {
    type Break = ();

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        let mut names = BTreeSet::new();
        table_names(&query.body, &mut names);
        let targets = self.targets();
        if !names.is_disjoint(&targets) && self.reads_a_key(query) {
            // The subquery's table hides the one the key is read from.
            for from in targets {
                if !names.remove(&from) {
                    continue;
                }
                self.renamed += 1;
                let to = format!("{from}{KEY_SUFFIX}{}", self.renamed);
                let mut rename = Rename {
                    from: &from,
                    to: &to,
                    everywhere: false,
                    shadowed: Vec::new(),
                    tables: unaliased(&query.body, &from),
                };
                let _ = VisitMut::visit(query, &mut rename);
                names.insert(to);
            }
        }
        self.inner.push(names);
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &mut Query) -> ControlFlow<()> {
        self.inner.pop();
        ControlFlow::Continue(())
    }

    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        match expr {
            Expr::Function(function) => self.star(function),
            _ => self.column(expr),
        }
        ControlFlow::Continue(())
    }
}

/// Makes an `ORDER BY` read the outputs by the names `hide_keys` gave them.
struct Hide {
    names: BTreeSet<String>,
    /// How many subqueries are around: their names aren't the outputs'.
    queries: usize,
}

impl VisitorMut for Hide {
    type Break = ();

    fn pre_visit_query(&mut self, _: &mut Query) -> ControlFlow<()> {
        self.queries += 1;
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &mut Query) -> ControlFlow<()> {
        self.queries -= 1;
        ControlFlow::Continue(())
    }

    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        if let Expr::Identifier(id) = expr
            && self.queries == 0
            && self.names.contains(&id.value)
        {
            id.value = repeat_name(std::mem::take(&mut id.value), HIDDEN);
        }
        ControlFlow::Continue(())
    }
}

/// Replaces the unqualified names that stand for a key, and rewrites the
/// subqueries it meets with the scopes they see.
struct Names<'r, 'a> {
    rewriter: &'r mut Rewriter<'a>,
    /// What reads the names that the subqueries give.
    read_by: ReadBy,
    /// How many expressions are around the place reached, and how many of them
    /// are calls of window functions.
    depth: usize,
    windows: usize,
    /// The subqueries being passed, already rewritten: the visitor gets an
    /// empty query in their place, as their names are not of this scope.
    queries: Vec<Query>,
}

impl Names<'_, '_> {
    /// The first argument of `DATE_TRUNC(day, …)` is a part's name even where a
    /// column has that name, so it doesn't stand for a key. As a string it means
    /// the same.
    fn keep_date_part(&self, function: &mut Function) {
        let name = parts(&function.name);
        if !matches!(name.as_slice(), [n] if matches!(n.as_str(), "date_trunc" | "date_part")) {
            return;
        }
        if let FunctionArguments::List(list) = &mut function.args
            && let Some(FunctionArg::Unnamed(FunctionArgExpr::Expr(part))) = list.args.first_mut()
            && let Expr::Identifier(id) = part
            && self.rewriter.merged(self.rewriter.scopes.len(), &id.value)
        {
            *part = Expr::value(Value::SingleQuotedString(id.value.clone()));
        }
    }
}

impl VisitorMut for Names<'_, '_> {
    type Break = SfError;

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<SfError> {
        if let Err(e) = self.rewriter.subquery(query, self.read_by) {
            return ControlFlow::Break(e);
        }
        let empty = self.rewriter.empty.clone();
        self.queries.push(std::mem::replace(query, empty));
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, query: &mut Query) -> ControlFlow<SfError> {
        if let Some(rewritten) = self.queries.pop() {
            *query = rewritten;
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<SfError> {
        self.depth += 1;
        match expr {
            Expr::Function(function) => {
                self.windows += usize::from(function.over.is_some());
                self.keep_date_part(function);
            }
            // A parameter could have the name of a key.
            Expr::Lambda(_) => {
                return ControlFlow::Break(SfError::not_supported(
                    "a lambda in a query with a USING or NATURAL join or a wildcard with options",
                ));
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }

    // After its children, so that the columns put in aren't visited.
    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<SfError> {
        self.depth -= 1;
        if let Expr::Function(function) = expr {
            self.windows -= usize::from(function.over.is_some());
        }
        let Expr::Identifier(id) = expr else {
            return ControlFlow::Continue(());
        };
        let place = match (self.depth, self.windows) {
            (0, _) => Place::Alone,
            (_, 0) => Place::Expression,
            _ => Place::Window,
        };
        match self.rewriter.name(&id.value, place) {
            Ok(Some(value)) => *expr = value,
            Ok(None) => {}
            Err(e) => return ControlFlow::Break(e),
        }
        ControlFlow::Continue(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// The engine SQL of `sql`. Tables: `A(ID, X)`, `Z(ID, Y)`, `M(ID, K, X)`,
    /// `K(ID, K)`, `W(W)`; the columns of `U` aren't known.
    fn engine(sql: &str) -> SfResult<String> {
        let Statement::Query(query) = Parser::parse_sql(&SnowflakeDialect {}, sql)
            .unwrap()
            .remove(0)
        else {
            panic!("not a query")
        };
        SqlQuery::new(*query, sql).render_checked(&Clone::clone, &|full| {
            let columns: &[&str] = match full.last()?.as_str() {
                "A" => &["ID", "X"],
                "Z" => &["ID", "Y"],
                "M" => &["ID", "K", "X"],
                "K" => &["ID", "K"],
                "W" => &["W"],
                _ => return None,
            };
            Some(columns.iter().map(ToString::to_string).collect())
        })
    }

    fn check(cases: &[(&str, &str)]) {
        for (sql, want) in cases {
            assert_eq!(engine(sql).unwrap().replace('"', ""), *want, "{sql}");
        }
    }

    fn code(sql: &str) -> String {
        engine(sql).map_or_else(|e| e.code, |text| format!("no error: {text}"))
    }

    #[test]
    fn the_key_is_the_side_that_is_kept() {
        check(&[
            (
                "select id from a join z using (id) where id = 1",
                "SELECT A.ID AS ID FROM A JOIN Z ON A.ID = Z.ID WHERE A.ID = 1",
            ),
            (
                "select * from z left join a using (id)",
                "SELECT Z.ID AS ID, Z.Y AS Y, A.X AS X FROM Z LEFT JOIN A ON Z.ID = A.ID",
            ),
            (
                "select id from a right join z using (id)",
                "SELECT Z.ID AS ID FROM A RIGHT JOIN Z ON A.ID = Z.ID",
            ),
            (
                "select id, a.id from a full join z using (id) full join k using (id)",
                "SELECT coalesce(A.ID, Z.ID, K.ID) AS ID, A.ID AS ID\u{1f}2 FROM A \
                 FULL JOIN Z ON A.ID = Z.ID FULL JOIN K ON coalesce(A.ID, Z.ID) = K.ID",
            ),
        ]);
    }

    #[test]
    fn wildcards_give_the_keys_first() {
        check(&[
            (
                "select * from k join m using (k, id)",
                "SELECT K.K AS K, K.ID AS ID, M.X AS X FROM K JOIN M ON K.K = M.K AND K.ID = M.ID",
            ),
            (
                "select * from m natural join k",
                "SELECT M.ID AS ID, M.K AS K, M.X AS X FROM M JOIN K ON M.ID = K.ID AND M.K = K.K",
            ),
            (
                "select a.*, z.* from a join z using (id)",
                "SELECT A.ID AS ID, A.X AS X, A.ID AS ID\u{1f}2, Z.Y AS Y FROM A JOIN Z ON A.ID = Z.ID",
            ),
            (
                "select * exclude (x) replace (y + 1 as y) rename (id as i) from a join z using (id)",
                "SELECT A.ID AS I, Y + 1 AS Y FROM A JOIN Z ON A.ID = Z.ID",
            ),
            (
                "select * from a join (z join k using (id)) using (id)",
                "SELECT A.ID AS ID, A.X AS X, Z.Y AS Y, K.K AS K FROM A \
                 JOIN (Z JOIN K ON Z.ID = K.ID) ON A.ID = Z.ID",
            ),
        ]);
    }

    #[test]
    fn subqueries_read_the_key_from_outside() {
        check(&[
            (
                "select x from a full join z using (id) where exists (select 1 from w where w = id)",
                "SELECT X AS X FROM A FULL JOIN Z ON A.ID = Z.ID \
                 WHERE EXISTS (SELECT 1 AS 1 FROM W WHERE W = coalesce(A.ID, Z.ID))",
            ),
            // The subquery's own column comes first.
            (
                "select x from a join z using (id) where x in (select k from k where id = 1)",
                "SELECT X AS X FROM A JOIN Z ON A.ID = Z.ID WHERE X IN (SELECT K AS K FROM K WHERE ID = 1)",
            ),
        ]);
    }

    #[test]
    fn order_by_reads_the_outputs_first() {
        check(&[
            (
                "select x as id from a full join z using (id) order by id, y",
                "SELECT X AS ID FROM A FULL JOIN Z ON A.ID = Z.ID ORDER BY ID, Y",
            ),
            (
                "select x from a full join z using (id) order by id",
                "SELECT X AS X FROM A FULL JOIN Z ON A.ID = Z.ID ORDER BY coalesce(A.ID, Z.ID)",
            ),
            (
                "select distinct id as k from a full join z using (id) order by id",
                "SELECT DISTINCT coalesce(A.ID, Z.ID) AS K FROM A FULL JOIN Z ON A.ID = Z.ID ORDER BY K",
            ),
            (
                "select id from a join z using (id) group by id order by max(id)",
                "SELECT A.ID AS ID FROM A JOIN Z ON A.ID = Z.ID GROUP BY A.ID ORDER BY max(A.ID)",
            ),
        ]);
    }

    #[test]
    fn order_by_inside_an_expression_reads_the_output() {
        let join = "FROM A FULL JOIN Z ON A.ID = Z.ID";
        for (sql, list, order) in [
            (
                "select a.id from a full join z using (id) order by abs(id)",
                "A.ID AS ID",
                "abs(A.ID)",
            ),
            (
                "select a.id from a full join z using (id) order by id + 1",
                "A.ID AS ID",
                "A.ID + 1",
            ),
            (
                "select a.id from a full join z using (id) order by id",
                "A.ID AS ID",
                "ID",
            ),
            // The engine finds a computed output, and the one a window reads, by
            // itself.
            (
                "select x + 1 as id from a full join z using (id) order by abs(id)",
                "X + 1 AS ID",
                "abs(ID)",
            ),
            (
                "select a.id from a full join z using (id) order by rank() over (order by id)",
                "A.ID AS ID",
                "rank() OVER (ORDER BY ID)",
            ),
        ] {
            assert_eq!(
                engine(sql).unwrap().replace('"', ""),
                format!("SELECT {list} {join} ORDER BY {order}"),
                "{sql}"
            );
        }
        check(&[(
            "select a.id from a full join z using (id) group by a.id order by max(id)",
            "SELECT A.ID AS ID FROM A FULL JOIN Z ON A.ID = Z.ID GROUP BY A.ID ORDER BY max(ID)",
        )]);
    }

    #[test]
    fn a_key_sorted_beside_a_column_of_its_name() {
        let key = "coalesce(A.ID, Z.ID)";
        let join = "FROM A FULL JOIN Z ON A.ID = Z.ID";
        for (sql, want) in [
            (
                "select id, y from a full join z using (id) order by a.id, id",
                format!("SELECT {key} AS ID\u{1f}0, Y AS Y {join} ORDER BY A.ID, ID\u{1f}0"),
            ),
            (
                "select * from a full join z using (id) order by abs(z.id)",
                format!("SELECT {key} AS ID\u{1f}0, A.X AS X, Z.Y AS Y {join} ORDER BY abs(Z.ID)"),
            ),
            // In a subquery the names outside have to stay.
            (
                "select id from (select id, y from a full join z using (id) order by a.id limit 1) q",
                format!(
                    "SELECT ID AS ID FROM (SELECT {key} AS ID\u{1f}0, Y AS Y {join} \
                     ORDER BY A.ID LIMIT 1) Q (ID, Y)"
                ),
            ),
            (
                "((select id from a full join z using (id) order by z.id) limit 2) order by id",
                format!(
                    "(SELECT \u{1f}q01.ID AS ID FROM ((SELECT {key} AS ID\u{1f}0 {join} \
                     ORDER BY Z.ID) LIMIT 2) AS \u{1f}q01 (ID)) ORDER BY ID"
                ),
            ),
            (
                "with c as ((select id from a full join z using (id) order by z.id) limit 2) select id from c",
                format!(
                    "WITH C (ID) AS ((SELECT {key} AS ID\u{1f}0 {join} ORDER BY Z.ID) LIMIT 2) \
                     SELECT ID AS ID FROM C"
                ),
            ),
            (
                "select id from ((select id from a full join z using (id) order by z.id) limit 2)",
                format!(
                    "SELECT ID AS ID FROM ((SELECT {key} AS ID\u{1f}0 {join} ORDER BY Z.ID) LIMIT 2) AS \u{1f}q01 (ID)"
                ),
            ),
            // Nothing outside reads the names of these.
            (
                "((select id from a full join z using (id) order by z.id desc)) limit 1",
                format!("((SELECT {key} AS ID\u{1f}0 {join} ORDER BY Z.ID DESC)) LIMIT 1"),
            ),
            (
                "with c as (select w from w) (select id from a full join z using (id) order by z.id) limit 1",
                format!(
                    "WITH C AS (SELECT W AS W FROM W) (SELECT {key} AS ID\u{1f}0 {join} ORDER BY Z.ID) LIMIT 1"
                ),
            ),
            (
                "select w from w where w in (select id from a full join z using (id) order by z.id limit 1)",
                format!(
                    "SELECT W AS W FROM W WHERE W IN (SELECT {key} AS ID\u{1f}0 {join} ORDER BY Z.ID LIMIT 1)"
                ),
            ),
            // The engine takes a plain column beside another of its name.
            (
                "select id from a left join z using (id) order by z.id, id",
                "SELECT A.ID AS ID FROM A LEFT JOIN Z ON A.ID = Z.ID ORDER BY Z.ID, ID".to_string(),
            ),
            // Nothing to add to what the SELECT gives.
            (
                "select a.id, y from a full join z using (id) order by a.id",
                format!("SELECT A.ID AS ID, Y AS Y {join} ORDER BY A.ID"),
            ),
            (
                "select id from a full join z using (id) order by abs(id)",
                format!("SELECT {key} AS ID {join} ORDER BY abs({key})"),
            ),
            // The engine adds it to a `SELECT DISTINCT` all the same.
            (
                "select distinct id, a.id as k from a full join z using (id) order by a.id, id",
                format!(
                    "SELECT DISTINCT {key} AS ID\u{1f}0, A.ID AS K {join} ORDER BY A.ID, ID\u{1f}0"
                ),
            ),
            (
                "select id as k from a full join z using (id) order by a.id",
                format!("SELECT {key} AS K {join} ORDER BY A.ID"),
            ),
        ] {
            assert_eq!(engine(sql).unwrap().replace('"', ""), want, "{sql}");
        }
        assert_eq!(
            code("select id, a.id from a full join z using (id) order by z.id, id"),
            "002028"
        );
    }

    #[test]
    fn a_wildcard_that_repeats_a_name_is_written_out() {
        let q =
            "SELECT A.ID AS ID, A.X AS X, Z.ID AS ID\u{1f}2, Z.Y AS Y FROM A JOIN Z ON A.ID = Z.ID";
        let list = "Q.ID AS ID, Q.X AS X, Q.ID\u{1f}2 AS ID\u{1f}2, Q.Y AS Y";
        for (sql, want) in [
            (
                "select * from (select * from a join z on a.id = z.id) q natural join w",
                format!("SELECT {list}, W.W AS W FROM ({q}) Q JOIN W ON true"),
            ),
            (
                "select * from (select * from (select * from a join z on a.id = z.id)) q natural join w",
                format!(
                    "SELECT {list}, W.W AS W FROM (SELECT \u{1f}q01.ID AS ID, \u{1f}q01.X AS X, \
                     \u{1f}q01.ID\u{1f}2 AS ID\u{1f}2, \u{1f}q01.Y AS Y FROM ({q}) AS \u{1f}q01) Q JOIN W ON true"
                ),
            ),
            // The engine compares the sides of these by name.
            (
                "select id, x, id as j, y from a natural join z intersect select * from a join z on a.id = z.id",
                format!(
                    "SELECT A.ID AS ID, X AS X, A.ID AS J, Y AS Y FROM A JOIN Z ON A.ID = Z.ID INTERSECT {q}"
                ),
            ),
            (
                "select * from a join z on a.id = z.id except select id, x, id as j, y from a natural join z",
                format!(
                    "{q} EXCEPT SELECT A.ID AS ID, X AS X, A.ID AS J, Y AS Y FROM A JOIN Z ON A.ID = Z.ID"
                ),
            ),
            // Not where no name is read.
            (
                "select * from a join z on a.id = z.id where exists (select id from a natural join z)",
                "SELECT * FROM A JOIN Z ON A.ID = Z.ID WHERE EXISTS \
                 (SELECT A.ID AS ID FROM A JOIN Z ON A.ID = Z.ID)"
                    .to_string(),
            ),
        ] {
            assert_eq!(engine(sql).unwrap().replace('"', ""), want, "{sql}");
        }
    }

    #[test]
    fn the_columns_of_a_subquery_without_an_alias_are_known() {
        for inner in [
            "select * from (select id, x from a)",
            "select * from (select id, x from a) limit 5",
            "select * from (select id, x from a) union all select * from a",
            "select * exclude (k) from (select id, k, x from m)",
            "select id, x from (select * from (select * from a))",
        ] {
            let got = engine(&format!("select * from ({inner}) q natural join z")).unwrap();
            assert!(
                got.replace('"', "")
                    .starts_with("SELECT Q.ID AS ID, Q.X AS X, Z.Y AS Y FROM ("),
                "{got}"
            );
        }
        for sql in [
            "with s as (select * from (select id, x from a)), t as (select * from z) \
             select * from s natural join t",
            "select id from a join z using (id) cross join (select * from (select 1 as w)) q",
            "select * exclude (x) from (select * from (select id, x from a)) q join z using (id)",
            "select * from (select *, 1 as c from (select id, x from a)) q natural join z",
        ] {
            engine(sql).unwrap();
        }
    }

    #[test]
    fn a_date_part_is_no_key() {
        check(&[(
            "select date_trunc(id, id) from a full join z using (id)",
            "SELECT date_trunc('ID', coalesce(A.ID, Z.ID)) AS DATE_TRUNC(ID, ID) FROM A \
             FULL JOIN Z ON A.ID = Z.ID",
        )]);
    }

    #[test]
    fn unknown_columns_are_used_only_where_the_meaning_is_certain() {
        check(&[
            (
                "select * from u join a using (id)",
                "SELECT U.ID AS ID, U.* EXCLUDE (ID), A.X AS X FROM U JOIN A ON U.ID = A.ID",
            ),
            (
                "select id from u join a using (id)",
                "SELECT U.ID AS ID FROM U JOIN A ON U.ID = A.ID",
            ),
        ]);
        for sql in [
            "select * from u natural join a",
            "select * from a join u on a.id = u.id join z using (id)",
            "select id from a join z using (id) join u on a.x = u.x",
            "select * exclude (x) from u join a using (id)",
            "select 1 from a join z using (id) where exists (select 1 from u where id = 1)",
        ] {
            assert_eq!(code(sql), "SNOWMOCK-0001", "{sql}");
        }
    }

    #[test]
    fn errors_for_keys_that_are_missing_or_ambiguous() {
        for (sql, want) in [
            ("select * from a join z using (nope)", "002004"),
            ("select * from a join z using (x)", "002004"),
            (
                "select * from a join z on a.x = z.y join k using (id)",
                "002028",
            ),
            (
                "select id from a join z using (id) join k on a.x = k.k",
                "002028",
            ),
            ("select * from a q join a q using (id)", "002027"),
            ("select * from a q join z q using (id)", "002027"),
            // Only two written aliases are recorded.
            ("select * from a join a using (id)", "SNOWMOCK-0001"),
            ("select * from a join z a using (id)", "SNOWMOCK-0001"),
            (
                "select * from (select 1 as id) q join a q using (id)",
                "SNOWMOCK-0001",
            ),
            // Snowflake takes no alias here, whatever is joined inside.
            ("select q.id from (a full join z using (id)) as q", "000989"),
            (
                "select * from (a cross join w) q join z using (id)",
                "000989",
            ),
            // As over one table.
            ("select * exclude (nope) from a join z using (id)", "001431"),
            // In a CTE of such a statement too.
            (
                "with r as (select * from a join z on a.id = z.id), s as (select * exclude (id) from r) \
                 select x, y from s natural join (select 7 as o)",
                "002028",
            ),
            (
                "select * from (select * exclude (nope) from (select * from a)) q natural join z",
                "001431",
            ),
            ("select * from a join z using (id, id)", "002025"),
            ("select * from a join z using (w.nope)", "002004"),
            ("select * ilike 'nope' from a join z using (id)", "001080"),
            (
                "select * replace (0 as nope) from a join z using (id)",
                "001431",
            ),
            (
                "select * exclude (x) replace (0 as x) from a join z using (id)",
                "001431",
            ),
            (
                "select * exclude (z.x) from a join z using (id)",
                "SNOWMOCK-0001",
            ),
            (
                "select x from a union all select y from z \
                 order by x * (select id from a join z using (id))",
                "SNOWMOCK-0001",
            ),
        ] {
            assert_eq!(code(sql), want, "{sql}");
        }
    }

    #[test]
    fn a_wildcards_ilike_takes_any_case_and_escapes() {
        for (pattern, name, want) in [
            ("%id%", "X_ID", true),
            ("ID", "X_ID", false),
            ("low", "low", true),
            ("LOW", "low", true),
            ("_", "X", true),
            ("_", "ID", false),
            ("", "X", false),
            ("%", "X", true),
            ("x\\_id", "X_ID", true),
            ("x\\_id", "XAID", false),
            ("x_id", "XAID", true),
            ("%a%b", "ACABB", true),
            ("%a%b", "ACABC", false),
        ] {
            assert_eq!(
                super::is_like(&super::like_pattern(pattern), name),
                want,
                "{pattern} {name}"
            );
        }
    }

    #[test]
    fn a_qualifier_in_the_list_is_ignored() {
        for list in ["a.id", "z.id", "nowhere.id"] {
            assert_eq!(
                engine(&format!("select * from a join z using ({list})")).unwrap(),
                engine("select * from a join z using (id)").unwrap(),
                "{list}"
            );
        }
    }

    #[test]
    fn statements_without_such_a_join_stay_as_they_are() {
        check(&[(
            "select * from a join z on a.id = z.id where x in (select x from m)",
            "SELECT * FROM A JOIN Z ON A.ID = Z.ID WHERE X IN (SELECT X AS X FROM M)",
        )]);
    }
}
