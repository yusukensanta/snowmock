//! References to a name that more than one column has (`002028`: #142, #236,
//! #362).
//!
//! In the engine the second `id` of a subquery has a name of its own, so `id`
//! would quietly be the first. The check walks the query once, from the inside
//! out: each query gives the names of its columns to what reads it, and each
//! reference is looked up in the scopes around it, innermost first. What isn't
//! known is left to the engine.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;
use std::rc::Rc;

use crate::walk::Visit;
use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{
    Cte, ExcludeSelectItem, Expr, Function, FunctionArg, FunctionArgExpr, FunctionArguments,
    GroupByExpr, Ident, JoinConstraint, JoinOperator, OrderBy, Query, RenameSelectItem, Select,
    SelectItem, SelectItemQualifiedWildcardKind, SetExpr, TableAlias, TableFactor, TableWithJoins,
    Visitor, WildcardAdditionalOptions,
};
use sqlparser::tokenizer::Span;

use crate::query::{
    ColumnsOf, HIDDEN, canon_ident, column_name, column_ref, is_by_name, parts, refers_to,
    repeat_name,
};
use crate::staged::is_by_place;

/// Returns the names of tables that a qualified column in a subquery reaches past
/// a column of that name, which the engine would read a field of instead (#567).
///
/// Fails with `002028` when `query` names a column that a subquery, a CTE or its own
/// SELECT list repeats. Runs on the query as the engine gets it, so that
/// repeats made by wildcards count.
pub(crate) fn check(query: &Query, columns: &ColumnsOf<'_>) -> SfResult<BTreeSet<String>> {
    let mut check = Check::new(columns);
    check.query(query, None)?;
    Ok(check.hidden)
}

pub(crate) fn fail(name: &str) -> SfError {
    SfError::new(
        "002028",
        "42601",
        format!("SQL compilation error:\nambiguous column name '{name}'"),
    )
}

/// The column names of a query or table, as Snowflake has them.
#[derive(Clone, Debug, Default)]
pub(crate) struct Columns {
    /// Whether more than one column has the name.
    names: BTreeMap<String, bool>,
    /// Whether there may be others.
    open: bool,
}

/// What a scope makes of a name.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Found {
    Repeated,
    One,
    /// The engine finds out.
    Unknown,
    No,
}

impl Columns {
    pub(crate) fn unknown() -> Self {
        Self {
            names: BTreeMap::new(),
            open: true,
        }
    }

    /// The columns with these engine names.
    fn named<'n>(names: impl IntoIterator<Item = &'n String>) -> Self {
        let mut columns = Self::default();
        let mut hidden = Vec::new();
        for name in names {
            let shown = column_name(name);
            if *name == repeat_name(shown.to_string(), HIDDEN) {
                hidden.push(shown);
            } else {
                columns.add(shown, name != shown);
            }
        }
        // The key a USING hides is there, but isn't one more column.
        for name in hidden {
            columns.names.entry(name.to_string()).or_insert(false);
        }
        columns
    }

    fn add(&mut self, name: &str, repeated: bool) {
        self.names
            .entry(name.to_string())
            .and_modify(|r| *r = true)
            .or_insert(repeated);
    }

    fn extend(&mut self, other: &Self) {
        for (name, repeated) in &other.names {
            self.add(name, *repeated);
        }
        self.open |= other.open;
    }

    /// Adds the columns that only the right side of a set operation `BY NAME` has.
    /// Neither side can have a name twice (recorded 2026-12-26).
    pub(crate) fn join_by_name(&mut self, right: Self) -> SfResult<()> {
        let mut names = self.names.iter().chain(&right.names);
        if let Some((name, _)) = names.find(|(_, repeated)| **repeated) {
            return Err(fail(name));
        }
        self.names.extend(right.names);
        self.open |= right.open;
        Ok(())
    }

    fn find(&self, name: &str) -> Found {
        match self.names.get(name) {
            Some(true) => Found::Repeated,
            Some(false) => Found::One,
            None if self.open => Found::Unknown,
            None => Found::No,
        }
    }

    /// What a wildcard with `options` gives of these columns.
    fn with_options(mut self, options: &WildcardAdditionalOptions) -> SfResult<Self> {
        let excluded = match &options.opt_exclude {
            Some(ExcludeSelectItem::Single(name)) => std::slice::from_ref(name),
            Some(ExcludeSelectItem::Multiple(names)) => names,
            None => &[],
        };
        let excluded: Vec<String> = excluded.iter().filter_map(|n| parts(n).pop()).collect();
        let replaced = options.opt_replace.iter().flat_map(|r| &r.items).map(|r| {
            // Still as written.
            let mut name = r.column_name.clone();
            canon_ident(&mut name);
            name.value
        });
        let renamed = match &options.opt_rename {
            Some(RenameSelectItem::Single(rename)) => std::slice::from_ref(rename),
            Some(RenameSelectItem::Multiple(renames)) => renames,
            None => &[],
        };
        for name in excluded
            .iter()
            .cloned()
            .chain(replaced)
            .chain(renamed.iter().map(|r| r.ident.value.clone()))
        {
            if self.find(&name) == Found::Repeated {
                return Err(fail(&name));
            }
        }
        for name in excluded
            .iter()
            .chain(renamed.iter().map(|r| &r.ident.value))
        {
            self.names.remove(name);
        }
        for rename in renamed {
            self.add(&rename.alias.value, false);
        }
        self.open |= options.opt_ilike.is_some()
            || options.opt_except.is_some()
            || options.opt_alias.is_some();
        Ok(self)
    }
}

/// A table or subquery of a FROM.
#[derive(Clone)]
pub(crate) struct Source {
    /// The parts of the name that reaches it.
    called: Vec<String>,
    /// Its columns for a reference. Under the column list of an alias
    /// (`d(b, a)`) an inner name that repeats is still ambiguous: Snowflake
    /// checks those first (recorded 2026-12-19, #142).
    named: Rc<Columns>,
    /// Its columns for a wildcard.
    given: Rc<Columns>,
}

impl Source {
    pub(crate) fn new(called: Vec<String>, alias: Option<&TableAlias>, inner: Rc<Columns>) -> Self {
        let called = alias.map_or(called, |a| vec![a.name.value.clone()]);
        let Some(given) = alias.and_then(listed) else {
            return Self {
                called,
                named: inner.clone(),
                given: inner,
            };
        };
        let mut named = Columns::default();
        named
            .names
            .extend(given.names.keys().map(|name| (name.clone(), false)));
        let repeated = inner.names.iter().filter(|(_, repeated)| **repeated);
        named
            .names
            .extend(repeated.map(|(name, _)| (name.clone(), true)));
        Self {
            called,
            named: Rc::new(named),
            given: Rc::new(given),
        }
    }

    /// What a name without a qualifier is in it.
    pub(crate) fn find(&self, name: &str) -> Found {
        self.named.find(name)
    }

    fn is_called(&self, qualifier: &[String]) -> bool {
        self.called.ends_with(qualifier)
    }
}

/// The columns that the list of `alias` names, if it has one.
fn listed(alias: &TableAlias) -> Option<Columns> {
    let names: Vec<String> = alias
        .columns
        .iter()
        .map(|column| {
            let mut id = column.name.clone();
            canon_ident(&mut id);
            id.value
        })
        .collect();
    (!names.is_empty()).then(|| Columns::named(&names))
}

/// When a clause looks at the columns that the SELECT list gives.
#[derive(Clone, Copy, PartialEq)]
enum Output {
    /// Never.
    Unseen,
    /// Before the FROM: ORDER BY. A name that the output has once is that
    /// column, whatever the FROM repeats (recorded 2026-12-24, #362).
    First,
    /// Where the FROM doesn't give the name: GROUP BY (recorded 2026-12-19,
    /// #236).
    Last,
}

/// The names that a clause of one SELECT sees.
struct Scope {
    sources: Vec<Source>,
    output: Columns,
    sees: Output,
    /// The aliases of the SELECT list.
    aliases: BTreeSet<String>,
    /// Whether names can come from elsewhere: nothing further out is looked at.
    open: bool,
}

impl Scope {
    fn new(sources: Vec<Source>) -> Self {
        Self {
            sources,
            output: Columns::default(),
            sees: Output::Unseen,
            aliases: BTreeSet::new(),
            open: false,
        }
    }

    /// One about which nothing is known.
    fn unknown() -> Self {
        Self {
            open: true,
            ..Self::new(Vec::new())
        }
    }

    fn find(&self, qualifier: &[String], name: &str) -> Found {
        let from = self
            .sources
            .iter()
            .filter(|source| source.is_called(qualifier));
        let found = if qualifier.is_empty() {
            let output = |when| {
                if self.sees == when {
                    self.output.find(name)
                } else {
                    Found::No
                }
            };
            let from = together(from.map(|source| source.named.find(name)));
            [output(Output::First), from, output(Output::Last)]
                .into_iter()
                .find(|found| *found != Found::No)
                .unwrap_or(if self.aliases.contains(name) {
                    Found::One
                } else {
                    Found::No
                })
        } else {
            let mut from = from.map(|source| match source.named.find(name) {
                // An error, not a column further out.
                Found::No => Found::Unknown,
                found => found,
            });
            from.next().unwrap_or(Found::No)
        };
        match found {
            Found::No if self.open => Found::Unknown,
            found => found,
        }
    }
}

/// What the sources of a FROM together make of a name.
pub(crate) fn together(found: impl Iterator<Item = Found>) -> Found {
    found.fold(Found::No, |all, one| match (all, one) {
        (Found::Repeated, _) | (_, Found::Repeated) | (Found::One, Found::One) => Found::Repeated,
        (Found::One, _) | (_, Found::One) => Found::One,
        (Found::Unknown, _) | (_, Found::Unknown) => Found::Unknown,
        _ => Found::No,
    })
}

pub(crate) struct Check<'a> {
    /// The columns of a table, by its full name, when known.
    columns: &'a ColumnsOf<'a>,
    /// The CTEs that can be read here, the nearest last.
    ctes: Vec<(String, Rc<Columns>)>,
    /// The scopes around the current clause, the innermost last.
    scopes: Vec<Scope>,
    /// The sources of the current FROM so far, for a LATERAL.
    before: Vec<Source>,
    /// The table names that a column of the same name stands in the way of.
    hidden: BTreeSet<String>,
}

impl<'a> Check<'a> {
    pub(crate) fn new(columns: &'a ColumnsOf<'a>) -> Self {
        Self {
            columns,
            ctes: Vec::new(),
            scopes: Vec::new(),
            before: Vec::new(),
            hidden: BTreeSet::new(),
        }
    }
}

impl Check<'_> {
    /// How many CTEs can be read here, for [`Self::forget`].
    pub(crate) fn known(&self) -> usize {
        self.ctes.len()
    }

    /// Leaves the first `known` CTEs.
    pub(crate) fn forget(&mut self, known: usize) {
        self.ctes.truncate(known);
    }

    /// Checks `query` and returns its columns. `recursive` is the alias of the
    /// CTE it defines when it reads itself.
    fn query(&mut self, query: &Query, recursive: Option<&TableAlias>) -> SfResult<Columns> {
        let outer = self.ctes.len();
        if let Some(with) = &query.with {
            for Cte { alias, query, .. } in &with.cte_tables {
                // Its own name is that of a CTE or table further out otherwise.
                let itself = with.recursive && refers_to(query, &alias.name);
                let columns = self.query(query, itself.then_some(alias))?;
                self.define(alias, &columns);
            }
        }
        let columns = self.body(&query.body, query.order_by.as_ref(), recursive)?;
        self.ctes.truncate(outer);
        Ok(columns)
    }

    pub(crate) fn define(&mut self, alias: &TableAlias, columns: &Columns) {
        let columns = listed(alias).unwrap_or_else(|| columns.clone());
        self.ctes.push((alias.name.value.clone(), Rc::new(columns)));
    }

    fn body(
        &mut self,
        body: &SetExpr,
        order_by: Option<&OrderBy>,
        recursive: Option<&TableAlias>,
    ) -> SfResult<Columns> {
        let columns = match body {
            SetExpr::Select(select) => return self.select(select, order_by),
            // The names are those of the left side, or of both.
            SetExpr::SetOperation {
                left,
                right,
                set_quantifier,
                ..
            } => {
                let mut columns = self.body(left, None, None)?;
                if let Some(alias) = recursive {
                    self.define(alias, &columns);
                }
                let right = self.body(right, None, None)?;
                if is_by_name(*set_quantifier) {
                    columns.join_by_name(right)?;
                }
                columns
            }
            SetExpr::Query(query) => self.query(query, None)?,
            other => {
                self.within(Scope::unknown(), other)?;
                Columns::unknown()
            }
        };
        if let Some(order_by) = order_by {
            let mut scope = Scope::new(Vec::new());
            scope.output = columns.clone();
            scope.sees = Output::First;
            self.within(scope, order_by)?;
        }
        Ok(columns)
    }

    fn select(&mut self, select: &Select, order_by: Option<&OrderBy>) -> SfResult<Columns> {
        let mut sources = Vec::new();
        let mut functions = Vec::new();
        let outer = std::mem::take(&mut self.before);
        for tables in &select.from {
            sources.extend(self.tables(tables, &mut functions)?);
        }
        self.before = outer;
        let mut scope = Scope::new(sources);
        scope.output = output(select, &scope.sources)?;
        scope.aliases = select.projection.iter().filter_map(own_alias).collect();
        for function in functions {
            scope = self.within(scope, function)?;
        }
        scope = self.within(scope, &select.distinct)?;
        scope = self.within(scope, &select.top)?;
        scope = self.within(scope, &select.projection)?;
        scope = self.within(scope, &select.lateral_views)?;
        scope = self.within(scope, &select.prewhere)?;
        scope = self.within(scope, &select.selection)?;
        scope = self.within(scope, &select.connect_by)?;
        scope = self.within(scope, &select.cluster_by)?;
        scope = self.within(scope, &select.distribute_by)?;
        scope = self.within(scope, &select.sort_by)?;
        scope = self.within(scope, &select.having)?;
        scope = self.within(scope, &select.named_window)?;
        scope = self.within(scope, &select.qualify)?;
        if let GroupByExpr::Expressions(..) = &select.group_by {
            scope.sees = Output::Last;
            scope = self.within(scope, &select.group_by)?;
        }
        if let Some(order_by) = order_by {
            scope.sees = Output::First;
            scope = self.within(scope, order_by)?;
        }
        Ok(scope.output)
    }

    /// Checks a FROM item and returns its sources. Those that take arguments
    /// go to `functions`: they can read the other sources.
    fn tables<'q>(
        &mut self,
        tables: &'q TableWithJoins,
        functions: &mut Vec<&'q TableFactor>,
    ) -> SfResult<Vec<Source>> {
        use JoinOperator as J;
        let mut sources = self.factor(&tables.relation, functions)?;
        for join in &tables.joins {
            sources.extend(self.factor(&join.relation, functions)?);
            let constraint = match &join.join_operator {
                J::Join(c)
                | J::Inner(c)
                | J::Left(c)
                | J::LeftOuter(c)
                | J::Right(c)
                | J::RightOuter(c)
                | J::FullOuter(c)
                | J::CrossJoin(c) => c,
                other => {
                    sources = self.within(Scope::new(sources), other)?.sources;
                    continue;
                }
            };
            // It sees only the tables joined so far.
            if let JoinConstraint::On(on) = constraint {
                sources = self.within(Scope::new(sources), on)?.sources;
            }
        }
        Ok(sources)
    }

    fn factor<'q>(
        &mut self,
        factor: &'q TableFactor,
        functions: &mut Vec<&'q TableFactor>,
    ) -> SfResult<Vec<Source>> {
        let source = match factor {
            TableFactor::Derived {
                lateral,
                subquery,
                alias,
                ..
            } => {
                // What it reads from further out isn't followed.
                let mut scope = Scope::unknown();
                if *lateral {
                    scope.sources = std::mem::take(&mut self.before);
                }
                self.scopes.push(scope);
                let columns = self.query(subquery, None)?;
                let scope = self.scopes.pop();
                if *lateral {
                    self.before = scope.map(|scope| scope.sources).unwrap_or_default();
                }
                Source::new(Vec::new(), alias.as_ref(), Rc::new(columns))
            }
            TableFactor::NestedJoin {
                table_with_joins,
                alias: None,
            } => return self.tables(table_with_joins, functions),
            TableFactor::Table {
                name, alias, args, ..
            } => {
                functions.push(factor);
                let name = parts(name);
                let columns = if args.is_some() {
                    Rc::new(Columns::unknown())
                } else {
                    self.table(&name)
                };
                Source::new(name, alias.as_ref(), columns)
            }
            TableFactor::TableFunction { alias, .. }
            | TableFactor::Function { alias, .. }
            | TableFactor::UNNEST { alias, .. } => {
                functions.push(factor);
                let columns = Rc::new(Columns::unknown());
                Source::new(Vec::new(), alias.as_ref(), columns)
            }
            other => {
                self.within(Scope::unknown(), other)?;
                Source::new(Vec::new(), None, Rc::new(Columns::unknown()))
            }
        };
        self.before.push(source.clone());
        Ok(vec![source])
    }

    pub(crate) fn table(&self, name: &[String]) -> Rc<Columns> {
        if let [one] = name
            && let Some((_, columns)) = self.ctes.iter().rev().find(|(cte, _)| cte == one)
        {
            return columns.clone();
        }
        let columns = (self.columns)(name);
        Rc::new(columns.map_or_else(Columns::unknown, |names| Columns::named(&names)))
    }

    /// Checks the references in `node`, which sees `scope`, and gives it back.
    fn within(&mut self, scope: Scope, node: &impl Visit) -> SfResult<Scope> {
        self.scopes.push(scope);
        let mut walk = Walk {
            check: self,
            queries: 0,
            date_parts: BTreeSet::new(),
        };
        if let ControlFlow::Break(error) = Visit::visit(node, &mut walk) {
            return Err(error);
        }
        // Each push has its pop.
        Ok(self.scopes.pop().unwrap_or_else(Scope::unknown))
    }

    fn reference(&mut self, qualifier: &[String], name: &str) -> SfResult<()> {
        let mut passed = false;
        for scope in self.scopes.iter().rev() {
            match scope.find(qualifier, name) {
                Found::No => {
                    if let [table] = qualifier {
                        let mut sources = scope.sources.iter();
                        passed |= sources.any(|source| source.find(table) == Found::One);
                    }
                }
                Found::Repeated => return Err(fail(name)),
                _ => {
                    if let (true, [table]) = (passed, qualifier) {
                        self.hidden.insert(table.clone());
                    }
                    break;
                }
            }
        }
        Ok(())
    }
}

/// The columns that a SELECT gives.
pub(crate) fn output(select: &Select, sources: &[Source]) -> SfResult<Columns> {
    let all = |qualifier: &[String]| {
        let mut columns = Columns::default();
        let mut any = false;
        for source in sources.iter().filter(|s| s.is_called(qualifier)) {
            columns.extend(&source.given);
            any = true;
        }
        columns.open |= !any;
        columns
    };
    let mut output = Columns::default();
    let mut names = Vec::new();
    for item in &select.projection {
        match item {
            SelectItem::ExprWithAlias { alias, .. } => names.push(alias.value.clone()),
            SelectItem::UnnamedExpr(expr) => match column_ref(expr) {
                Some(id) => names.push(column_name(&id.value).to_string()),
                None => output.open = true,
            },
            SelectItem::Wildcard(options) => output.extend(&all(&[]).with_options(options)?),
            SelectItem::QualifiedWildcard(
                SelectItemQualifiedWildcardKind::ObjectName(name),
                options,
            ) => output.extend(&all(&parts(name)).with_options(options)?),
            _ => output.open = true,
        }
    }
    output.extend(&Columns::named(&names));
    Ok(output)
}

/// The alias of `item` if it is a name of its own: not that of a plain column,
/// which only repeats the name of its input.
pub(crate) fn own_alias(item: &SelectItem) -> Option<String> {
    match item {
        SelectItem::ExprWithAlias { expr, alias }
            if column_ref(expr).is_none_or(|column| column.value != alias.value)
                && !crate::flatten::is_column(expr) =>
        {
            Some(column_name(&alias.value).to_string())
        }
        _ => None,
    }
}

/// Whether the identifier comes from the statement text. The columns a
/// wildcard is expanded to don't: they name what the user didn't.
pub(crate) fn written(id: &Ident) -> bool {
    id.span != Span::empty()
}

/// The argument of `function` that names a part of a date (`DATEADD(day, …)`),
/// which is no column even where one has that name (recorded 2026-12-24, #362).
///
/// `TRUNC(x, day)`, `TIME_SLICE(x, 1, day)` and `NEXT_DAY(x, day)` aren't here: a
/// name there is ambiguous when it repeats (recorded 2026-12-25).
pub(crate) fn date_part(function: &Function) -> Option<&Expr> {
    let name = parts(&function.name);
    let [name] = name.as_slice() else {
        return None;
    };
    let at = match name.to_ascii_lowercase().as_str() {
        "date_part" | "date_trunc" | "dateadd" | "timeadd" | "timestampadd" | "datediff"
        | "timediff" | "timestampdiff" => 0,
        "last_day" => 1,
        _ => return None,
    };
    let FunctionArguments::List(list) = &function.args else {
        return None;
    };
    match list.args.get(at)? {
        FunctionArg::Unnamed(FunctionArgExpr::Expr(part)) => Some(part),
        _ => None,
    }
}

/// Looks up the references of a clause. The queries inside it go to
/// [`Check::query`], not through here.
struct Walk<'w, 'a> {
    check: &'w mut Check<'a>,
    /// How many queries deep the visitor is.
    queries: usize,
    /// The expressions that name the part of a date.
    date_parts: BTreeSet<*const Expr>,
}

impl Visitor for Walk<'_, '_> {
    type Break = SfError;

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<SfError> {
        self.queries += 1;
        if self.queries == 1
            && let Err(error) = self.check.query(query, None)
        {
            return ControlFlow::Break(error);
        }
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &Query) -> ControlFlow<SfError> {
        self.queries -= 1;
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<SfError> {
        if self.queries > 0 || self.date_parts.contains(&std::ptr::from_ref(expr)) {
            return ControlFlow::Continue(());
        }
        let found = match expr {
            Expr::Function(function) => {
                self.date_parts
                    .extend(date_part(function).map(std::ptr::from_ref));
                Ok(())
            }
            Expr::Identifier(id) if written(id) && !is_by_place(id) => {
                self.check.reference(&[], &id.value)
            }
            Expr::CompoundIdentifier(ids) => match ids.split_last() {
                Some((id, qualifier)) if written(id) && !is_by_place(id) => {
                    let qualifier: Vec<_> = qualifier.iter().map(|q| q.value.clone()).collect();
                    self.check.reference(&qualifier, &id.value)
                }
                _ => Ok(()),
            },
            _ => Ok(()),
        };
        found.map_or_else(ControlFlow::Break, ControlFlow::Continue)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use sqlparser::ast::Statement;
    use sqlparser::dialect::SnowflakeDialect;
    use sqlparser::parser::Parser;

    use crate::{ObjName, SqlQuery};

    /// The code of the error, or nothing.
    fn code(sql: &str) -> String {
        let parser = Parser::new(&SnowflakeDialect {}).with_recursion_limit(1000);
        let Statement::Query(query) = parser.try_with_sql(sql).unwrap().parse_statement().unwrap()
        else {
            panic!("{sql}")
        };
        SqlQuery::new(*query, sql)
            .render_checked(&ObjName::clone, &|table| match table.last()?.as_str() {
                "A" => Some(vec!["ID".into(), "X".into()]),
                "B" => Some(vec!["ID".into(), "Y".into()]),
                "C1" | "C2" => Some(vec!["D".into(), "YEAR".into(), "DAY".into()]),
                _ => None,
            })
            .map_or_else(|e| e.code, |_| String::new())
    }

    fn check(ambiguous: &[&str], fine: &[&str]) {
        for sql in ambiguous {
            assert_eq!(code(sql), "002028", "{sql}");
        }
        for sql in fine {
            assert_eq!(code(sql), "", "{sql}");
        }
    }

    #[test]
    fn order_by_reads_a_name_that_the_output_has_once() {
        check(
            &[
                "select a.*, b.* from a, b order by id",
                "select * from a, b order by id",
                "select a.id, b.id from a, b order by id",
                "select x from (select * from a, b) order by id",
                "select a.* from a, (select * from a, b) q group by id, x",
                "select a.* from a, (select * from a, b) q order by q.id",
                "select a.* exclude id from a, (select * from a, b) q order by id",
                "select a.* rename id as k from a, (select * from a, b) q order by id",
                "select x as id from (select * from a, b) q where id = 1",
                "(select * from a, b) order by id",
                "select * from a, b union all select * from a, b order by id",
                "select x from (select * from a, b) q order by (select max(y) from b where y = id + q.id)",
            ],
            &[
                "select a.* from a, (select * from a, b) q order by id",
                "select a.*, q.y from a, (select * from a, b) q order by id + 1",
                "select a.* exclude x from a, (select * from a, b) q order by id",
                "select a.* rename x as k from a, (select * from a, b) q order by k, id",
                "with w as (select * from a, b) select a.* from a join w on w.x = a.x order by id",
                "select a.id from a, b order by id",
                "select x as id from (select * from a, b) q order by id",
                "select max(x) as id from (select * from a, b) q order by id",
                "select a.*, b.* from a, b order by x, y",
                // Whether T has an ID isn't known.
                "select t.* from t, (select * from a, b) q order by id",
            ],
        );
    }

    #[test]
    fn a_wildcard_option_can_not_name_a_repeat() {
        check(
            &[
                "select * exclude id from (select * from a, b)",
                "select * exclude (x, id) from a, b",
                "select * from (select * exclude id from a, b)",
                "with w as (select * exclude id from a, b) select * from w",
                // Also where the wildcard is written out for the names of the result.
                "select * exclude id, 1 as y from (select a.id, b.id, y from a, b) q",
                "select * rename id as y, y from (select a.id, b.id, y from a, b) q",
                "select * rename id as k from (select * from a, b)",
                "select * replace (1 as id) from (select * from a, b)",
                "select q.* exclude id from a, (select * from a, b) q",
            ],
            &[
                "select * exclude x from (select * from a, b)",
                "select a.* exclude id from a, (select * from a, b) q",
                "select id from (select * rename id as k from a, (select y from b) q), b",
            ],
        );
    }

    /// The engine would read the outer query's `id` in the EXISTS.
    #[test]
    fn a_name_that_two_tables_have_is_ambiguous() {
        check(
            &[
                "select id from a, b",
                "select id from a, (select id from a)",
                "select y from b where exists (select 1 from a, b t where id = 1)",
                "select a.id from a join b on id = 1",
                "select a.id as k from a, b having id = 1",
                "select a.id from a, b group by id",
            ],
            &[
                "select x, y from a, b",
                "select id from a, t",
                "select a.id from a join (select y from b) q on id = y join b on a.id = b.id",
                "select id from a join b using (id) where id = 1 order by id",
                "select id from a full join b using (id) full join c using (id)",
                "select id from a natural join b group by id",
                "select id, id from a natural left join b qualify row_number() over (order by id) = 1",
            ],
        );
    }

    #[test]
    fn the_list_of_an_alias_names_the_columns() {
        check(
            &[
                "select id from (select * from a, b) q(m, n, o, p)",
                "select 1 from (select * from a, b) q where exists \
                 (select 1 from (select id from b) r(k) where k = id)",
            ],
            &[
                "select 1 from (select * from a, b) q where exists \
                 (select 1 from (select y from b) r(id) where id = 1)",
                "select id from (select id from a) q(id), (select id from b) r(k)",
            ],
        );
    }

    /// The first of the ambiguous ones and the first two others are recorded (2026-12-25).
    #[test]
    fn a_lateral_subquery_sees_the_sources_before_it() {
        check(
            &[
                "select k.v from (select * from a, b) q, \
                 lateral (select max(b.y) v from b where b.id = q.id) k",
                "select x from a, b, lateral (select max(y) v from (select y from b) where y = id) k",
                "select q.x from ((select * from a, b) q join \
                 lateral (select max(b.y) v from b where b.id = q.id) k on true)",
            ],
            &[
                "select k.v from (select * from a, b) q, \
                 lateral (select max(b.y) v from b where b.id = q.x) k",
                "select k.v from (select a.id, b.id, x from a, b) q, \
                 lateral (select max(b.y) v from b where b.id = id) k",
                // Only the sources before it, and only of its own FROM.
                "select k.v from a, lateral (select max(y) v from (select y from b) where y = id) k, b",
                "select 1 from (select * from a, b) q where exists \
                 (select 1 from t, lateral (select max(b.y) v from b where b.id = x) k)",
                "select k.v from a join b using (id), \
                 lateral (select max(y) v from (select y from b) where y = a.id) k",
            ],
        );
    }

    /// Recorded 2026-12-25.
    #[test]
    fn windows_and_grouping_sets_read_a_repeated_name() {
        check(
            &[
                "select x from a, b qualify row_number() over (order by id) = 1",
                "select x from a, b qualify row_number() over (partition by x order by id) = 1",
                "select count(*) from a, b group by rollup(id)",
                "select count(*) from a, b group by cube(id)",
                "select count(*) from a, b group by grouping sets((id))",
            ],
            &[],
        );
    }

    #[test]
    fn a_cte_is_read_by_its_scope() {
        check(
            &[
                "select id from (with w as (select * from a, b) select id from w) p union all \
                 select id from (with w as (select id from a) select id from w) r",
                // The one around it again, after an inner one of its name.
                "with w as (select * from a, b), v as (with w as (select id from a) select id from w) \
                 select v.id, w.id from v, w",
                "with w as (select * from a, b) select id from (with v as (select 1 as k) select * from w)",
                // Its own name is that of the CTE or table around it.
                "with w as (select * from a, b) select id from (with w as (select * from w) select * from w)",
                "with a as (select * from db.s.a, b) select id from a",
                "with a as (select * from db.s.a, b), a2 as (with a as (select * from a) select * from a) \
                 select id from a2",
                "with recursive w as (select 1 as k, 2 as k union all select k, 1 from w) select 1 from w",
                "with w(id, id) as (select * from a) select id from w",
                // The one around counts, not the inner one of its name.
                "with w as (select * from a, b) select id from (with w as (select id from a) select * from w)",
            ],
            &[
                "select p.id, r.x from (with w as (select id from a) select id from w) p, \
                 (with w as (select * from a join b on a.id = b.id) select x from w) r",
                "with w as (select id from a) select id from w, (with w as (select * from a, b) select x from w) r",
                "with a as (select * from db.s.a, b) select id from db.s.a",
                "with b as (select x as id from (select * from a, b) q) select id from b",
                "with recursive w as (select 1 as k union all select k + 1 from w where k < 3) select k from w",
                "with w(id, k, m, y) as (select * from a, b) select id from w",
            ],
        );
    }

    #[test]
    fn a_date_part_is_no_reference() {
        let from = "from (select *, '2026-05-05'::date d1 from c1 join c2 on c1.year = c2.year) q";
        for call in [
            "date_trunc(year, d1)",
            "date_part(year, d1)",
            "dateadd(day, 1, d1)",
            "timeadd(day, 1, d1)",
            "timestampadd(day, 1, d1)",
            "datediff(day, d1, d1)",
            "timediff(day, d1, d1)",
            "timestampdiff(day, d1, d1)",
            "last_day(d1, year)",
            "extract(year from d1)",
        ] {
            check(
                &[],
                &[
                    &format!("select {call} {from}"),
                    &format!("select 1 {from} where {call} is null order by {call}"),
                    &format!("select (select {call} from (select 1 as k) z) {from}"),
                ],
            );
        }
        for call in [
            "date_trunc(year, d)",
            "dateadd(day, day, d1)",
            "next_day(d1, day)",
            "trunc(d1, year)",
            "time_slice(d1, 1, day)",
            "upper(year)",
        ] {
            let inner = format!("select (select {call} from (select 1 as k) z) {from}");
            check(&[&format!("select {call} {from}"), &inner], &[]);
        }
    }

    /// Fails instead of hanging: each shape has two or three reads of the level
    /// below, which no computer follows one by one at this depth.
    #[test]
    fn deep_statements_are_checked_once_per_query() {
        const LEVELS: usize = 40;
        let mut shapes = Vec::new();
        for (start, level) in [
            (
                "select 1 as k",
                "select p.*, q1.*, q2.* from (@) p, (select 1 as k#) q1, (select 1 as m#) q2",
            ),
            (
                "select * from a, b",
                "select *, 1 as k# from (@) p, (select 1 as m#) q",
            ),
            (
                "select * from a, b",
                "select * from (@) p union all (select 1, 2, 3, 4)",
            ),
            (
                "select * from a, b",
                "select * from (@) p order by (select 1 where 1 = x)",
            ),
            (
                "select x from a",
                "select x from a where x in (@) or exists (select x)",
            ),
            (
                "select x from a",
                "with w as (@) select p.x from w p, w q where p.x = 1",
            ),
            (
                "select x from a",
                "with recursive w as (@ union all select x from w) select x from w",
            ),
        ] {
            let mut sql = start.to_string();
            for n in 0..LEVELS {
                sql = level.replace('@', &sql).replace('#', &n.to_string());
            }
            shapes.push(sql);
        }
        let mut chain = "with w0 as (select x from a)".to_string();
        for n in 1..=LEVELS {
            let below = n - 1;
            chain.extend([format!(
                ", w{n} as (select p.* from w{below} p join w{below} q on p.x = q.x)"
            )]);
        }
        shapes.push(format!("{chain} select x from w{LEVELS}"));
        for sql in shapes {
            let (done, wait) = mpsc::channel();
            let text = sql.clone();
            std::thread::Builder::new()
                .stack_size(256 << 20)
                .spawn(move || done.send(code(&text)))
                .unwrap();
            let found = wait.recv_timeout(Duration::from_secs(60));
            assert_eq!(found.as_deref(), Ok(""), "{}", &sql[..sql.len().min(200)]);
        }
    }
}
