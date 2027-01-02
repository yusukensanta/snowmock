//! The keys of inner `USING` and `NATURAL` joins in the statement for the engine
//! (#582), and other names for tables where a column would be read from the
//! wrong one (#567).
//!
//! Which table a qualified column is of is worked out as Snowflake scopes names:
//! the innermost query with a table that the qualifier can name has it. A table
//! with an alias is named by the alias only, another by as many of the last
//! parts of its full name as the column has.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;
use std::rc::Rc;

use crate::walk::{Visit, VisitMut, visit_expressions};
use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{
    Expr, Function, FunctionArg, FunctionArgExpr, FunctionArguments, GroupByExpr, Ident,
    ObjectName, Query, Select, SelectItem, SelectItemQualifiedWildcardKind, SetExpr, TableFactor,
    TableWithJoins, Value, Visitor, VisitorMut,
};
use sqlparser::tokenizer::Location;

use crate::merge::{TARGET, is_added};
use crate::names::ObjName;
use crate::query::{SqlQuery, column_name, parts};
use crate::using::{new_alias, quoted, unknown};

// With a control character, so that no name that a user writes is one of these.
const TABLE_SUFFIX: &str = "\u{1e}__SNOWMOCK_TABLE";
const KEY_SUFFIX: &str = "\u{1e}__SNOWMOCK_KEY";
const INNER_SUFFIX: &str = "\u{1e}__SNOWMOCK_INNER";
const HIDING_SUFFIX: &str = "\u{1e}__SNOWMOCK_ALIAS";

/// The text of an error without the made-up names that tables are given here.
#[must_use]
pub fn written_names(message: &str) -> String {
    let mut text = message.replace(TABLE_SUFFIX, "");
    for suffix in [
        KEY_SUFFIX,
        INNER_SUFFIX,
        HIDING_SUFFIX,
        crate::calls::BODY_SUFFIX,
        crate::time_travel::VERSION_SUFFIX,
    ] {
        while let Some(at) = text.find(suffix) {
            let rest = &text[at + suffix.len()..];
            let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
            let end = at + suffix.len() + digits;
            text.replace_range(at..end, "");
            unquote(&mut text, at);
        }
    }
    text
}

/// Takes away the quotes around the name that ends at `end`, which the engine
/// wrote for the made-up part of it.
fn unquote(text: &mut String, end: usize) {
    if !text[end..].starts_with('"') {
        return;
    }
    let plain = |c: char| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_';
    let start = text[..end].trim_end_matches(plain).len();
    if text[..start].ends_with('"') {
        text.remove(end);
        text.remove(start - 1);
    }
}

/// A table of a FROM, by what can qualify its columns.
#[derive(Clone, PartialEq)]
enum Table {
    Alias(String),
    /// The alias of the table that a statement changes, or one that a `MERGE` adds
    /// to its source: it stands for the table's full name too.
    Target(String),
    /// The full name of a table that has no alias.
    Full(Vec<String>),
}

impl Table {
    /// The name that a column of it can have for its qualifier.
    fn name(&self) -> &str {
        match self {
            Self::Alias(alias) | Self::Target(alias) => alias,
            Self::Full(full) => full.last().map_or("", String::as_str),
        }
    }

    /// Whether `qualifier` can name it.
    fn is_named(&self, qualifier: &[Ident]) -> bool {
        match self {
            Self::Alias(alias) | Self::Target(alias) => {
                matches!(qualifier, [one] if one.value == *alias)
            }
            Self::Full(name) => !qualifier.is_empty() && ends(name, qualifier),
        }
    }

    /// Whether the engine can take a column with `qualifier`, of a table further
    /// out, for one of this table's: an alias takes a full name that ends in it
    /// too.
    fn hides(&self, qualifier: &[Ident]) -> bool {
        match self {
            Self::Alias(alias) | Self::Target(alias) => {
                qualifier.last().is_some_and(|last| last.value == *alias)
            }
            Self::Full(_) => self.is_named(qualifier),
        }
    }
}

/// Whether `ids` can name `full`.
fn ends(full: &[String], ids: &[Ident]) -> bool {
    let mut pairs = full.iter().rev().zip(ids.iter().rev());
    full.len() >= ids.len() && pairs.all(|(part, id)| *part == id.value)
}

/// The tables of each query around a place, the outermost first.
type Levels = Vec<Vec<Table>>;

/// The query around a place, by its level, and the table that a column with
/// this qualifier is of.
fn bound<'l>(levels: &'l Levels, qualifier: &[Ident]) -> Option<(usize, &'l Table)> {
    levels.iter().enumerate().rev().find_map(|(level, tables)| {
        let table = tables.iter().find(|table| table.is_named(qualifier))?;
        Some((level, table))
    })
}

/// The qualifier and the column of `expr`, when it is a qualified column.
fn qualified(expr: &Expr) -> Option<&[Ident]> {
    match expr {
        Expr::CompoundIdentifier(ids) => ids.split_last().map(|(_, qualifier)| qualifier),
        _ => None,
    }
}

/// How the tables of a statement are named.
#[derive(Clone, Copy)]
struct Naming<'a> {
    sql: &'a SqlQuery,
    resolve: &'a dyn Fn(&ObjName) -> ObjName,
}

impl Naming<'_> {
    fn table(&self, factor: &TableFactor) -> Option<Table> {
        match factor {
            TableFactor::Table {
                alias: Some(a),
                name,
                ..
            } if parts(name).last().is_some_and(|n| n == TARGET) || is_added(&a.name) => {
                Some(Table::Target(a.name.value.clone()))
            }
            TableFactor::Derived { alias: Some(a), .. } if is_added(&a.name) => {
                Some(Table::Target(a.name.value.clone()))
            }
            TableFactor::Table { alias: Some(a), .. }
            | TableFactor::Derived { alias: Some(a), .. }
            | TableFactor::Function { alias: Some(a), .. }
            | TableFactor::TableFunction { alias: Some(a), .. } => {
                Some(Table::Alias(a.name.value.clone()))
            }
            TableFactor::Table { name, .. } => Some(self.unaliased(name)),
            _ => None,
        }
    }

    fn unaliased(&self, name: &ObjectName) -> Table {
        let written = parts(name);
        match written.as_slice() {
            [one] if self.sql.is_cte(name) => Table::Alias(one.clone()),
            _ => Table::Full((self.resolve)(&ObjName(written)).0),
        }
    }

    /// The tables of the FROM of one SELECT, without those further in.
    fn tables(&self, select: &Select) -> Vec<Table> {
        fn of(naming: &Naming<'_>, tables: &TableWithJoins, found: &mut Vec<Table>) {
            let joined = tables.joins.iter().map(|join| &join.relation);
            for factor in std::iter::once(&tables.relation).chain(joined) {
                match factor {
                    TableFactor::NestedJoin {
                        table_with_joins, ..
                    } => of(naming, table_with_joins, found),
                    _ => found.extend(naming.table(factor)),
                }
            }
        }
        let mut found = Vec::new();
        for tables in &select.from {
            of(self, tables, &mut found);
        }
        found
    }
}

/// The scopes around a place as a visitor passes through: a query's, or for a
/// `UNION`, `INTERSECT` or `EXCEPT` that of each SELECT in it.
#[derive(Clone, Default)]
struct Scopes {
    levels: Levels,
    /// For each query around, whether each SELECT in it has a scope of its own.
    split: Vec<bool>,
    /// For each query around and each SELECT with a scope, the queries in it
    /// that don't see its tables: its CTEs and the subqueries of its FROM that
    /// aren't `LATERAL`.
    blind: Vec<Vec<*const Query>>,
    /// For each query around, the tables it doesn't see, to put back after it.
    hidden: Vec<Option<Vec<Table>>>,
}

/// The subqueries of the FROM of `select` that don't see the tables beside them.
fn derived(select: &Select, found: &mut Vec<*const Query>) {
    fn of(tables: &TableWithJoins, found: &mut Vec<*const Query>) {
        let joined = tables.joins.iter().map(|join| &join.relation);
        for factor in std::iter::once(&tables.relation).chain(joined) {
            match factor {
                TableFactor::Derived {
                    lateral: false,
                    subquery,
                    ..
                } => found.push(std::ptr::from_ref(&**subquery)),
                TableFactor::NestedJoin {
                    table_with_joins, ..
                } => of(table_with_joins, found),
                _ => {}
            }
        }
    }
    for tables in &select.from {
        of(tables, found);
    }
}

impl Scopes {
    /// The scope of `select`, where the visit starts there.
    fn of_select(naming: Naming<'_>, select: &Select) -> Self {
        let mut blind = Vec::new();
        derived(select, &mut blind);
        Self {
            levels: vec![naming.tables(select)],
            split: vec![false],
            blind: vec![blind],
            hidden: vec![None],
        }
    }

    /// The tables that `query`'s own scope has.
    fn of_query(naming: Naming<'_>, query: &Query) -> Vec<Table> {
        match &*query.body {
            SetExpr::Select(select) => naming.tables(select),
            _ => Vec::new(),
        }
    }

    fn enter(&mut self, naming: Naming<'_>, query: &Query) {
        let at: *const Query = query;
        let unseen = self.blind.last().is_some_and(|blind| blind.contains(&at));
        let hidden = self.levels.last_mut().filter(|_| unseen);
        self.hidden.push(hidden.map(std::mem::take));
        self.levels.push(Self::of_query(naming, query));
        self.split
            .push(matches!(&*query.body, SetExpr::SetOperation { .. }));
        let mut blind = Vec::new();
        if let Some(with) = &query.with {
            blind.extend(
                with.cte_tables
                    .iter()
                    .map(|cte| std::ptr::from_ref(&*cte.query)),
            );
        }
        if let SetExpr::Select(select) = &*query.body {
            derived(select, &mut blind);
        }
        self.blind.push(blind);
    }

    fn leave(&mut self) {
        self.levels.pop();
        self.split.pop();
        self.blind.pop();
        if let (Some(Some(tables)), Some(top)) = (self.hidden.pop(), self.levels.last_mut()) {
            *top = tables;
        }
    }

    fn enter_select(&mut self, naming: Naming<'_>, select: &Select) {
        if self.split.last() == Some(&true) {
            self.levels.push(naming.tables(select));
            let mut blind = Vec::new();
            derived(select, &mut blind);
            self.blind.push(blind);
        }
    }

    fn leave_select(&mut self) {
        if self.split.last() == Some(&true) {
            self.levels.pop();
            self.blind.pop();
        }
    }
}

/// The name of a source, and its columns when known.
pub(crate) type Replaced = (Vec<String>, Option<Rc<Vec<String>>>);

/// Puts the left key in the place of the right column of an inner `USING` or
/// `NATURAL` join. To Snowflake they are one column, with the left one's value and
/// type, in every clause and subquery (recorded 2026-12-26, #551, #582). Other
/// joins, and an `ON` that the query writes, keep both.
pub(crate) struct OneKey<'a> {
    naming: Naming<'a>,
    /// Each right column by its full name, and what stands for it.
    pub(crate) keys: Vec<(Vec<String>, Expr)>,
    /// The sources of those columns, for `f(t.*)`.
    pub(crate) tables: Vec<Replaced>,
    /// The scopes of the subqueries around.
    inner: Scopes,
    /// The tables given another name so far, in the whole statement.
    renamed: Rc<Cell<usize>>,
    /// The first place where a key couldn't be put.
    failed: Option<SfError>,
}

impl<'a> OneKey<'a> {
    pub(crate) fn new(
        sql: &'a SqlQuery,
        resolve: &'a dyn Fn(&ObjName) -> ObjName,
        renamed: Rc<Cell<usize>>,
    ) -> Self {
        Self {
            naming: Naming { sql, resolve },
            keys: Vec::new(),
            tables: Vec::new(),
            inner: Scopes::default(),
            renamed,
            failed: None,
        }
    }

    pub(crate) fn put(&mut self, node: &mut impl VisitMut) -> SfResult<()> {
        if !self.keys.is_empty() {
            let _ = node.visit(self);
        }
        self.failed.take().map_or(Ok(()), Err)
    }

    /// What stands for the column `ids`, unless it is of a subquery's own table.
    fn key(&self, levels: &Levels, ids: &[Ident]) -> Option<&Expr> {
        let (_, qualifier) = ids.split_last()?;
        let (_, one) = self.keys.iter().find(|(name, _)| ends(name, ids))?;
        bound(levels, qualifier).is_none().then_some(one)
    }

    /// Gives the tables `tables` of the scope `node` that hide one that a key is
    /// read from another name. `scopes` are those around `node`, and its own
    /// where the visit of `node` doesn't enter it.
    fn uncover(&mut self, node: &mut impl VisitMut, mut tables: Vec<Table>, own: Option<&Scopes>) {
        if self.keys.is_empty() || tables.is_empty() {
            return;
        }
        let mut scopes = self.inner.clone();
        if let Some(own) = own {
            scopes.levels.extend(own.levels.clone());
            scopes.split.extend(own.split.clone());
            scopes.blind.extend(own.blind.clone());
            scopes.hidden.extend(own.hidden.clone());
        }
        let mut reads = Reads {
            one_key: self,
            scopes,
        };
        // `Reads` only looks.
        if VisitMut::visit(node, &mut reads).is_continue() {
            return;
        }
        let mut qualifiers = Vec::new();
        for (_, one) in &self.keys {
            let _ = visit_expressions(one, |expr| {
                qualifiers.extend(qualified(expr).map(<[Ident]>::to_vec));
                ControlFlow::<()>::Continue(())
            });
        }
        for qualifier in qualifiers {
            while let Some(at) = tables.iter().position(|t| t.hides(&qualifier)) {
                let name = tables[at].name();
                self.renamed.set(self.renamed.get() + 1);
                let to = format!("{name}{KEY_SUFFIX}{}", self.renamed.get());
                // The names of `tables` are those of before this renaming.
                let mut scopes = own.cloned().unwrap_or_default();
                if let Some(top) = scopes.levels.last_mut() {
                    top.clone_from(&tables);
                }
                let mut rename = Rename {
                    naming: self.naming,
                    from: &tables[at],
                    to: &to,
                    scopes,
                };
                let _ = VisitMut::visit(node, &mut rename);
                tables[at] = Table::Alias(to);
            }
        }
    }

    /// Puts the left key in the place of `expr`, a qualified column.
    fn column(&self, expr: &mut Expr) {
        if let Expr::CompoundIdentifier(ids) = expr
            && let Some(one) = self.key(&self.inner.levels, ids)
        {
            *expr = one.clone();
        }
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
            let ids = idents(table);
            let found = self.tables.iter().find(|(name, _)| ends(name, &ids));
            let Some((_, columns)) = found else {
                args.push(arg.clone());
                continue;
            };
            if bound(&self.inner.levels, &ids).is_some() {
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
                    let name = Expr::value(name);
                    args.push(FunctionArg::Unnamed(FunctionArgExpr::Expr(name)));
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

fn idents(name: &ObjectName) -> Vec<Ident> {
    name.0
        .iter()
        .filter_map(|p| p.as_ident().cloned())
        .collect()
}

impl VisitorMut for OneKey<'_> {
    type Break = ();

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        let tables = Scopes::of_query(self.naming, query);
        self.uncover(query, tables, None);
        self.inner.enter(self.naming, query);
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &mut Query) -> ControlFlow<()> {
        self.inner.leave();
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, select: &mut Select) -> ControlFlow<()> {
        if self.inner.split.last() == Some(&true) {
            let own = Scopes::of_select(self.naming, select);
            let tables = self.naming.tables(select);
            self.uncover(select, tables, Some(&own));
        }
        self.inner.enter_select(self.naming, select);
        ControlFlow::Continue(())
    }

    fn post_visit_select(&mut self, _: &mut Select) -> ControlFlow<()> {
        self.inner.leave_select();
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

/// Stops at a column or a `t.*` that a left key is put into.
struct Reads<'k, 'a> {
    one_key: &'k OneKey<'a>,
    scopes: Scopes,
}

impl VisitorMut for Reads<'_, '_> {
    type Break = ();

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        self.scopes.enter(self.one_key.naming, query);
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &mut Query) -> ControlFlow<()> {
        self.scopes.leave();
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, select: &mut Select) -> ControlFlow<()> {
        self.scopes.enter_select(self.one_key.naming, select);
        ControlFlow::Continue(())
    }

    fn post_visit_select(&mut self, _: &mut Select) -> ControlFlow<()> {
        self.scopes.leave_select();
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        let reads = match expr {
            Expr::CompoundIdentifier(ids) => self.one_key.key(&self.scopes.levels, ids).is_some(),
            Expr::Function(Function {
                args: FunctionArguments::List(list),
                ..
            }) => list.args.iter().any(|arg| {
                let FunctionArg::Unnamed(FunctionArgExpr::QualifiedWildcard(table)) = arg else {
                    return false;
                };
                let ids = idents(table);
                let mut replaced = self.one_key.tables.iter();
                replaced.any(|(name, _)| ends(name, &ids))
                    && bound(&self.scopes.levels, &ids).is_none()
            }),
            _ => false,
        };
        if reads {
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    }
}

/// Gives the table `from` of a query the name `to`, and with it the columns that
/// are of that table.
struct Rename<'n, 'a> {
    naming: Naming<'a>,
    from: &'n Table,
    to: &'n str,
    /// The scopes from the renamed table's inwards.
    scopes: Scopes,
}

impl Rename<'_, '_> {
    fn is_of(&self, qualifier: &[Ident]) -> bool {
        bound(&self.scopes.levels, qualifier)
            .is_some_and(|(level, table)| level == 0 && table == self.from)
    }

    /// The name in a `t.*`.
    fn name(&self, name: &mut ObjectName) {
        if self.is_of(&idents(name)) {
            *name = ObjectName::from(vec![quoted(self.to)]);
        }
    }
}

impl VisitorMut for Rename<'_, '_> {
    type Break = ();

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        self.scopes.enter(self.naming, query);
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &mut Query) -> ControlFlow<()> {
        self.scopes.leave();
        ControlFlow::Continue(())
    }

    fn post_visit_select(&mut self, _: &mut Select) -> ControlFlow<()> {
        self.scopes.leave_select();
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &mut TableFactor) -> ControlFlow<()> {
        if self.scopes.levels.len() != 1 || self.naming.table(factor).as_ref() != Some(self.from) {
            return ControlFlow::Continue(());
        }
        if let TableFactor::Table { alias, .. }
        | TableFactor::Derived { alias, .. }
        | TableFactor::Function { alias, .. }
        | TableFactor::TableFunction { alias, .. } = factor
        {
            match alias {
                Some(alias) => alias.name = quoted(self.to),
                None => *alias = Some(new_alias(self.to)),
            }
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, select: &mut Select) -> ControlFlow<()> {
        self.scopes.enter_select(self.naming, select);
        for item in &mut select.projection {
            if let SelectItem::QualifiedWildcard(
                SelectItemQualifiedWildcardKind::ObjectName(name),
                _,
            ) = item
            {
                self.name(name);
            }
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        match expr {
            Expr::CompoundIdentifier(ids) => {
                if let Some((column, qualifier)) = ids.split_last()
                    && self.is_of(qualifier)
                {
                    *ids = vec![quoted(self.to), column.clone()];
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

/// Gives every table of `query` that is called `name` another name, and with it
/// the columns that name it, so that a column called `name` is out of the way
/// (#567). Which column is which table's has to stay, so nothing changes where
/// a table without an alias shares the name with another table: the statement
/// then fails in the engine.
pub(crate) fn rename_table(query: &mut Query, name: &str) {
    let mut named = Named {
        name,
        unaliased: BTreeSet::new(),
        aliased: false,
    };
    let _ = Visit::visit(&*query, &mut named);
    let unaliased = named.unaliased.len();
    if unaliased > 1 || (unaliased == 1 && named.aliased) {
        return;
    }
    let to = format!("{name}{TABLE_SUFFIX}");
    let mut rename = RenameAll {
        name,
        to: &to,
        tables: named.unaliased.into_iter().collect(),
    };
    let _ = VisitMut::visit(query, &mut rename);
}

/// The tables that are called `name`.
struct Named<'n> {
    name: &'n str,
    /// The names, as written, of those without an alias.
    unaliased: BTreeSet<Vec<String>>,
    /// Whether an alias is `name` too.
    aliased: bool,
}

impl Visitor for Named<'_> {
    type Break = ();

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
        match factor {
            TableFactor::Table { alias: Some(a), .. }
            | TableFactor::Derived { alias: Some(a), .. }
            | TableFactor::Function { alias: Some(a), .. }
            | TableFactor::TableFunction { alias: Some(a), .. } => {
                self.aliased |= a.name.value == self.name;
            }
            TableFactor::Table { name, .. }
                if parts(name).last().is_some_and(|n| n == self.name) =>
            {
                self.unaliased.insert(parts(name));
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }
}

/// Renames for [`rename_table`].
struct RenameAll<'n> {
    name: &'n str,
    to: &'n str,
    /// The name of the table that gets an alias, whose longer names are written
    /// with it.
    tables: Vec<Vec<String>>,
}

impl RenameAll<'_> {
    fn is_it(&self, qualifier: &[Ident]) -> bool {
        match qualifier {
            [one] => one.value == self.name,
            _ => self.tables.iter().any(|table| {
                let mut pairs = table.iter().rev().zip(qualifier.iter().rev());
                !qualifier.is_empty() && pairs.all(|(part, id)| *part == id.value)
            }),
        }
    }

    fn name(&self, name: &mut ObjectName) {
        if self.is_it(&idents(name)) {
            *name = ObjectName::from(vec![quoted(self.to)]);
        }
    }
}

impl VisitorMut for RenameAll<'_> {
    type Break = ();

    fn pre_visit_table_factor(&mut self, factor: &mut TableFactor) -> ControlFlow<()> {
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
            } if alias.name.value == self.name => alias.name = quoted(self.to),
            TableFactor::Table { name, alias, .. }
                if alias.is_none() && parts(name).last().is_some_and(|n| n == self.name) =>
            {
                *alias = Some(new_alias(self.to));
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, select: &mut Select) -> ControlFlow<()> {
        for item in &mut select.projection {
            if let SelectItem::QualifiedWildcard(
                SelectItemQualifiedWildcardKind::ObjectName(name),
                _,
            ) = item
            {
                self.name(name);
            }
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        match expr {
            Expr::CompoundIdentifier(ids) => {
                if let Some((column, qualifier)) = ids.split_last()
                    && self.is_it(qualifier)
                {
                    *ids = vec![quoted(self.to), column.clone()];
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

/// Gives each table in a subquery or a CTE inside a `LATERAL` a name of its own.
///
/// The engine moves a comparison with a column from outside the `LATERAL` out of
/// there with the column names it has inside. A table outside with the same name
/// would take it, and every row would count for each outer row, without an error
/// (#615). With a name of its own the engine gives the right rows or doesn't find
/// the column (`000904`).
pub(crate) fn rename_further_in(
    query: &mut Query,
    sql: &SqlQuery,
    resolve: &dyn Fn(&ObjName) -> ObjName,
) {
    let mut laterals = Laterals::default();
    let _ = Visit::visit(&*query, &mut laterals);
    if laterals.further_in.is_empty() {
        return;
    }
    let mut apart = Apart {
        naming: Naming { sql, resolve },
        queries: laterals.further_in,
        named: laterals.named,
        renamed: 0,
    };
    let _ = VisitMut::visit(query, &mut apart);
}

/// Finds the queries in a `LATERAL` that the engine moves comparisons out of.
#[derive(Default)]
struct Laterals {
    /// How many `LATERAL`s are around.
    depth: usize,
    /// For each subquery in FROM around, whether it is a `LATERAL`.
    factors: Vec<bool>,
    /// For each query around, whether it is one of `further_in`.
    queries: Vec<bool>,
    /// The CTEs and the subqueries of FROMs inside a `LATERAL`, and all in them,
    /// with the name of each CTE or subquery that has one.
    further_in: BTreeMap<*const Query, Option<String>>,
    /// How many tables of the statement are called each name.
    named: BTreeMap<String, usize>,
}

impl Visitor for Laterals {
    type Break = ();

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
        let name = match factor {
            TableFactor::Table { alias: Some(a), .. }
            | TableFactor::Derived { alias: Some(a), .. }
            | TableFactor::Function { alias: Some(a), .. }
            | TableFactor::TableFunction { alias: Some(a), .. } => Some(a.name.value.clone()),
            TableFactor::Table { name, .. } => parts(name).pop(),
            _ => None,
        };
        if let Some(name) = name {
            *self.named.entry(name).or_default() += 1;
        }
        if let TableFactor::Derived {
            lateral,
            subquery,
            alias,
            ..
        } = factor
        {
            if self.depth > 0 && !lateral {
                let alias = alias.as_ref().filter(|a| a.columns.is_empty());
                let name = alias.map(|a| a.name.value.clone());
                self.further_in
                    .insert(std::ptr::from_ref(&**subquery), name);
            }
            self.depth += usize::from(*lateral);
            self.factors.push(*lateral);
        }
        ControlFlow::Continue(())
    }

    fn post_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
        if matches!(factor, TableFactor::Derived { .. }) {
            self.depth -= usize::from(self.factors.pop() == Some(true));
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        let at = std::ptr::from_ref(query);
        // A query in parentheses, or a subquery of an expression, goes with the
        // one it is in.
        if self.queries.last() == Some(&true) {
            self.further_in.entry(at).or_default();
        }
        self.queries.push(self.further_in.contains_key(&at));
        if let Some(with) = query.with.as_ref().filter(|_| self.depth > 0) {
            for cte in &with.cte_tables {
                let name = cte.alias.columns.is_empty();
                let name = name.then(|| cte.alias.name.value.clone());
                self.further_in
                    .insert(std::ptr::from_ref(&*cte.query), name);
            }
        }
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
        self.queries.pop();
        ControlFlow::Continue(())
    }
}

/// Whether `select` gives the columns of one table as they are.
fn gives_its_table(select: &Select) -> bool {
    let plain = |item: &SelectItem| match item {
        SelectItem::Wildcard(options) => {
            options.opt_exclude.is_none()
                && options.opt_replace.is_none()
                && options.opt_rename.is_none()
                && options.opt_ilike.is_none()
                && options.opt_except.is_none()
        }
        SelectItem::ExprWithAlias {
            expr: Expr::CompoundIdentifier(ids),
            alias,
        } => ids.last().is_some_and(|column| column.value == alias.value),
        _ => false,
    };
    matches!(select.from.as_slice(), [one] if one.joins.is_empty())
        && matches!(&select.group_by, GroupByExpr::Expressions(by, _) if by.is_empty())
        && select.projection.iter().all(plain)
}

/// Renames for [`rename_further_in`].
struct Apart<'a> {
    naming: Naming<'a>,
    /// The queries whose tables are renamed. A visit changes names only, so
    /// each stays where it is.
    queries: BTreeMap<*const Query, Option<String>>,
    /// How many tables of the statement are called each name.
    named: BTreeMap<String, usize>,
    renamed: usize,
}

impl Apart<'_> {
    /// Renames the tables `tables` of the scope `node`; `scopes` is that scope
    /// where the visit of `node` doesn't enter it.
    fn tables(&mut self, node: &mut impl VisitMut, tables: &[Table], scopes: &Scopes) {
        for (at, table) in tables.iter().enumerate() {
            let name = table.name();
            self.renamed += 1;
            let to = format!("{name}{INNER_SUFFIX}{}", self.renamed);
            let mut scopes = scopes.clone();
            // The tables before this one have their new names by now.
            if let Some(top) = scopes.levels.last_mut() {
                for (renamed, old) in top.iter_mut().zip(tables).take(at) {
                    renamed.clone_from(old);
                }
            }
            let mut rename = Rename {
                naming: self.naming,
                from: table,
                to: &to,
                scopes,
            };
            let _ = VisitMut::visit(node, &mut rename);
        }
    }

    fn branches(&mut self, body: &mut SetExpr) {
        match body {
            SetExpr::Select(select) => {
                let tables = self.naming.tables(select);
                let scopes = Scopes::of_select(self.naming, select);
                self.tables(select.as_mut(), &tables, &scopes);
            }
            SetExpr::SetOperation { left, right, .. } => {
                self.branches(left);
                self.branches(right);
            }
            _ => {}
        }
    }
}

impl VisitorMut for Apart<'_> {
    type Break = ();

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        let Some(around) = self.queries.get(&std::ptr::from_ref(query)) else {
            return ControlFlow::Continue(());
        };
        match &*query.body {
            SetExpr::Select(select) => {
                let tables = self.naming.tables(select);
                // The moved name is then found on the subquery, or the CTE,
                // whose columns are the table's, and nowhere else.
                if let (Some(around), [table]) = (around, tables.as_slice())
                    && table.name() == around
                    && self.named.get(around) == Some(&2)
                    && gives_its_table(select)
                {
                    return ControlFlow::Continue(());
                }
                self.tables(query, &tables, &Scopes::default());
            }
            _ => self.branches(&mut query.body),
        }
        ControlFlow::Continue(())
    }
}

/// Gives another name to each table whose alias the engine would take a full name
/// for (#627). In `FROM k g2 WHERE public.g2.id = …` the engine reads `g2.id` of
/// `k`; Snowflake reads the table `public.g2` further out, as an alias is named by
/// itself only.
pub(crate) fn uncover_full_names(
    query: &mut Query,
    sql: &SqlQuery,
    resolve: &dyn Fn(&ObjName) -> ObjName,
) {
    let mut names = LongNames {
        naming: Naming { sql, resolve },
        aliases: BTreeSet::new(),
        long: BTreeSet::new(),
    };
    let _ = Visit::visit(&*query, &mut names);
    if names.aliases.is_disjoint(&names.long) {
        return;
    }
    let mut full = FullNames {
        naming: Naming { sql, resolve },
        split: Vec::new(),
        renamed: 0,
    };
    let _ = VisitMut::visit(query, &mut full);
}

/// Fails where a data change has a longer name that ends in the alias of the
/// table it changes, or of a `MERGE` source, and isn't that table's: the engine
/// would read the alias's table (#756). Only a table that the statement names
/// without an alias has its full name there, as on Snowflake (recorded
/// 2026-12-26).
///
/// # Errors
/// `000904` for such a name.
pub(crate) fn check_changed_names(
    query: &Query,
    sql: &SqlQuery,
    resolve: &dyn Fn(&ObjName) -> ObjName,
) -> SfResult<()> {
    let naming = Naming { sql, resolve };
    let mut changed = Changed {
        naming,
        aliases: BTreeSet::new(),
    };
    let _ = Visit::visit(query, &mut changed);
    if changed.aliases.is_empty() {
        return Ok(());
    }
    let full = sql.short_names().iter();
    let mut names = ChangedNames {
        naming,
        scopes: Scopes::default(),
        full: full
            .map(|(written, alias)| (alias.clone(), resolve(written).0))
            .collect(),
        aliases: changed.aliases,
    };
    // `ChangedNames` only looks.
    let mut query = query.clone();
    match VisitMut::visit(&mut query, &mut names) {
        ControlFlow::Continue(()) => Ok(()),
        ControlFlow::Break(ids) => {
            let start = ids.first().map_or(Location::new(1, 1), |id| id.span.start);
            let name: Vec<&str> = ids.iter().map(|id| id.value.as_str()).collect();
            Err(SfError::new(
                "000904",
                "42000",
                format!(
                    "SQL compilation error: error line {} at position {}\ninvalid identifier '{}'",
                    start.line,
                    start.column.saturating_sub(1),
                    name.join(".")
                ),
            ))
        }
    }
}

/// The aliases that stand for a table that a statement changes or merges.
struct Changed<'a> {
    naming: Naming<'a>,
    aliases: BTreeSet<String>,
}

impl Visitor for Changed<'_> {
    type Break = ();

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
        if let Some(Table::Target(alias)) = self.naming.table(factor) {
            self.aliases.insert(alias);
        }
        ControlFlow::Continue(())
    }
}

/// Stops at the first name for [`check_changed_names`].
struct ChangedNames<'a> {
    naming: Naming<'a>,
    scopes: Scopes,
    aliases: BTreeSet<String>,
    /// The full name that each alias which has one stands for.
    full: BTreeMap<String, Vec<String>>,
}

impl VisitorMut for ChangedNames<'_> {
    type Break = Vec<Ident>;

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<Vec<Ident>> {
        self.scopes.enter(self.naming, query);
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &mut Query) -> ControlFlow<Vec<Ident>> {
        self.scopes.leave();
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, select: &mut Select) -> ControlFlow<Vec<Ident>> {
        self.scopes.enter_select(self.naming, select);
        ControlFlow::Continue(())
    }

    fn post_visit_select(&mut self, _: &mut Select) -> ControlFlow<Vec<Ident>> {
        self.scopes.leave_select();
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<Vec<Ident>> {
        if let Some(qualifier @ [_, .., last]) = qualified(expr)
            && self.aliases.contains(&last.value)
            && bound(&self.scopes.levels, qualifier).is_none()
            && !self
                .full
                .get(&last.value)
                .is_some_and(|full| ends(full, qualifier))
            && let Expr::CompoundIdentifier(ids) = expr
            // A sequence of that name, which is looked for elsewhere.
            && ids.last().is_none_or(|column| column.value != "NEXTVAL")
        {
            return ControlFlow::Break(ids.clone());
        }
        ControlFlow::Continue(())
    }
}

/// The aliases of a statement, and the tables that its longer qualifiers end in.
struct LongNames<'a> {
    naming: Naming<'a>,
    aliases: BTreeSet<String>,
    long: BTreeSet<String>,
}

impl Visitor for LongNames<'_> {
    type Break = ();

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
        if let TableFactor::Table { alias: Some(a), .. }
        | TableFactor::Derived { alias: Some(a), .. }
        | TableFactor::Function { alias: Some(a), .. }
        | TableFactor::TableFunction { alias: Some(a), .. } = factor
        {
            self.aliases.insert(a.name.value.clone());
        }
        // A CTE that is read without an alias is named like one.
        if let TableFactor::Table {
            alias: None, name, ..
        } = factor
            && let Table::Alias(cte) = self.naming.unaliased(name)
        {
            self.aliases.insert(cte);
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        if let Some([_, .., last]) = qualified(expr) {
            self.long.insert(last.value.clone());
        }
        ControlFlow::Continue(())
    }
}

/// Stops at a column that the engine would take for one of the alias `alias`,
/// which is of no table in the scopes.
struct Takes<'a> {
    naming: Naming<'a>,
    scopes: Scopes,
    alias: &'a str,
}

impl VisitorMut for Takes<'_> {
    type Break = ();

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        self.scopes.enter(self.naming, query);
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &mut Query) -> ControlFlow<()> {
        self.scopes.leave();
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, select: &mut Select) -> ControlFlow<()> {
        self.scopes.enter_select(self.naming, select);
        ControlFlow::Continue(())
    }

    fn post_visit_select(&mut self, _: &mut Select) -> ControlFlow<()> {
        self.scopes.leave_select();
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        if let Some(qualifier @ [_, .., last]) = qualified(expr)
            && last.value == self.alias
            && bound(&self.scopes.levels, qualifier).is_none()
        {
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    }
}

/// Renames for [`uncover_full_names`], a scope at a time from the outside in.
struct FullNames<'a> {
    naming: Naming<'a>,
    /// For each query around, whether each SELECT in it has a scope of its own.
    split: Vec<bool>,
    renamed: usize,
}

impl FullNames<'_> {
    /// Renames the aliases among `tables`, the scope of `node`; `own` is that
    /// scope where the visit of `node` doesn't enter it.
    fn scope(&mut self, node: &mut impl VisitMut, mut tables: Vec<Table>, own: Option<&Scopes>) {
        for at in 0..tables.len() {
            let Table::Alias(alias) = tables[at].clone() else {
                continue;
            };
            let mut scopes = own.cloned().unwrap_or_default();
            if let Some(top) = scopes.levels.last_mut() {
                top.clone_from(&tables);
            }
            let mut takes = Takes {
                naming: self.naming,
                scopes: scopes.clone(),
                alias: &alias,
            };
            // `Takes` only looks.
            if VisitMut::visit(node, &mut takes).is_continue() {
                continue;
            }
            self.renamed += 1;
            let to = format!("{alias}{HIDING_SUFFIX}{}", self.renamed);
            let mut rename = Rename {
                naming: self.naming,
                from: &tables[at],
                to: &to,
                scopes,
            };
            let _ = VisitMut::visit(node, &mut rename);
            tables[at] = Table::Alias(to);
        }
    }
}

impl VisitorMut for FullNames<'_> {
    type Break = ();

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        let tables = Scopes::of_query(self.naming, query);
        self.scope(query, tables, None);
        self.split
            .push(matches!(&*query.body, SetExpr::SetOperation { .. }));
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &mut Query) -> ControlFlow<()> {
        self.split.pop();
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, select: &mut Select) -> ControlFlow<()> {
        if self.split.last() == Some(&true) {
            let own = Scopes::of_select(self.naming, select);
            let tables = self.naming.tables(select);
            self.scope(select, tables, Some(&own));
        }
        ControlFlow::Continue(())
    }
}
