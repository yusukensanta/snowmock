//! Views inside a query.
//!
//! A view is a query with a name. Snowflake keeps the text of `CREATE VIEW`
//! and puts the view's query in place of each reference when it compiles a
//! statement that reads the view. snowmock does the same on the parsed query:
//! a reference to a view becomes a subquery in FROM that carries the view's
//! name as its alias, so `v.a` and `v.*` still mean the view.
//!
//! The service knows which names are views. It reads their definitions from
//! the catalog ([`view_definition`]), gives every table inside a definition
//! its full name from the view's own database and schema
//! ([`SqlQuery::qualified`]), and replaces the references
//! ([`SqlQuery::with_views`]).

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;

use crate::walk::{Visit, VisitMut, visit_expressions, visit_relations_mut};
use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{
    Expr, FunctionArg, FunctionArgExpr, FunctionArguments, Ident, ObjectName, ObjectNamePart,
    Query, Select, SelectItem, SelectItemQualifiedWildcardKind, SetExpr, SetQuantifier, Statement,
    TableAlias, TableAliasColumnDef, TableFactor, TableWithJoins, Value, Visitor, VisitorMut,
};

use crate::literals::Tokenizer;
use crate::names::ObjName;
use crate::query::{SqlQuery, column_ref, parts};
use crate::stage::source::mark;
use crate::{generic, limits, select};
use sqlparser::keywords::Keyword;
use sqlparser::tokenizer::Token;

/// Stops at a source that is neither a name nor a query.
struct Computed;

impl Visitor for Computed {
    type Break = ();

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
        match factor {
            TableFactor::Table { args: None, .. }
            | TableFactor::Derived { .. }
            | TableFactor::NestedJoin { .. } => ControlFlow::Continue(()),
            _ => ControlFlow::Break(()),
        }
    }
}

/// What [`SqlQuery::stars`] finds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stars {
    /// No `*`: the number of columns is that of the text.
    None,
    /// The query is `SELECT *` (or `t.*`) from one relation, in no order.
    Only,
    /// A `*` anywhere else.
    Some,
}

/// Stops at a `SELECT` with a `*` in its list.
struct Found<F>(F);

impl<F: Fn(&SelectItem) -> bool> Visitor for Found<F> {
    type Break = ();

    fn pre_visit_select(&mut self, select: &Select) -> ControlFlow<()> {
        if select.projection.iter().any(&self.0) {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    }
}

/// What `CREATE VIEW` defined: the view's query and the names it gives the
/// query's columns.
#[derive(Debug, Clone, PartialEq)]
pub struct ViewDefinition {
    /// The column names of `CREATE VIEW v (a, b)`, canonical; empty when the
    /// query names the columns.
    pub columns: Vec<String>,
    /// The query, with names as written in the definition.
    pub query: SqlQuery,
    /// Whether the query has a bind placeholder, which a view can't have.
    pub has_binds: bool,
    /// Whether an item of the outermost `SELECT` list is an expression without
    /// a name.
    pub has_unnamed: bool,
}

/// The comments of the column list in a view's stored definition, one for each
/// column; empty without a list. Only the text's tokens are read, not the
/// query, so its depth doesn't matter.
///
/// # Errors
/// As [`view_definition`] for what stands before the query.
pub fn view_comments(definition: &str) -> SfResult<Vec<Option<String>>> {
    let (columns, _) = generic::view_parts(definition)?;
    Ok(columns.into_iter().map(|(_, comment)| comment).collect())
}

/// Reads the definition that `CREATE VIEW` stored: everything after the
/// view's name and its leading `KEY = value` properties.
///
/// # Errors
/// `001003` / `42000` when the query does not parse, `SNOWMOCK-0001` for a
/// clause snowmock doesn't model and for a query that is too deep.
pub fn view_definition(definition: &str) -> SfResult<ViewDefinition> {
    let (columns, text) = generic::view_parts(definition)?;
    let columns = columns.into_iter().map(|(name, _)| name).collect();
    compile(columns, &text, |_| Ok(()))
}

/// Fails for a view's definition whose query is no query in any grammar: one
/// that doesn't start as a query does, whose brackets don't pair up, with
/// `ORDER SIBLINGS BY`, or with a test for a truth value. Other
/// errors can be grammar that only Snowflake knows, so they show when the view
/// is read.
///
/// # Errors
/// `001003` / `42000`.
pub fn check_view_start(definition: &str) -> SfResult<()> {
    // What stands before the query has errors of its own.
    let Ok((_, text)) = generic::view_parts(definition) else {
        return Ok(());
    };
    let Ok(tokens) = Tokenizer::new(&text).tokenize() else {
        return Ok(());
    };
    let unexpected = |found: &str| {
        Err(SfError::new(
            "001003",
            "42000",
            format!("SQL compilation error:\nsyntax error unexpected '{found}'."),
        ))
    };
    let mut tokens = tokens
        .iter()
        .filter(|token| !matches!(token, Token::Whitespace(_)));
    // `ORDER SIBLINGS BY` is in no query (recorded 2027-01-01, #1269). `ORDER`
    // is reserved, so the words are no names here.
    let words: Vec<&Token> = tokens.clone().collect();
    let keyword = |token: &Token, word: &str| {
        matches!(token, Token::Word(w)
            if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(word))
    };
    if words.windows(3).any(|three| {
        keyword(three[0], "ORDER") && keyword(three[1], "SIBLINGS") && keyword(three[2], "BY")
    }) {
        return unexpected("siblings");
    }
    let mut depth = 0_usize;
    match tokens.next() {
        Some(Token::LParen) => depth = 1,
        Some(Token::Word(word))
            if word.quote_style.is_none()
                && matches!(
                    word.keyword,
                    Keyword::SELECT | Keyword::WITH | Keyword::VALUES | Keyword::TABLE
                ) => {}
        Some(other) => return unexpected(&other.to_string()),
        None => return unexpected("<EOF>"),
    }
    for token in tokens {
        match token {
            Token::LParen => depth += 1,
            Token::RParen => match depth.checked_sub(1) {
                Some(less) => depth = less,
                None => return unexpected(")"),
            },
            _ => {}
        }
    }
    if depth > 0 {
        return unexpected("<EOF>");
    }
    // `IS TRUE` and the like, which only a view of an earlier version has.
    if let Ok(statements) = limits::parse(&text) {
        for statement in &statements {
            crate::truth_tests::check(statement, &text)?;
        }
    }
    Ok(())
}

/// Takes the parentheses off `AS ((query))`: the engine doesn't find the name
/// of a recursive query inside them.
fn unwrap_cte_body(statement: &mut Statement) {
    let Statement::Query(query) = statement else {
        return;
    };
    for cte in query.with.iter_mut().flat_map(|with| &mut with.cte_tables) {
        while let SetExpr::Query(inner) = cte.query.body.as_ref()
            && cte.query.with.is_none()
            && cte.query.order_by.is_none()
            && cte.query.limit_clause.is_none()
            && cte.query.fetch.is_none()
        {
            let inner = inner.clone();
            cte.query = inner;
        }
    }
}

/// The query of a view's stored definition, as written: what follows its `AS`.
///
/// # Errors
/// As [`view_definition`] for what stands before the query.
pub fn view_query(definition: &str) -> SfResult<String> {
    Ok(generic::view_parts(definition)?.1)
}

/// [`view_definition`] for `CREATE RECURSIVE VIEW name`, whose query is read
/// as `WITH RECURSIVE name (columns) AS (query) SELECT * FROM name` (recorded
/// 2026-12-28).
///
/// # Errors
/// As [`view_definition`].
pub fn recursive_view_definition(name: &str, definition: &str) -> SfResult<ViewDefinition> {
    let (columns, text) = generic::view_parts(definition)?;
    let columns: Vec<String> = columns.into_iter().map(|(name, _)| name).collect();
    // What the query itself is checked for, such as an item without a name.
    let written = compile(columns.clone(), &text, |_| Ok(()))?;
    if !columns.is_empty() && written.query.width().is_some_and(|n| n != columns.len()) {
        return Err(SfError::new(
            "001087",
            "42601",
            format!(
                "SQL compilation error:\nMismatch between number of columns produced by \
                 '{name}_RECURSIVE_CTE' and the number of aliases specified."
            ),
        ));
    }
    let quoted = |name: &str| format!("\"{}\"", name.replace('"', "\"\""));
    let name = quoted(name);
    let mut list = columns
        .iter()
        .map(|c| quoted(c))
        .collect::<Vec<_>>()
        .join(", ");
    if !list.is_empty() {
        list = format!("({list})");
    }
    // On its own line, as the query can end in a comment.
    let whole = format!("WITH RECURSIVE {name} {list} AS (\n{text}\n) SELECT * FROM {name}");
    Ok(ViewDefinition {
        has_unnamed: written.has_unnamed && columns.is_empty(),
        ..compile(columns, &whole, |statement| {
            unwrap_cte_body(statement);
            crate::cte_names::check(statement)
        })?
    })
}

fn compile(
    columns: Vec<String>,
    text: &str,
    prepare: impl FnOnce(&mut Statement) -> SfResult<()>,
) -> SfResult<ViewDefinition> {
    if matches!(mark(text)?, Cow::Owned(_)) {
        return Err(SfError::not_supported("a view that reads staged files"));
    }
    let mut statements = limits::parse(text)?;
    let (Some(mut statement), true) = (statements.pop(), statements.is_empty()) else {
        return Err(one_query());
    };
    crate::time_travel::settle(&mut statement)?;
    crate::connect_by::rewrite(&mut statement, text)?;
    prepare(&mut statement)?;
    let Statement::Query(query) = statement else {
        return Err(one_query());
    };
    // A clause that the engine would drop is refused in a view's query too (#354).
    crate::ignored::check(&query)?;
    crate::types::check_numbers(&query)?;
    crate::qualify::check(&query, text)?;
    crate::check_functions(&query)?;
    crate::window_frames::check(&query, text)?;
    select::reject_sign_stacks(&query)?;
    Ok(ViewDefinition {
        columns,
        has_binds: has_binds(&query),
        has_unnamed: has_unnamed(&query),
        query: SqlQuery::new(*query, text),
    })
}

fn one_query() -> SfError {
    SfError::new(
        "001003",
        "42000",
        "SQL compilation error:\nsyntax error: a view needs one query",
    )
}

fn has_binds(query: &Query) -> bool {
    visit_expressions(query, |e| match e {
        Expr::Value(v)
            if matches!(&v.value, Value::Placeholder(p)
            if p == "?" || p.starts_with(':')) =>
        {
            ControlFlow::Break(())
        }
        _ => ControlFlow::Continue(()),
    })
    .is_break()
}

/// Recorded on Snowflake on 2026-12-26: only the `SELECT` that the view starts
/// with counts, not one of a set operation, of a `WITH` or of a subquery.
fn has_unnamed(query: &Query) -> bool {
    let SetExpr::Select(select) = query.body.as_ref() else {
        return false;
    };
    select.projection.iter().any(|item| {
        matches!(item, SelectItem::UnnamedExpr(expr)
            if column_ref(expr).is_none()
                && !matches!(expr, Expr::Value(v) if matches!(v.value, Value::Placeholder(_))))
    })
}

fn quoted(name: &str) -> Ident {
    Ident::with_quote('"', name)
}

/// Gives the CTEs of a view's query other names (`names`: old to new). A
/// reference without an alias gets the old name as its alias, so that
/// `best.m` still means the CTE. Every table of the query has its full name
/// by now, so a name of one part is a CTE.
struct RenameCtes<'a> {
    names: &'a BTreeMap<String, String>,
}

impl VisitorMut for RenameCtes<'_> {
    type Break = ();

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        for cte in query.with.iter_mut().flat_map(|with| &mut with.cte_tables) {
            if let Some(new) = self.names.get(&cte.alias.name.value) {
                cte.alias.name = quoted(new);
            }
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &mut TableFactor) -> ControlFlow<()> {
        if let TableFactor::Table { name, alias, .. } = factor
            && let [ObjectNamePart::Identifier(old)] = name.0.as_slice()
            && let Some(new) = self.names.get(&old.value)
        {
            if alias.is_none() {
                *alias = Some(TableAlias {
                    explicit: true,
                    name: quoted(&old.value),
                    columns: Vec::new(),
                    at: None,
                });
            }
            *name = ObjectName::from(vec![quoted(new)]);
        }
        ControlFlow::Continue(())
    }
}

/// A relation of a `FROM`: what a qualifier can call it.
struct Named {
    /// The parts of its name: a table's or a view's full name, or its alias.
    name: Vec<String>,
    /// Whether it is a view without an alias.
    view: bool,
}

/// Points each qualifier that means a view to that view.
///
/// A view becomes a subquery, and a subquery has a name of one part. The engine
/// takes every longer name that ends in it for that subquery, so
/// `mart.orders.id` would read the view `raw.orders` beside the table
/// `mart.orders`. So a view without an alias that shares its last part with
/// another relation, or that some qualifier names in full, gets its whole name
/// as its alias ([`whole_name`]), and what means it is written with that alias.
struct Qualifiers<'a, 'v> {
    sql: &'a SqlQuery,
    view: &'a dyn Fn(&ObjName) -> Option<&'v ViewDefinition>,
    /// The views, by their full names, that get their whole name as an alias.
    renamed: &'a BTreeSet<Vec<String>>,
    /// The relations of each query and SELECT around the current place.
    scopes: Vec<Vec<Named>>,
    failure: Option<SfError>,
}

/// The alias of a view that its last part doesn't tell from other relations.
fn whole_name(name: &[String]) -> String {
    let part = |part: &String| {
        if part.contains(['.', '"']) {
            quoted(&part.replace('"', "\"\"")).to_string()
        } else {
            part.clone()
        }
    };
    name.iter().map(part).collect::<Vec<_>>().join(".")
}

/// What a qualifier calls `factor`; `None` for one without a name.
fn named<'a>(
    sql: &SqlQuery,
    view: &dyn Fn(&ObjName) -> Option<&'a ViewDefinition>,
    factor: &TableFactor,
) -> Option<Named> {
    match factor {
        TableFactor::Table {
            name, alias: None, ..
        } => {
            let full = ObjName(parts(name));
            Some(Named {
                view: !sql.is_cte(name) && view(&full).is_some(),
                name: full.0,
            })
        }
        TableFactor::Table { alias, .. }
        | TableFactor::Derived { alias, .. }
        | TableFactor::TableFunction { alias, .. }
        | TableFactor::Function { alias, .. }
        | TableFactor::NestedJoin { alias, .. } => alias.as_ref().map(|alias| Named {
            name: vec![alias.name.value.clone()],
            view: false,
        }),
        _ => None,
    }
}

/// Calls `each` with every relation of a `FROM`, not those inside subqueries.
fn each_relation(from: &[TableWithJoins], each: &mut dyn FnMut(&TableFactor)) {
    for table in from {
        for factor in
            std::iter::once(&table.relation).chain(table.joins.iter().map(|join| &join.relation))
        {
            each(factor);
            if let TableFactor::NestedJoin {
                table_with_joins,
                alias: None,
            } = factor
            {
                each_relation(std::slice::from_ref(table_with_joins), each);
            }
        }
    }
}

/// What a query's names say about its views: the last parts of qualifiers of
/// more than one part, and every relation.
struct Names<'a, 'b> {
    sql: &'a SqlQuery,
    view: &'a dyn Fn(&ObjName) -> Option<&'b ViewDefinition>,
    long: BTreeSet<String>,
    relations: Vec<Named>,
}

impl Names<'_, '_> {
    fn qualifier(&mut self, qualifier: &[Ident]) {
        if let [_, .., last] = qualifier {
            self.long.insert(last.value.clone());
        }
    }

    /// The views that need their whole name.
    fn renamed(&self) -> BTreeSet<Vec<String>> {
        let shared = |view: &Named| {
            let mut others = self.relations.iter();
            others.any(|other| other.name.last() == view.name.last() && other.name != view.name)
        };
        self.relations
            .iter()
            .filter(|r| r.view)
            .filter(|r| r.name.last().is_some_and(|n| self.long.contains(n)) || shared(r))
            .map(|r| r.name.clone())
            .collect()
    }
}

/// The qualifier of `name.*`.
fn idents(name: &ObjectName) -> Vec<Ident> {
    name.0
        .iter()
        .filter_map(|p| p.as_ident().cloned())
        .collect()
}

/// The `name.*` among the arguments of a call, as in `COUNT(v.*)`.
fn wildcard_arguments(expr: &mut Expr) -> impl Iterator<Item = &mut ObjectName> {
    let list = match expr {
        Expr::Function(function) => match &mut function.args {
            FunctionArguments::List(list) => Some(&mut list.args),
            _ => None,
        },
        _ => None,
    };
    list.into_iter().flatten().filter_map(|arg| match arg {
        FunctionArg::Unnamed(FunctionArgExpr::QualifiedWildcard(name)) => Some(name),
        _ => None,
    })
}

impl VisitorMut for Names<'_, '_> {
    type Break = ();

    fn pre_visit_table_factor(&mut self, factor: &mut TableFactor) -> ControlFlow<()> {
        self.relations.extend(named(self.sql, self.view, factor));
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, select: &mut Select) -> ControlFlow<()> {
        for item in &select.projection {
            if let SelectItem::QualifiedWildcard(
                SelectItemQualifiedWildcardKind::ObjectName(name),
                _,
            ) = item
            {
                self.qualifier(&idents(name));
            }
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        if let Expr::CompoundIdentifier(ids) = expr
            && let Some((_, qualifier)) = ids.split_last()
        {
            self.qualifier(qualifier);
        }
        for name in wildcard_arguments(expr) {
            self.qualifier(&idents(name));
        }
        ControlFlow::Continue(())
    }
}

impl Qualifiers<'_, '_> {
    fn scope(&self, select: &Select) -> Vec<Named> {
        let mut found = Vec::new();
        each_relation(&select.from, &mut |factor| {
            found.extend(named(self.sql, self.view, factor));
        });
        found
    }

    /// The alias of the view that `qualifier` means; `None` when it means
    /// another relation or nothing. The nearest `FROM` with a match counts.
    fn alias(&mut self, qualifier: &[Ident]) -> Option<Ident> {
        let means = |named: &&Named| {
            named.name.len() >= qualifier.len()
                && named
                    .name
                    .iter()
                    .rev()
                    .zip(qualifier.iter().rev())
                    .all(|(part, id)| *part == id.value)
        };
        let scope = self.scopes.iter().rev();
        let found: Vec<&Named> = scope
            .map(|scope| scope.iter().filter(means).collect::<Vec<_>>())
            .find(|found| !found.is_empty())?;
        let view = found.iter().find(|n| n.view)?;
        if !self.renamed.contains(&view.name) {
            return None;
        }
        if found.iter().any(|other| other.name != view.name) {
            let written: Vec<&str> = qualifier.iter().map(|id| id.value.as_str()).collect();
            self.failure = Some(SfError::not_supported(format!(
                "the name '{}' for a view beside another relation of that name",
                written.join(".")
            )));
            return None;
        }
        Some(quoted(&whole_name(&view.name)))
    }

    fn wildcard(&mut self, name: &mut ObjectName) {
        if let Some(alias) = self.alias(&idents(name)) {
            *name = ObjectName::from(vec![alias]);
        }
    }
}

impl VisitorMut for Qualifiers<'_, '_> {
    type Break = ();

    // The query's own scope is for what stands outside its SELECT, such as an
    // ORDER BY. A CTE sees it too, but what it finds there is no name that is
    // valid in the CTE, nor is the alias.
    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        let mut body = query.body.as_ref();
        while let SetExpr::Query(inner) = body {
            body = &inner.body;
        }
        let scope = match body {
            SetExpr::Select(select) => self.scope(select),
            _ => Vec::new(),
        };
        self.scopes.push(scope);
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &mut Query) -> ControlFlow<()> {
        self.scopes.pop();
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, select: &mut Select) -> ControlFlow<()> {
        self.scopes.push(self.scope(select));
        for item in &mut select.projection {
            if let SelectItem::QualifiedWildcard(
                SelectItemQualifiedWildcardKind::ObjectName(name),
                _,
            ) = item
            {
                self.wildcard(name);
            }
        }
        ControlFlow::Continue(())
    }

    fn post_visit_select(&mut self, _: &mut Select) -> ControlFlow<()> {
        self.scopes.pop();
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        if let Expr::CompoundIdentifier(ids) = expr
            && let Some((column, qualifier)) = ids.split_last()
            && let Some(alias) = self.alias(qualifier)
        {
            *ids = vec![alias, column.clone()];
        }
        for name in wildcard_arguments(expr) {
            self.wildcard(name);
        }
        ControlFlow::Continue(())
    }
}

/// Puts a view's query where the view is read.
struct Expand<'a, 'v> {
    sql: &'a SqlQuery,
    view: &'a dyn Fn(&ObjName) -> Option<&'v ViewDefinition>,
    /// The CTE names of the views that were put in: the new names they got.
    ctes: Vec<String>,
    /// A view that was put in has `$n`.
    places: bool,
    /// Or a quoted `"$n"`.
    quoted_places: bool,
    /// The views that get their whole name as an alias ([`Qualifiers`]).
    renamed: &'a BTreeSet<Vec<String>>,
    /// How many names were made up for them.
    made: usize,
    failure: Option<SfError>,
}

impl Expand<'_, '_> {
    /// A CTE name that the statement doesn't have.
    fn fresh_name(&mut self) -> String {
        loop {
            self.made += 1;
            let name = format!("VIEW_CTE_{}", self.made);
            if !self.sql.ctes.contains(&name) {
                return name;
            }
        }
    }
}

impl VisitorMut for Expand<'_, '_> {
    type Break = ();

    // After the factor's own parts: what is put in is not looked at again.
    fn post_visit_table_factor(&mut self, factor: &mut TableFactor) -> ControlFlow<()> {
        let TableFactor::Table {
            name,
            alias,
            args,
            with_hints,
            version,
            with_ordinality,
            partitions,
            json_path,
            sample,
            index_directives,
            inheritance,
        } = factor
        else {
            return ControlFlow::Continue(());
        };
        if self.sql.is_cte(name) {
            return ControlFlow::Continue(());
        }
        let name = ObjName(parts(name));
        let Some(view) = (self.view)(&name) else {
            return ControlFlow::Continue(());
        };
        let plain = args.is_none()
            && with_hints.is_empty()
            && !*with_ordinality
            && partitions.is_empty()
            && json_path.is_none()
            && index_directives.is_empty()
            && inheritance.is_none();
        if !plain {
            self.failure = Some(SfError::not_supported(format!(
                "view '{name}' with arguments"
            )));
            return ControlFlow::Break(());
        }
        // The reference's own alias and column list count; without them the
        // view's name and its column list do.
        let mut alias = alias.take().unwrap_or_else(|| TableAlias {
            explicit: true,
            name: if self.renamed.contains(&name.0) {
                quoted(&whole_name(&name.0))
            } else {
                quoted(name.last())
            },
            columns: Vec::new(),
            at: None,
        });
        if alias.columns.is_empty() {
            alias.columns = view
                .columns
                .iter()
                .map(|column| TableAliasColumnDef {
                    name: quoted(column),
                    data_type: None,
                })
                .collect();
        }
        // The engine has one namespace for the `WITH` names of a statement
        // and of its subqueries, and a view's are its own: each gets a new
        // name for each place where the view is read.
        self.places |= view.query.places;
        self.quoted_places |= view.query.quoted_places;
        let mut subquery = view.query.query.clone();
        if let Some(version) = version.take() {
            crate::time_travel::push(&version, &mut subquery, &view.query.ctes);
        }
        if !view.query.ctes.is_empty() {
            let names: BTreeMap<String, String> = view
                .query
                .ctes
                .iter()
                .map(|old| {
                    let new = self.fresh_name();
                    // The recursion of a hierarchy and its rows are still told
                    // by their names: `unnamed.rs` reads the hidden names of
                    // `WHERE` by the one, `computed_once.rs` the other (#1553).
                    let new = if crate::connect_by::is_any_recursion(old)
                        || old.starts_with(crate::connect_by::SOURCE)
                    {
                        format!("{old}_{new}")
                    } else {
                        new
                    };
                    (old.clone(), new)
                })
                .collect();
            let _ = VisitMut::visit(&mut *subquery, &mut RenameCtes { names: &names });
            self.ctes.extend(names.into_values());
        }
        // A sample of the view is one of its query (`sample.rs`).
        let sample = sample.take();
        *factor = TableFactor::Derived {
            lateral: false,
            subquery,
            alias: Some(alias),
            sample,
        };
        ControlFlow::Continue(())
    }
}

impl SqlQuery {
    /// The number of columns, where the text says it: the items of the first
    /// `SELECT`, none of them a `*`.
    fn width(&self) -> Option<usize> {
        let mut body = self.query.body.as_ref();
        loop {
            match body {
                SetExpr::Select(select) => {
                    let items = &select.projection;
                    return (items.iter())
                        .all(|item| {
                            matches!(
                                item,
                                SelectItem::UnnamedExpr(_) | SelectItem::ExprWithAlias { .. }
                            )
                        })
                        .then_some(items.len());
                }
                // `BY NAME` adds up the columns of both sides.
                SetExpr::SetOperation {
                    left,
                    set_quantifier:
                        SetQuantifier::All | SetQuantifier::Distinct | SetQuantifier::None,
                    ..
                } => body = left,
                SetExpr::Query(query) => body = &query.body,
                _ => return None,
            }
        }
    }

    /// The query with every table reference written as the full name
    /// `resolve` returns for it. No name in it then depends on where the
    /// query is read from, and none can be taken for a CTE.
    #[must_use]
    pub fn qualified(&self, resolve: &dyn Fn(&ObjName) -> ObjName) -> Self {
        let mut out = self.clone();
        let _ = visit_relations_mut(&mut *out.query, |relation| {
            if !self.is_cte(relation) {
                let full = resolve(&ObjName(parts(relation)));
                *relation =
                    ObjectName::from(full.0.iter().map(|part| quoted(part)).collect::<Vec<_>>());
            }
            ControlFlow::<()>::Continue(())
        });
        out
    }

    /// Whether the query reads relations by their names and queries only: no
    /// table function and no `PIVOT`, whose columns can depend on more than
    /// the definitions of what is read.
    #[must_use]
    pub fn reads_only_relations(&self) -> bool {
        Visit::visit(&self.query, &mut Computed).is_continue()
    }

    /// The `*`s of the query's `SELECT` lists, by which a view can come to
    /// give other columns than it had when it was made.
    #[must_use]
    pub fn stars(&self) -> Stars {
        let wild = |item: &SelectItem| {
            matches!(
                item,
                SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..)
            )
        };
        if let (None, SetExpr::Select(select)) = (&self.query.order_by, &*self.query.body)
            && let ([item], [from]) = (select.projection.as_slice(), select.from.as_slice())
            && wild(item)
            && from.joins.is_empty()
        {
            return Stars::Only;
        }
        let mut found = Found(wild);
        match Visit::visit(&self.query, &mut found) {
            ControlFlow::Break(()) => Stars::Some,
            ControlFlow::Continue(()) => Stars::None,
        }
    }

    /// The query with every reference to a view replaced by the view's query
    /// as a subquery, named like the reference. `view` returns the definition
    /// of a name that is a view; the tables in it must have full names
    /// already ([`Self::qualified`]), as must those of this query when a
    /// definition has a `WITH`.
    ///
    /// # Errors
    /// `SNOWMOCK-0001` for a reference with arguments, for a
    /// qualifier that a view and another relation of one `FROM` have, and when the query gets too deep or too large.
    pub fn with_views<'a>(
        &'a self,
        view: &'a dyn Fn(&ObjName) -> Option<&'a ViewDefinition>,
    ) -> SfResult<Self> {
        let mut out = self.clone();
        let mut names = Names {
            sql: self,
            view,
            long: BTreeSet::new(),
            relations: Vec::new(),
        };
        let _ = VisitMut::visit(&mut *out.query, &mut names);
        let renamed = names.renamed();
        if !renamed.is_empty() {
            let mut qualifiers = Qualifiers {
                sql: self,
                view,
                renamed: &renamed,
                scopes: Vec::new(),
                failure: None,
            };
            let _ = VisitMut::visit(&mut *out.query, &mut qualifiers);
            if let Some(failure) = qualifiers.failure {
                return Err(failure);
            }
        }
        let mut expand = Expand {
            sql: self,
            view,
            renamed: &renamed,
            ctes: Vec::new(),
            places: false,
            quoted_places: false,
            made: 0,
            failure: None,
        };
        let _ = VisitMut::visit(&mut *out.query, &mut expand);
        if let Some(failure) = expand.failure {
            return Err(failure);
        }
        out.ctes.extend(expand.ctes);
        out.places |= expand.places;
        out.quoted_places |= expand.quoted_places;
        limits::check(&mut out.query)?;
        Ok(out)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::{Compiled, compile};

    fn query(sql: &str) -> SqlQuery {
        match compile(sql).unwrap() {
            Compiled::Query(query) => query,
            other => panic!("{sql}: {other:?}"),
        }
    }

    /// Names resolve in `DB.S`, as a session there would have them.
    fn full(name: &ObjName) -> ObjName {
        let mut parts = vec!["DB".to_string(), "S".to_string()];
        let given = name.0.len().min(3);
        parts.truncate(3 - given);
        parts.extend(name.0.iter().cloned());
        ObjName(parts)
    }

    fn expanded(sql: &str, views: &[(&str, &str)]) -> String {
        let views: Vec<(ObjName, ViewDefinition)> = views
            .iter()
            .map(|(name, definition)| {
                let mut view = view_definition(definition).unwrap();
                // A view in another schema reads its tables there.
                view.query = view.query.qualified(&|n| {
                    let mut name = full(n);
                    if n.0.len() == 1 {
                        name.0[1] = "VS".to_string();
                    }
                    name
                });
                (ObjName(name.split('.').map(str::to_string).collect()), view)
            })
            .collect();
        let lookup = |name: &ObjName| views.iter().find(|(n, _)| n == name).map(|(_, v)| v);
        let out = query(sql).qualified(&full).with_views(&lookup).unwrap();
        out.render(&|name| name.clone())
    }

    #[test]
    fn a_definition_has_columns_a_comment_and_a_query() {
        let view = view_definition("as select a, b+1 from t").unwrap();
        assert_eq!(view.columns, [""; 0]);
        assert_eq!(view.query.tables(), [ObjName(vec!["T".into()])]);
        let view = view_definition(
            "(x comment 'first', \"y\") comment = 'two' copy grants as select 1, 2",
        )
        .unwrap();
        assert_eq!(view.columns, ["X", "y"]);
        // As dbt writes it.
        let definition = "(\"A\" COMMENT $$it's$$, b COMMENT $$$$, c)\n as (select 1, 2, 3)";
        let view = view_definition(definition).unwrap();
        assert_eq!(view.columns, ["A", "B", "C"]);
        assert_eq!(
            view_comments(definition).unwrap(),
            [Some("it's".to_string()), Some(String::new()), None]
        );
        assert_eq!(view.query.tables(), []);
    }

    #[test]
    fn a_definition_snowmock_cannot_read_says_so() {
        for (definition, code) in [
            ("", "001003"),
            ("(a, b)", "001003"),
            ("as select from where", "001003"),
            ("as insert into t values (1)", "001003"),
            ("as select 1; select 2", "001003"),
            (
                "with row access policy p on (a) as select 1 a",
                "SNOWMOCK-0001",
            ),
            ("(a masking policy m) as select 1", "SNOWMOCK-0001"),
            ("with tag (t = 'x') as select 1 a", "SNOWMOCK-0001"),
            ("as select $1 a from @s/f", "SNOWMOCK-0001"),
            // Clauses that the engine would drop (#354).
            (
                "as select a from t changes(information => default) at(offset => -60)",
                "SNOWMOCK-0001",
            ),
            ("as select a from t for update", "000002"),
        ] {
            let err = view_definition(definition).unwrap_err();
            assert_eq!(err.code, code, "{definition}: {err}");
        }
    }

    #[test]
    fn a_view_becomes_a_subquery_named_like_the_reference() {
        let views = [("DB.S.V", "as select a, b+1 from t where a > 1")];
        assert_eq!(
            expanded("select a from v", &views),
            "SELECT \"A\" AS \"A\" FROM (SELECT \"A\" AS \"A\", \"B\" + 1 AS \"B+1\" FROM \
             \"DB\".\"VS\".\"T\" WHERE \"A\" > 1) AS \"V\""
        );
        // The alias of the reference names it, and a table next to it stays.
        assert_eq!(
            expanded("select x.a from s.v x join t on t.a = x.a", &views),
            "SELECT \"X\".\"A\" AS \"A\" FROM (SELECT \"A\" AS \"A\", \"B\" + 1 AS \"B+1\" FROM \
             \"DB\".\"VS\".\"T\" WHERE \"A\" > 1) \"X\" JOIN \"DB\".\"S\".\"T\" ON \
             \"T\".\"A\" = \"X\".\"A\""
        );
    }

    #[test]
    fn a_view_is_read_in_subqueries_and_ctes_but_a_cte_of_its_name_is_not_the_view() {
        let views = [("DB.S.V", "as select 1 a")];
        let sub = "(SELECT snowmock_digits(1, 1) AS \"A\") AS \"V\"";
        assert_eq!(
            expanded(
                "with c as (select a from v) select (select max(a) from v) from c",
                &views
            ),
            format!(
                "WITH \"C\" AS (SELECT \"A\" AS \"A\" FROM {sub}) SELECT (SELECT max(\"A\") \
                 AS \"MAX(A)\" FROM {sub}) AS \"(SELECT MAX(A) FROM V)\" FROM \"C\""
            )
        );
        assert_eq!(
            expanded("with v as (select 2 a) select a from v", &views),
            "WITH \"V\" AS (SELECT snowmock_digits(2, 1) AS \"A\") SELECT \"A\" AS \"A\" FROM \"V\""
        );
    }

    #[test]
    fn the_column_list_of_a_view_renames_its_columns() {
        let views = [("DB.S.V", "(x, y) as select 1, 2")];
        assert_eq!(
            expanded("select x from v", &views),
            "SELECT \"X\" AS \"X\" FROM (SELECT snowmock_digits(1, 1) AS \"1\", snowmock_digits(2, 1) AS \"2\") AS \"V\" (\"X\", \"Y\")"
        );
        assert_eq!(
            expanded("select p from v as w (p, q)", &views),
            "SELECT \"P\" AS \"P\" FROM (SELECT snowmock_digits(1, 1) AS \"1\", snowmock_digits(2, 1) AS \"2\") AS \"W\" (\"P\", \"Q\")"
        );
    }

    #[test]
    fn a_cte_inside_a_view_is_not_a_table_of_the_query_around_it() {
        // `C` in the query is a table; `C` in the view is the view's CTE.
        let views = [("DB.S.V", "as with c as (select 1 a) select a from c")];
        let out = query("select v.a from v join c on c.a = v.a").qualified(&full);
        let view = view_definition(views[0].1).unwrap();
        let lookup = |name: &ObjName| (name.to_string() == "DB.S.V").then_some(&view);
        let out = out.with_views(&lookup).unwrap();
        assert_eq!(
            out.tables(),
            [ObjName(vec!["DB".into(), "S".into(), "C".into()])]
        );
        assert_eq!(
            out.render(&|name| name.clone()),
            "SELECT \"V\".\"A\" AS \"A\" FROM (WITH \"VIEW_CTE_1\" AS (SELECT snowmock_digits(1, 1) AS \"A\") \
             SELECT \"A\" AS \"A\" FROM \"VIEW_CTE_1\" AS \"C\") AS \"V\" JOIN \
             \"DB\".\"S\".\"C\" ON \"C\".\"A\" = \"V\".\"A\""
        );
    }

    #[test]
    fn the_ctes_of_a_view_get_names_that_nothing_else_has() {
        // The statement has a `C` and a `VIEW_CTE_1` of its own, and reads the view twice.
        let views = [(
            "DB.S.V",
            "as with c as (select 1 a), d (b) as (select a from c) select c.a, x.b from c, d x",
        )];
        let inner = |c: &str, d: &str| {
            format!(
                "(WITH \"{c}\" AS (SELECT snowmock_digits(1, 1) AS \"A\"), \"{d}\" (\"B\") AS (SELECT \"A\" AS \"A\" \
                 FROM \"{c}\" AS \"C\") SELECT \"C\".\"A\" AS \"A\", \"X\".\"B\" AS \"B\" FROM \
                 \"{c}\" AS \"C\", \"{d}\" \"X\")"
            )
        };
        assert_eq!(
            expanded(
                "with c as (select 2 z), view_cte_1 as (select 3 y) \
                 select * from v, v w, c, view_cte_1",
                &views
            ),
            format!(
                "WITH \"C\" AS (SELECT snowmock_digits(2, 1) AS \"Z\"), \"VIEW_CTE_1\" AS (SELECT snowmock_digits(3, 1) AS \"Y\") SELECT * \
                 FROM {} AS \"V\", {} \"W\", \"C\", \"VIEW_CTE_1\"",
                inner("VIEW_CTE_2", "VIEW_CTE_3"),
                inner("VIEW_CTE_4", "VIEW_CTE_5")
            )
        );
    }
}
