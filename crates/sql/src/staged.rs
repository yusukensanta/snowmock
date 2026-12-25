//! The columns of staged files in a query (`SELECT $1 FROM @s`).
//!
//! A staged location is a table without a list of columns: `$n` is the n-th
//! field of a record, `METADATA$FILENAME` and a few more tell where the record
//! comes from, and a `*` has nothing to show. The engine needs a table with
//! columns, so [`SqlQuery::with_staged`] finds out for each `$n` and `METADATA$`
//! name which source of which `FROM` it reads. The service then makes a table
//! of exactly those columns.
//!
//! On Snowflake `$n` works on any source: it is the column of that name, or
//! else the n-th one, and with two sources that have one it is ambiguous. All
//! of this is as recorded on 2026-12-25 (`docs/internals/stages.md`).

use std::collections::BTreeSet;
use std::ops::ControlFlow;

use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{
    Expr, FunctionArg, FunctionArgExpr, FunctionArguments, Ident, JoinConstraint, JoinOperator,
    ObjectName, ObjectNamePart, OrderBy, Query, Select, SelectItem,
    SelectItemQualifiedWildcardKind, SetExpr, TableAlias, TableFactor, TableWithJoins, Value,
    VisitMut, VisitorMut, WildcardAdditionalOptions, visit_relations,
};
use sqlparser::tokenizer::Span;

use crate::ctes::Ctes;
use crate::names::ObjName;
use crate::query::{ColumnsOf, SqlQuery, column_ref, known_columns, number_repeats, parts};
use crate::stage::source::{StagedSource, is_staged, staged_source};

/// The columns of a staged file besides its fields.
pub const METADATA: [&str; 5] = [
    "METADATA$FILENAME",
    "METADATA$FILE_ROW_NUMBER",
    "METADATA$FILE_CONTENT_KEY",
    "METADATA$FILE_LAST_MODIFIED",
    "METADATA$START_SCAN_TIME",
];

/// The name that a staged location without an alias has.
const DEFAULT_ALIAS: &str = "STAGE";

/// The highest `n` of a field `$n` of staged files (recorded).
const FIELDS: usize = 4096;

/// How the name of a subquery without one starts: with a control character,
/// so that no name that someone wrote is the same.
const UNNAMED: char = '\u{1e}';

fn named(name: &str) -> TableAlias {
    TableAlias {
        explicit: true,
        name: Ident::with_quote('"', name),
        columns: Vec::new(),
        at: None,
    }
}

/// Staged files as a query reads them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedRead {
    /// The table name that stands for them in the query.
    pub name: ObjName,
    /// The files and how to read them.
    pub source: StagedSource,
    /// The fields `$n` that the query reads.
    pub fields: BTreeSet<usize>,
    /// The [`METADATA`] columns that the query reads.
    pub metadata: BTreeSet<&'static str>,
}

/// Whether `query` reads staged files.
pub(crate) fn reads(query: &Query) -> bool {
    visit_relations(query, |relation| {
        if is_staged(&ObjName(parts(relation))) {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })
    .is_break()
}

/// The `n` of a name `$n`.
fn number(name: &str) -> Option<usize> {
    let digits = name.strip_prefix('$')?;
    let all = !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit());
    all.then(|| digits.parse().unwrap_or(usize::MAX))
}

/// `$1`, which the parser takes for a placeholder, as the column of that
/// name. A digit in front changes nothing: `$01` is `$1`.
pub(crate) fn field(expr: &mut Expr) {
    match expr {
        Expr::Value(value) => {
            if let Value::Placeholder(name) = &value.value
                && let Some(n) = number(name)
            {
                let name = if n == usize::MAX {
                    name.clone()
                } else {
                    format!("${n}")
                };
                *expr = Expr::Identifier(Ident::with_quote_and_span('"', value.span, name));
            }
        }
        Expr::CompoundIdentifier(ids) => {
            if let Some(last) = ids.last_mut()
                && let Some(n) = number(&last.value)
            {
                last.value = format!("${n}");
            }
        }
        _ => {}
    }
}

/// `line` and `position` of an error message.
fn place(span: Span) -> String {
    let at = span.start;
    format!(
        "error line {} at position {}",
        at.line,
        at.column.saturating_sub(1)
    )
}

fn invalid_identifier(name: &str, span: Span) -> SfError {
    SfError::new(
        "000904",
        "42000",
        format!(
            "SQL compilation error: {}\ninvalid identifier '{name}'",
            place(span)
        ),
    )
}

fn ambiguous(name: &str) -> SfError {
    SfError::new(
        "002028",
        "42601",
        format!("SQL compilation error:\nambiguous column name '{name}'"),
    )
}

/// What the columns of a source are.
enum Columns {
    /// Those of the staged files at this index of [`Resolver::found`].
    Staged(usize),
    /// These, by their engine names.
    Known(Vec<String>),
    /// Not known here, for example those of a `SELECT *`.
    Unknown,
}

/// One source of a `FROM`.
struct Source {
    /// To know it when the visitor gets there.
    factor: *const TableFactor,
    /// The name that a column can be qualified with.
    name: Option<Ident>,
    /// The table's name, for a table without an alias.
    table: Option<ObjectName>,
    columns: Columns,
}

/// Whether a source has a column.
#[derive(Clone, Copy, PartialEq)]
enum Has {
    No,
    Yes,
    Maybe,
}

impl Source {
    fn is(&self, qualifier: &str) -> bool {
        self.name.as_ref().is_some_and(|n| n.value == qualifier)
    }

    fn staged(&self) -> Option<usize> {
        match self.columns {
            Columns::Staged(index) => Some(index),
            _ => None,
        }
    }

    fn has(&self, name: &str) -> Has {
        let there = match &self.columns {
            Columns::Staged(_) => number(name).is_some_and(|n| n > 0) || METADATA.contains(&name),
            Columns::Known(names) => {
                names.iter().any(|c| c == name)
                    || number(name).is_some_and(|n| (1..=names.len()).contains(&n))
            }
            Columns::Unknown => return Has::Maybe,
        };
        if there { Has::Yes } else { Has::No }
    }
}

/// The sources that a `SELECT` gives to the names in it.
struct Frame {
    sources: Vec<Source>,
    /// How many of them a name can see, innermost last; all when empty. An
    /// item of a `FROM` doesn't see the ones after it, and one that isn't
    /// `LATERAL` none.
    limits: Vec<usize>,
    /// The names of the result, once the visitor has left the `SELECT` for
    /// the `ORDER BY` after it.
    results: Option<Vec<String>>,
    /// Whether a name that isn't found here is not looked for further out.
    closed: bool,
}

impl Frame {
    fn visible(&self) -> &[Source] {
        &self.sources[..self.limits.last().copied().unwrap_or(self.sources.len())]
    }
}

/// What a query consists of.
enum Body {
    Select(*const Select),
    /// A set operation, with the names of its result if they are known.
    Other(Vec<String>),
}

struct Resolver<'a> {
    sql: &'a SqlQuery,
    resolve: &'a dyn Fn(&ObjName) -> ObjName,
    columns: &'a ColumnsOf<'a>,
    ctes: Ctes<Option<Vec<String>>>,
    /// The `SELECT` that each query around the cursor consists of, whose
    /// names its `ORDER BY` can read.
    bodies: Vec<Body>,
    frames: Vec<Frame>,
    /// How many subqueries without a name were given one.
    unnamed: usize,
    found: Vec<StagedRead>,
}

/// The items of a `FROM` in the order the visitor meets them.
fn factors<'a>(tables: &'a mut TableWithJoins, into: &mut Vec<&'a mut TableFactor>) {
    let joined = tables.joins.iter_mut().map(|join| &mut join.relation);
    for factor in std::iter::once(&mut tables.relation).chain(joined) {
        if let TableFactor::NestedJoin {
            table_with_joins,
            alias: None,
        } = factor
        {
            factors(table_with_joins, into);
        } else {
            into.push(factor);
        }
    }
}

/// Whether a join in `tables` is `NATURAL`, and whether one has a `USING`.
fn merged(tables: &TableWithJoins) -> (bool, bool) {
    let mut found = (false, false);
    let inner = |factor: &TableFactor| match factor {
        TableFactor::NestedJoin {
            table_with_joins, ..
        } => merged(table_with_joins),
        _ => (false, false),
    };
    let relations =
        std::iter::once(&tables.relation).chain(tables.joins.iter().map(|j| &j.relation));
    for (natural, using) in relations.map(inner) {
        found = (found.0 || natural, found.1 || using);
    }
    for join in &tables.joins {
        if let JoinOperator::Join(constraint)
        | JoinOperator::Inner(constraint)
        | JoinOperator::Left(constraint)
        | JoinOperator::LeftOuter(constraint)
        | JoinOperator::Right(constraint)
        | JoinOperator::RightOuter(constraint)
        | JoinOperator::FullOuter(constraint) = &join.join_operator
        {
            found.0 |= matches!(constraint, JoinConstraint::Natural);
            found.1 |= matches!(constraint, JoinConstraint::Using(_));
        }
    }
    found
}

/// The first argument of a call of the function `name`.
fn first<'a>(expr: &'a Expr, name: &str) -> Option<&'a Expr> {
    let Expr::Function(f) = expr else { return None };
    let FunctionArguments::List(list) = &f.args else {
        return None;
    };
    match list.args.first()? {
        FunctionArg::Unnamed(FunctionArgExpr::Expr(first)) if f.name.to_string() == name => {
            Some(first)
        }
        _ => None,
    }
}

/// The column that the input of a `FLATTEN` is, or that it is a path into:
/// its qualifier and its name. `None` for any other source and any other input.
fn flattened(factor: &TableFactor) -> Option<(Option<&str>, &str)> {
    let TableFactor::Derived {
        lateral: true,
        subquery,
        ..
    } = factor
    else {
        return None;
    };
    let SetExpr::Select(select) = subquery.body.as_ref() else {
        return None;
    };
    let SelectItem::ExprWithAlias { expr, .. } = select.projection.first()? else {
        return None;
    };
    let mut input = first(first(expr, "unnest")?, "snowmock_flatten")?;
    while let Some(inner) = first(input, "get") {
        input = inner;
    }
    match input {
        Expr::Identifier(name) => Some((None, &name.value)),
        Expr::CompoundIdentifier(ids) => match ids.as_slice() {
            [qualifier, name] => Some((Some(&qualifier.value), &name.value)),
            _ => None,
        },
        _ => None,
    }
}

impl Resolver<'_> {
    /// The staged files `name` stands for, as an index into `found`.
    fn staged(&mut self, name: ObjName) -> SfResult<usize> {
        if let Some(at) = self.found.iter().position(|read| read.name == name) {
            return Ok(at);
        }
        self.found.push(StagedRead {
            source: staged_source(&name)?,
            name,
            fields: BTreeSet::new(),
            metadata: BTreeSet::new(),
        });
        Ok(self.found.len() - 1)
    }

    fn source(&mut self, factor: &mut TableFactor) -> SfResult<Source> {
        let at = std::ptr::from_ref(&*factor);
        let mut table = None;
        let (alias, mut columns) = match factor {
            TableFactor::Table {
                name, alias, args, ..
            } => {
                let written = ObjName(parts(name));
                let columns = if is_staged(&written) {
                    if alias.is_none() {
                        *alias = Some(named(DEFAULT_ALIAS));
                    }
                    Columns::Staged(self.staged(written)?)
                } else if args.is_some() {
                    Columns::Unknown
                } else {
                    if alias.is_none() {
                        table = Some(name.clone());
                    }
                    let known = if self.sql.is_cte(name) {
                        self.ctes.get(written.last()).cloned().flatten()
                    } else {
                        (self.columns)(&(self.resolve)(&written).0)
                    };
                    known.map_or(Columns::Unknown, Columns::Known)
                };
                (alias.clone(), columns)
            }
            TableFactor::Derived {
                subquery, alias, ..
            } => {
                // A name for the columns that are found by their place, so
                // that no other source around them can have it.
                if alias.is_none() {
                    self.unnamed += 1;
                    *alias = Some(named(&format!("{UNNAMED}{}", self.unnamed)));
                }
                (
                    alias.clone(),
                    known_columns(&subquery.body).map_or(Columns::Unknown, Columns::Known),
                )
            }
            _ => (None, Columns::Unknown),
        };
        if let Some(alias) = alias.as_ref().filter(|a| !a.columns.is_empty()) {
            if matches!(columns, Columns::Staged(_)) {
                return Err(SfError::not_supported(
                    "names for the columns of a staged location",
                ));
            }
            columns = Columns::Known(alias.columns.iter().map(|c| c.name.value.clone()).collect());
        }
        let name = alias.map(|a| a.name).or_else(|| {
            let last = table.as_ref()?.0.last()?.as_ident()?;
            Some(last.clone())
        });
        Ok(Source {
            factor: at,
            name,
            table,
            columns,
        })
    }

    fn select(&mut self, select: &mut Select) -> SfResult<()> {
        let mut sources = Vec::new();
        let mut all = Vec::new();
        let (mut natural, mut using) = (false, false);
        for tables in &mut select.from {
            let (n, u) = merged(tables);
            (natural, using) = (natural || n, using || u);
            factors(tables, &mut all);
        }
        let mut inputs = Vec::new();
        for factor in all {
            sources.push(self.source(factor)?);
            let input = flattened(factor).map(|(q, n)| (q.map(str::to_string), n.to_string()));
            inputs.push(input);
        }
        if sources.iter().any(|s| s.staged().is_some()) {
            for (at, source) in sources.iter().enumerate() {
                let Some(name) = &source.name else { continue };
                let same = |other: &Source| other.is(&name.value);
                if sources[..at].iter().any(same) {
                    return Err(SfError::new(
                        "002027",
                        "42601",
                        format!("SQL compilation error:\nduplicate alias '{}'", name.value),
                    ));
                }
            }
            if natural {
                return Err(SfError::not_supported(
                    "NATURAL JOIN with a staged location",
                ));
            }
            wildcards(select, &sources, &inputs, using)?;
        }
        self.frames.push(Frame {
            sources,
            limits: Vec::new(),
            results: None,
            closed: false,
        });
        self.check_items(select)
    }

    /// The error for an item of a select list that is a column which no source
    /// can have, because all are staged files. Elsewhere such a name can be
    /// another thing than a column (`DATEADD(day, …)`); the engine knows.
    fn check_items(&self, select: &Select) -> SfResult<()> {
        let only_staged = |f: &Frame| f.visible().iter().all(|s| s.staged().is_some());
        let mut around = self.frames.iter();
        if !around.all(only_staged) || self.frames.iter().all(|f| f.visible().is_empty()) {
            return Ok(());
        }
        for (at, item) in select.projection.iter().enumerate() {
            let SelectItem::ExprWithAlias {
                expr: Expr::Identifier(id),
                ..
            } = item
            else {
                continue;
            };
            // An item can read another one by its alias.
            let mut others = select.projection.iter().enumerate();
            let aliased = others.any(|(other, item)| {
                other != at
                    && matches!(item, SelectItem::ExprWithAlias { alias, .. } if alias.value == id.value)
            });
            if number(&id.value).is_none() && !METADATA.contains(&id.value.as_str()) && !aliased {
                return Err(invalid_identifier(&id.value, id.span));
            }
        }
        Ok(())
    }

    /// The column `name`, qualified or not: what stands for it in the
    /// engine's query, or `None` when it stays as it is.
    fn column(&mut self, qualifier: Option<&Ident>, name: &Ident) -> SfResult<Option<Vec<Ident>>> {
        let field = number(&name.value);
        let written = || match qualifier {
            Some(q) => format!("{}.{}", q.value, name.value),
            None => name.value.clone(),
        };
        let start = qualifier.unwrap_or(name).span;
        let mut any = false;
        for (at, frame) in self.frames.iter().enumerate().rev() {
            // After the SELECT, a name of the result comes first.
            if qualifier.is_none() && frame.results.iter().flatten().any(|r| *r == name.value) {
                return Ok(None);
            }
            if frame.closed {
                // The engine finds the name, or fails.
                return Ok(None);
            }
            let sources = frame.visible();
            any |= !sources.is_empty();
            let source = if let Some(q) = qualifier {
                let Some(source) = sources.iter().find(|s| s.is(&q.value)) else {
                    continue;
                };
                match source.has(&name.value) {
                    Has::Yes => source,
                    Has::No if source.staged().is_some() || field.is_some() => {
                        return Err(invalid_identifier(&written(), start));
                    }
                    _ => return Ok(None),
                }
            } else {
                let having = |has| sources.iter().filter(move |s| s.has(&name.value) == has);
                match (having(Has::Yes).count(), having(Has::Maybe).count()) {
                    (0, 0) => continue,
                    // The engine finds the name, or fails.
                    (0, 1) => return Ok(None),
                    (1, 0) => having(Has::Yes)
                        .next()
                        .ok_or_else(|| SfError::internal("a source of a column"))?,
                    (_, 0) => return Err(ambiguous(&name.value)),
                    _ => {
                        return Err(SfError::not_supported(format!(
                            "'{}' without the name of its table, beside a source whose columns \
                             aren't listed",
                            name.value
                        )));
                    }
                }
            };
            if let Some(name) = &source.name
                && let mut inner = self.frames[at + 1..].iter()
                && inner.any(|f| f.visible().iter().any(|s| s.is(&name.value)))
            {
                return Err(SfError::not_supported(format!(
                    "'{}' of an outer source whose name '{}' an inner one has too",
                    written(),
                    name.value
                )));
            }
            let column = match &source.columns {
                Columns::Staged(_) if field.is_some_and(|n| n > FIELDS) => {
                    // Beyond 32 bits it is no field at all (recorded).
                    let is_field = field.is_some_and(|n| i32::try_from(n).is_ok());
                    return Err(if is_field {
                        SfError::new(
                            "001431",
                            "42601",
                            format!(
                                "SQL compilation error:\ncolumn '{}' does not exist",
                                name.value
                            ),
                        )
                    } else {
                        invalid_identifier(&written(), start)
                    });
                }
                Columns::Staged(index) => {
                    let read = &mut self.found[*index];
                    if let Some(n) = field {
                        read.fields.insert(n);
                    }
                    read.metadata
                        .extend(METADATA.iter().filter(|m| **m == name.value));
                    name.value.clone()
                }
                Columns::Known(names) => match field.and_then(|n| names.get(n - 1)) {
                    Some(nth) if !names.contains(&name.value) => nth.clone(),
                    _ => return Ok(None),
                },
                Columns::Unknown => return Ok(None),
            };
            let mut ids: Vec<Ident> = source.name.iter().cloned().collect();
            ids.push(Ident::with_quote_and_span('"', name.span, column));
            return Ok(Some(ids));
        }
        // The `ORDER BY` of a set operation has no sources.
        if any && field.is_some() {
            return Err(invalid_identifier(&written(), start));
        }
        Ok(None)
    }

    fn expr(&mut self, expr: &mut Expr) -> SfResult<()> {
        let (qualifier, name) = match &*expr {
            Expr::Identifier(name) => (None, name),
            Expr::CompoundIdentifier(ids) => match ids.as_slice() {
                [qualifier, name] => (Some(qualifier), name),
                _ => return Ok(()),
            },
            _ => return Ok(()),
        };
        let known = number(&name.value).is_some() || METADATA.contains(&name.value.as_str());
        if !known && qualifier.is_none() {
            return Ok(());
        }
        if let Some(mut ids) = self.column(qualifier, name)? {
            *expr = if ids.len() == 1 {
                Expr::Identifier(ids.remove(0))
            } else {
                Expr::CompoundIdentifier(ids)
            };
        }
        Ok(())
    }
}

/// The fields of the staged `source` that a `*` shows: each `$n` that the path
/// of a `FLATTEN` in the same `FROM` reads.
fn flattened_fields(
    source: &Source,
    sources: &[Source],
    inputs: &[Option<(Option<String>, String)>],
) -> Vec<SelectItem> {
    let staged_before = |at: usize| {
        let before = sources[..at].iter();
        before.filter(|s| s.staged().is_some()).count()
    };
    let mut names: Vec<&str> = Vec::new();
    for (at, input) in inputs.iter().enumerate() {
        let Some((qualifier, name)) = input else {
            continue;
        };
        let this = match qualifier {
            Some(q) => source.is(q),
            None => staged_before(at) == 1,
        };
        if this && number(name).is_some() && !names.contains(&name.as_str()) {
            names.push(name);
        }
    }
    names
        .into_iter()
        .map(|name| {
            let name = Ident::with_quote('"', name);
            let ids = source.name.iter().cloned().chain([name.clone()]).collect();
            SelectItem::ExprWithAlias {
                expr: Expr::CompoundIdentifier(ids),
                alias: name,
            }
        })
        .collect()
}

/// `source.*` for a source of ordinary columns.
fn all_of(source: &Source) -> SfResult<SelectItem> {
    let name = match (&source.table, &source.name) {
        (Some(table), _) => table.clone(),
        (None, Some(alias)) => ObjectName::from(vec![alias.clone()]),
        (None, None) => {
            return Err(SfError::not_supported(
                "SELECT * over a staged location and a source without a name",
            ));
        }
    };
    Ok(SelectItem::QualifiedWildcard(
        SelectItemQualifiedWildcardKind::ObjectName(name),
        WildcardAdditionalOptions::default(),
    ))
}

/// Refuses a wildcard with options.
fn plain(options: &WildcardAdditionalOptions) -> SfResult<()> {
    if *options == WildcardAdditionalOptions::default() {
        Ok(())
    } else {
        Err(SfError::not_supported(
            "a wildcard with EXCLUDE, RENAME or the like over a staged location",
        ))
    }
}

/// Writes out the wildcards of a `SELECT` that reads staged files. Those have
/// no columns for a `*`, except a `$n` that the path of a `FLATTEN` in the same
/// `FROM` reads (`inputs`: what each source flattens).
fn wildcards(
    select: &mut Select,
    sources: &[Source],
    inputs: &[Option<(Option<String>, String)>],
    using: bool,
) -> SfResult<()> {
    let is_wildcard = |i: &SelectItem| {
        matches!(
            i,
            SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..)
        )
    };
    if !select.projection.iter().any(is_wildcard) {
        return Ok(());
    }
    let shown = |source: &Source| flattened_fields(source, sources, inputs);
    let mut items = Vec::new();
    for item in std::mem::take(&mut select.projection) {
        match &item {
            SelectItem::Wildcard(o) => {
                plain(o)?;
                if using {
                    return Err(SfError::not_supported(
                        "SELECT * over a staged location and a join with USING",
                    ));
                }
                for source in sources {
                    if source.staged().is_some() {
                        items.extend(shown(source));
                    } else {
                        items.push(all_of(source)?);
                    }
                }
            }
            SelectItem::QualifiedWildcard(SelectItemQualifiedWildcardKind::ObjectName(name), o) => {
                let source = match name.0.as_slice() {
                    [ObjectNamePart::Identifier(q)] => sources
                        .iter()
                        .find(|s| s.staged().is_some() && s.is(&q.value)),
                    _ => None,
                };
                if let Some(source) = source {
                    plain(o)?;
                    items.extend(shown(source));
                } else {
                    items.push(item);
                }
            }
            _ => items.push(item),
        }
    }
    if items.is_empty() {
        return Err(SfError::new(
            "001080",
            "42601",
            format!(
                "SQL compilation error: {}\nSELECT with no columns",
                place(select.select_token.0.span)
            ),
        ));
    }
    select.projection = number_repeats(items);
    Ok(())
}

fn flow(result: SfResult<()>) -> ControlFlow<SfError> {
    match result {
        Ok(()) => ControlFlow::Continue(()),
        Err(e) => ControlFlow::Break(e),
    }
}

impl VisitorMut for Resolver<'_> {
    type Break = SfError;

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<SfError> {
        self.ctes.enter(query, |cte| {
            if cte.alias.columns.is_empty() {
                known_columns(&cte.query.body)
            } else {
                let names = cte.alias.columns.iter().map(|c| c.name.value.clone());
                Some(names.collect())
            }
        });
        self.bodies.push(match query.body.as_ref() {
            SetExpr::Select(select) => Body::Select(std::ptr::from_ref(select.as_ref())),
            other => Body::Other(known_columns(other).unwrap_or_default()),
        });
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, query: &mut Query) -> ControlFlow<SfError> {
        if matches!(self.bodies.pop(), Some(Body::Select(_))) {
            self.frames.pop();
        }
        self.ctes.leave(query);
        ControlFlow::Continue(())
    }

    fn pre_visit_order_by(&mut self, _: &mut OrderBy) -> ControlFlow<SfError> {
        // The one after a set operation reads its result only.
        if let Some(Body::Other(names)) = self.bodies.last() {
            self.frames.push(Frame {
                sources: Vec::new(),
                limits: Vec::new(),
                results: Some(names.clone()),
                closed: true,
            });
        }
        ControlFlow::Continue(())
    }

    fn post_visit_order_by(&mut self, _: &mut OrderBy) -> ControlFlow<SfError> {
        if let Some(Body::Other(_)) = self.bodies.last() {
            self.frames.pop();
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, select: &mut Select) -> ControlFlow<SfError> {
        flow(self.select(select))
    }

    fn post_visit_select(&mut self, select: &mut Select) -> ControlFlow<SfError> {
        if matches!(self.bodies.last(), Some(Body::Select(body)) if std::ptr::eq(*body, select)) {
            if let Some(frame) = self.frames.last_mut() {
                let names = select.projection.iter().filter_map(|item| match item {
                    SelectItem::ExprWithAlias { alias, .. } => Some(alias.value.clone()),
                    SelectItem::UnnamedExpr(expr) => column_ref(expr).map(|id| id.value.clone()),
                    _ => None,
                });
                frame.results = Some(names.collect());
            }
        } else {
            self.frames.pop();
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &mut TableFactor) -> ControlFlow<SfError> {
        if let Some(frame) = self.frames.last_mut() {
            let mut sources = frame.sources.iter();
            if let Some(at) = sources.position(|s| std::ptr::eq(s.factor, factor)) {
                let alone = matches!(factor, TableFactor::Derived { lateral: false, .. });
                frame.limits.push(if alone { 0 } else { at });
            }
        }
        ControlFlow::Continue(())
    }

    fn post_visit_table_factor(&mut self, factor: &mut TableFactor) -> ControlFlow<SfError> {
        if let Some(frame) = self.frames.last_mut()
            && frame.sources.iter().any(|s| std::ptr::eq(s.factor, factor))
        {
            frame.limits.pop();
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<SfError> {
        flow(self.expr(expr))
    }
}

impl SqlQuery {
    /// Whether the query reads staged files.
    #[must_use]
    pub fn reads_staged(&self) -> bool {
        reads(&self.query)
    }

    /// The query with every column of staged files named and qualified, and
    /// what it reads of them. `resolve` and `columns` are as for
    /// [`render_checked`](Self::render_checked); they needn't know the staged ones.
    ///
    /// # Errors
    /// `000904` for a name that no source has, `002028` for one that several
    /// have, `001080` for a `*` without columns, `002027` for two sources of
    /// one name.
    pub fn with_staged(
        &self,
        resolve: &dyn Fn(&ObjName) -> ObjName,
        columns: &ColumnsOf<'_>,
    ) -> SfResult<(Self, Vec<StagedRead>)> {
        let mut out = self.clone();
        let mut resolver = Resolver {
            sql: self,
            resolve,
            columns,
            ctes: Ctes::new(),
            bodies: Vec::new(),
            frames: Vec::new(),
            unnamed: 0,
            found: Vec::new(),
        };
        if let ControlFlow::Break(e) = VisitMut::visit(&mut *out.query, &mut resolver) {
            return Err(e);
        }
        Ok((out, resolver.found))
    }
}
