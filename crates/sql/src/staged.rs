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

use crate::walk::{Visit, VisitMut, visit_expressions, visit_relations};
use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{
    ExcludeSelectItem, Expr, Function, FunctionArg, FunctionArgExpr, FunctionArguments, Ident,
    JoinConstraint, JoinOperator, ObjectName, ObjectNamePart, OrderBy, Query, Select, SelectItem,
    SelectItemQualifiedWildcardKind, SetExpr, TableAlias, TableFactor, TableWithJoins, Value,
    Visitor, VisitorMut, WildcardAdditionalOptions,
};
use sqlparser::tokenizer::Span;

use crate::calls::FunctionCall;
use crate::ctes::Ctes;
use crate::names::{ObjName, canon};
use crate::query::{
    ColumnsOf, REPEAT, SqlQuery, column_ref, engine_tree, known_columns, names_of_both,
    number_repeats, parts, repeat_name,
};
use crate::stage::MAX_FIELD;
use crate::stage::source::{StagedSource, is_staged, staged_source};
use crate::staged_source::{MARKER, OWN, is_location, stands_for, with_fields};
use crate::star;
use crate::unnamed::HIDDEN;

/// The columns of a staged file besides its fields.
pub const METADATA: [&str; 5] = [
    "METADATA$FILENAME",
    "METADATA$FILE_ROW_NUMBER",
    "METADATA$FILE_CONTENT_KEY",
    "METADATA$FILE_LAST_MODIFIED",
    "METADATA$START_SCAN_TIME",
];

/// The name that a staged location without an alias has.
pub(crate) const DEFAULT_ALIAS: &str = "STAGE";

/// The number of the first subquery that gets a hidden name here: beyond the
/// number of queries that a statement can have, which `unnamed.rs` counts.
const UNNAMED: usize = 1_000_000;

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
    /// The keys of `$1` that the query reads, when it reads nothing else of it.
    pub keys: Keys,
    /// The [`METADATA`] columns that the query reads.
    pub metadata: BTreeSet<&'static str>,
}

/// What is read of a record that is an object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Keys {
    /// The values of these keys (`$1:a`, `$1:b.c[0]`), and nothing else.
    Only(BTreeSet<String>),
    /// The record itself, or something that isn't known.
    All,
}

impl Keys {
    fn add(&mut self, key: Option<String>) {
        match (&mut *self, key) {
            (Self::Only(keys), Some(key)) => {
                keys.insert(key);
            }
            _ => *self = Self::All,
        }
    }

    /// Whether the key `name` is read.
    #[must_use]
    pub fn has(&self, name: &str) -> bool {
        match self {
            Self::Only(keys) => keys.contains(name),
            Self::All => true,
        }
    }
}

/// The value and the key of a path's first step, `get(<value>, '<key>')`, as
/// `path_access` writes it.
fn step(expr: &Expr) -> Option<(&Expr, &str)> {
    let Expr::Function(f) = expr else { return None };
    let FunctionArguments::List(list) = &f.args else {
        return None;
    };
    let [
        FunctionArg::Unnamed(FunctionArgExpr::Expr(value)),
        FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Value(key))),
    ] = list.args.as_slice()
    else {
        return None;
    };
    match &key.value {
        Value::SingleQuotedString(key) if f.name.to_string() == "get" => Some((value, key)),
        _ => None,
    }
}

/// The keys of the record `$1` that expressions over staged files read, each
/// given as SQL text.
///
/// # Errors
/// `001003` when a text is not an expression.
pub fn keys_read<'a>(exprs: impl Iterator<Item = &'a str>) -> SfResult<Keys> {
    struct Found {
        keys: Keys,
        /// The `$1` that the key before it was read from.
        seen: Option<*const Expr>,
    }
    impl Visitor for Found {
        type Break = ();

        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            if let Some((value, key)) = step(expr)
                && is_record(value)
            {
                self.keys.add(Some(key.to_string()));
                self.seen = Some(std::ptr::from_ref(value));
            } else if is_record(expr) && self.seen.take() != Some(std::ptr::from_ref(expr)) {
                self.keys.add(None);
            }
            ControlFlow::Continue(())
        }
    }
    let mut found = Found {
        keys: Keys::Only(BTreeSet::new()),
        seen: None,
    };
    for text in exprs {
        let expr = engine_tree(text)?;
        let _ = Visit::visit(&expr, &mut found);
    }
    Ok(found.keys)
}

/// Whether `expr` is the column `$1`.
fn is_record(expr: &Expr) -> bool {
    matches!(expr, Expr::Identifier(_) | Expr::CompoundIdentifier(_))
        && column_ref(expr).is_some_and(|name| number(&name.value) == Some(1))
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

/// Whether `query`, not yet normalised, names a column by its place: `$1`
/// or `t.$1`. A quoted `"$1"` alone doesn't count: see [`has_quoted_places`].
pub(crate) fn has_places(query: &Query) -> bool {
    names_a_place(query, false)
}

/// Whether `query` has a quoted `"$1"`. That is the column of the name, or the
/// first one where no column has it (recorded 2026-12-30, #743). Not where a
/// lambda takes such a name: that is the parameter's.
pub(crate) fn has_quoted_places(query: &Query) -> bool {
    names_a_place(query, true) && !takes_a_place(query)
}

/// Whether a lambda of `query` has a parameter `"$n"`.
fn takes_a_place(query: &Query) -> bool {
    visit_expressions(query, |expr| match expr {
        Expr::Lambda(lambda)
            if lambda
                .params
                .iter()
                .any(|p| number(&p.name.value).is_some()) =>
        {
            ControlFlow::Break(())
        }
        _ => ControlFlow::Continue(()),
    })
    .is_break()
}

fn names_a_place(query: &Query, quoted: bool) -> bool {
    visit_expressions(query, |expr| {
        let written =
            |id: &Ident| id.quote_style.is_some() == quoted && number(&id.value).is_some();
        let found = match expr {
            Expr::Value(value) => {
                !quoted
                    && matches!(&value.value, Value::Placeholder(name) if number(name).is_some())
            }
            Expr::Identifier(id) => written(id),
            Expr::CompoundIdentifier(ids) => ids.last().is_some_and(written),
            _ => false,
        };
        if found {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })
    .is_break()
}

/// The names that stand for the unqualified `$n` in `name`, over the joins of
/// `frame`: `None` where they show no n-th column. `own` is whether the name
/// sees all of them: not from a subquery, where a source can have the column's
/// name too. Nor do the names in one of the sources see all of them.
fn of_join(frame: &Frame, own: bool, name: &Ident, n: usize) -> SfResult<Option<Vec<Ident>>> {
    let refused = |why: &str| {
        SfError::not_supported(format!(
            "'{}' over a join with USING or NATURAL{why}",
            name.value
        ))
    };
    let shown = frame
        .shown
        .as_ref()
        .filter(|_| own && frame.limits.is_empty());
    let Some(shown) = shown else {
        return Err(refused(""));
    };
    let Some(column) = n.checked_sub(1).and_then(|at| shown.get(at)) else {
        return Ok(None);
    };
    if column.taken {
        return Err(refused(
            ", of a column whose name an item of the SELECT has",
        ));
    }
    let mut ids: Vec<Ident> = column.source.iter().cloned().collect();
    ids.push(Ident::with_quote_and_span(
        '"',
        name.span,
        column.name.clone(),
    ));
    Ok(Some(ids))
}

/// The `n` of a name `$n`.
pub(crate) fn number(name: &str) -> Option<usize> {
    let digits = name.strip_prefix('$')?;
    let all = !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit());
    all.then(|| digits.parse().unwrap_or(usize::MAX))
}

/// `$1`, which the parser takes for a placeholder, as the column of that name.
pub(crate) fn field(expr: &mut Expr) {
    if let Expr::Value(value) = expr
        && let Value::Placeholder(name) = &value.value
        && number(name).is_some()
    {
        let name = Ident::with_quote_and_span('"', value.span, name.clone());
        *expr = Expr::Identifier(name);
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

const AMBIGUOUS: &str = "002028";

fn ambiguous(name: &str) -> SfError {
    SfError::new(
        AMBIGUOUS,
        "42601",
        format!("SQL compilation error:\nambiguous column name '{name}'"),
    )
}

/// The error for a field beyond [`MAX_FIELD`], whose name is `written` in full.
fn no_such_field(field: Option<usize>, name: &str, written: &str, span: Span) -> SfError {
    // Beyond 32 bits it is no field at all (recorded).
    if field.is_none_or(|n| i32::try_from(n).is_err()) {
        return invalid_identifier(written, span);
    }
    SfError::new(
        "001431",
        "42601",
        format!("SQL compilation error:\ncolumn '{name}' does not exist"),
    )
}

/// The refusal of a name that a source may have whose columns aren't known.
fn unlisted(name: &str) -> SfError {
    SfError::not_supported(format!(
        "'{name}' beside, or in a subquery over, a source whose columns aren't listed"
    ))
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
    /// Whether a list after its alias, or after the name of its CTE, names the
    /// columns.
    renamed: bool,
    /// Whether it is a subquery that stands for staged files in a `MERGE`.
    stands_for: bool,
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

    /// Whether it is a staged location itself.
    fn is_location(&self) -> bool {
        self.staged().is_some() && !self.stands_for
    }

    /// Whether `name` is a column that the query of a `MERGE` has of its own.
    fn has_own(&self, name: &str) -> bool {
        self.stands_for && name.starts_with(OWN) && name != MARKER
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

    /// The same for a name without a qualifier. Such a `$n` isn't that of a
    /// column which `y(a, b)` names: Snowflake looks for it in the other sources
    /// (recorded 2026-12-26).
    fn has_bare(&self, name: &str) -> Has {
        match (&self.columns, self.has(name)) {
            (Columns::Known(names), Has::Yes)
                if self.renamed && !names.iter().any(|c| c == name) =>
            {
                Has::No
            }
            (_, has) => has,
        }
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
    /// Whether a `USING` or `NATURAL` join makes columns of the sources one.
    merged: bool,
    /// The columns that `*` then shows ([`joined`]), where they can be told.
    shown: Option<Vec<Shown>>,
}

/// A column that the `*` over a join shows.
#[derive(Clone)]
struct Shown {
    name: String,
    /// The source to qualify it with, where its name alone won't do.
    source: Option<Ident>,
    /// Whether an item of the `SELECT` has its name ([`taken_names`]).
    taken: bool,
    /// A key of one side of an outer join, which `*` leaves out: only its
    /// source reads it.
    hidden: bool,
}

/// Added to the line of an identifier that a place wrote for the first of
/// repeated columns: the check for ambiguous names passes it over. The mark is
/// not in the name, so it can't be taken for one that someone wrote.
const BY_PLACE: u64 = 1 << 63;

/// Whether [`Resolver::column`] wrote `id` for a place among repeated columns.
pub(crate) fn is_by_place(id: &Ident) -> bool {
    id.span.start.line & BY_PLACE != 0
}

/// The identifier that reads `column` of `source` in place of one at `span`.
fn read_by(source: &Source, mut span: Span, column: String, by_place: bool) -> Vec<Ident> {
    if by_place {
        span.start.line |= BY_PLACE;
    }
    let mut ids: Vec<Ident> = source.name.iter().cloned().collect();
    ids.push(Ident::with_quote_and_span('"', span, column));
    ids
}

/// The engine name that `$n`, written `name`, reads of a source with `names`,
/// and whether it is the first of a name the source has more than once; `None`
/// where a column has the name `$n`, or there is no `n`th one. Where a name is
/// repeated, the place says which column is meant, so the reference is not
/// ambiguous (recorded 2026-12-30, #743): a repeat is read by its engine name,
/// and the first one by its own name, marked [`BY_PLACE`].
fn nth_of(names: &[String], n: usize, name: &String) -> Option<(String, bool)> {
    if names.contains(name) {
        return None;
    }
    let nth = names.get(n.checked_sub(1)?)?;
    let shown = unnumbered(nth);
    let same = |name: &&String| unnumbered(name) == shown;
    if names.iter().filter(same).count() < 2 {
        return Some((nth.clone(), false));
    }
    Some(match names.iter().take(n).filter(same).count() {
        1 => (nth.clone(), true),
        count => (repeat_name(shown.to_string(), count), false),
    })
}

/// `name` without the number of a repeat ([`repeat_name`]). Unlike
/// [`column_name`] it keeps a control character that someone wrote.
fn unnumbered(name: &str) -> &str {
    match name.rsplit_once(REPEAT) {
        Some((base, count)) if count.parse::<usize>().is_ok() => base,
        _ => name,
    }
}

/// The columns that `$n` counts over the joins of `tables`, whose sources are
/// `sources` in their order: the keys of each join, then the other columns of
/// its left side, then those of its right side (recorded 2026-12-30, #743).
/// The keys of a `NATURAL` join are in the order of the left side. These are the
/// columns of `*`, but for an outer join: a side of it that can be `NULL` keeps
/// its keys among its columns, the left one of a `RIGHT` or `FULL` join and the
/// right one of a `LEFT` or `FULL` join.
///
/// `None` wherever a column might not be the one that its name reads: a source
/// whose columns aren't known or are renamed after its alias, two sources of one
/// name, brackets around joins, another kind of join, a `$n` in an `ON`, a key
/// whose name another column has too, and a join without keys after one with
/// them, where Snowflake has `$n` as ambiguous, and an outer join in a chain.
fn joined(tables: &TableWithJoins, sources: &[Source]) -> Option<Vec<Shown>> {
    if sources.len() != tables.joins.len() + 1 {
        return None;
    }
    let mut seen = BTreeSet::new();
    if !sources
        .iter()
        .filter_map(|source| source.name.as_ref())
        .all(|name| seen.insert(name.value.as_str()))
    {
        return None;
    }
    let mut shown = columns_of(sources.first()?)?;
    // The keys so far: each is one column, which its name alone reads.
    let mut merged: Vec<String> = Vec::new();
    for (join, source) in tables.joins.iter().zip(&sources[1..]) {
        let mut right = columns_of(source)?;
        let plain = matches!(
            join.join_operator,
            JoinOperator::CrossJoin(_)
                | JoinOperator::Join(_)
                | JoinOperator::Inner(_)
                | JoinOperator::Left(_)
                | JoinOperator::LeftOuter(_)
                | JoinOperator::Right(_)
                | JoinOperator::RightOuter(_)
                | JoinOperator::FullOuter(_)
        );
        if !plain {
            return None;
        }
        if let Some(JoinConstraint::On(on)) = constraint(&join.join_operator)
            && names_in(on)
        {
            return None;
        }
        let keys: Vec<String> = match constraint(&join.join_operator) {
            Some(JoinConstraint::Using(names)) => {
                names.iter().filter_map(|n| parts(n).pop()).collect()
            }
            Some(JoinConstraint::Natural) => shown
                .iter()
                .filter(|l| right.iter().any(|r| r.name == l.name))
                .map(|l| l.name.clone())
                .collect(),
            _ => Vec::new(),
        };
        if keys.is_empty() && !merged.is_empty() {
            return None;
        }
        // Which side keeps its keys: the one that can be NULL.
        let (keeps_left, keeps_right) = match join.join_operator {
            JoinOperator::Left(_) | JoinOperator::LeftOuter(_) => (false, true),
            JoinOperator::Right(_) | JoinOperator::RightOuter(_) => (true, false),
            JoinOperator::FullOuter(_) => (true, true),
            _ => (false, false),
        };
        if (keeps_left || keeps_right) && !keys.is_empty() && tables.joins.len() > 1 {
            return None;
        }
        let keep = |columns: &mut Vec<Shown>, keeps: bool| {
            if keeps {
                for column in columns.iter_mut() {
                    column.hidden = keys.contains(&column.name);
                }
            } else {
                columns.retain(|c| !keys.contains(&c.name));
            }
        };
        let mut next: Vec<Shown> = keys
            .iter()
            .map(|name| Shown {
                name: name.clone(),
                source: None,
                taken: false,
                hidden: false,
            })
            .collect();
        keep(&mut shown, keeps_left);
        keep(&mut right, keeps_right);
        next.append(&mut shown);
        next.append(&mut right);
        shown = next;
        merged.extend(keys);
    }
    qualify(&mut shown, &merged)?;
    Some(shown)
}

/// The columns of one source, or `None` where they aren't known or are renamed
/// after its alias.
fn columns_of(source: &Source) -> Option<Vec<Shown>> {
    let Columns::Known(names) = &source.columns else {
        return None;
    };
    if source.renamed || names.iter().any(|n| number(n).is_some()) {
        return None;
    }
    let shown = names.iter().map(|name| Shown {
        name: name.clone(),
        source: source.name.clone(),
        taken: false,
        hidden: false,
    });
    Some(shown.collect())
}

/// Leaves on each of `shown` the source to qualify it with: none for a name
/// that one column has, or that is a key (`merged`). `None` where a column
/// can't be named.
fn qualify(shown: &mut [Shown], merged: &[String]) -> Option<()> {
    for at in 0..shown.len() {
        if shown[at].hidden {
            shown[at].source.as_ref()?;
            continue;
        }
        let name = &shown[at].name;
        let same = shown.iter().filter(|c| !c.hidden && c.name == *name);
        if same.count() == 1 {
            shown[at].source = None;
        } else if merged.contains(name) || shown[at].source.is_none() {
            return None;
        }
    }
    Some(())
}

/// Whether `on` names a column by its place.
fn names_in(on: &Expr) -> bool {
    visit_expressions(on, |expr| {
        let id = match expr {
            Expr::Identifier(id) => Some(id),
            Expr::CompoundIdentifier(ids) => ids.last(),
            _ => None,
        };
        if id.is_some_and(|id| number(&id.value).is_some()) {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })
    .is_break()
}

/// The names that an item of `select` gives to something else than the column of
/// that name. Such a name can read the item and not the column.
fn taken_names(select: &Select) -> BTreeSet<String> {
    let taken = select.projection.iter().filter_map(|item| match item {
        SelectItem::ExprWithAlias { expr, alias }
            if column_ref(expr).is_none_or(|column| column.value != alias.value) =>
        {
            Some(alias.value.clone())
        }
        _ => None,
    });
    taken.collect()
}

/// The `ON`, `USING` or `NATURAL` of a join.
fn constraint(join: &JoinOperator) -> Option<&JoinConstraint> {
    match join {
        JoinOperator::Join(constraint)
        | JoinOperator::Inner(constraint)
        | JoinOperator::Left(constraint)
        | JoinOperator::LeftOuter(constraint)
        | JoinOperator::Right(constraint)
        | JoinOperator::RightOuter(constraint)
        | JoinOperator::FullOuter(constraint) => Some(constraint),
        _ => None,
    }
}

impl Frame {
    fn visible(&self) -> &[Source] {
        &self.sources[..self.limits.last().copied().unwrap_or(self.sources.len())]
    }
}

/// The columns of a CTE.
#[derive(Clone)]
struct Listed {
    names: Vec<String>,
    /// Whether a list after the CTE's name names them.
    renamed: bool,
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
    ctes: Ctes<Option<Listed>>,
    /// The `SELECT` that each query around the cursor consists of, whose
    /// names its `ORDER BY` can read.
    bodies: Vec<Body>,
    frames: Vec<Frame>,
    /// How many subqueries without a name were given one.
    unnamed: usize,
    /// The first step of the path that the cursor is in: the column that it
    /// starts from, and the key.
    path: Option<(*const Expr, String)>,
    found: Vec<StagedRead>,
    /// Whether the query names places only as a quoted `"$n"`. Such a name
    /// takes a place where that gives an answer, and is otherwise left to the
    /// engine: no statement fails here for it, but one where several sources
    /// can have the name (#743, recorded 2026-12-31).
    lenient: bool,
}

/// The listed columns that the `*` and `t.*` of `select` show.
fn starred(select: &Select, sources: &[Source]) -> Vec<String> {
    let mut names = Vec::new();
    for item in &select.projection {
        let of = match item {
            SelectItem::Wildcard(_) => None,
            SelectItem::QualifiedWildcard(SelectItemQualifiedWildcardKind::ObjectName(of), _) => {
                match of.0.last().and_then(ObjectNamePart::as_ident) {
                    Some(of) => Some(of),
                    None => continue,
                }
            }
            _ => continue,
        };
        for source in sources
            .iter()
            .filter(|s| of.is_none_or(|of| s.is(&of.value)))
        {
            if let Columns::Known(columns) = &source.columns {
                names.extend(columns.iter().cloned());
            }
        }
    }
    names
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

/// The items of a `FROM`, those of a join in brackets included, as [`factors`]
/// finds them.
fn relations(tables: &TableWithJoins) -> Vec<&TableFactor> {
    let joined = tables.joins.iter().map(|join| &join.relation);
    let items = std::iter::once(&tables.relation).chain(joined);
    items
        .flat_map(|factor| match factor {
            TableFactor::NestedJoin {
                table_with_joins,
                alias: None,
            } => relations(table_with_joins),
            _ => vec![factor],
        })
        .collect()
}

/// How many columns the `VALUES` that `factor` consists of has.
fn width(factor: &TableFactor) -> Option<usize> {
    let TableFactor::Derived { subquery, .. } = factor else {
        return None;
    };
    match subquery.body.as_ref() {
        SetExpr::Values(values) => Some(values.rows.first()?.len()),
        _ => None,
    }
}

/// The names in the list after an alias, when there is one for each of the
/// source's columns, which are as many as `count`.
fn renamed(alias: &TableAlias, count: Option<usize>) -> Option<Vec<String>> {
    let names = alias.columns.iter().map(|c| c.name.value.clone());
    (count? == alias.columns.len()).then(|| names.collect())
}

/// `names` without those that the `options` of a wildcard exclude; `None` for
/// other options.
fn without_excluded(
    mut names: Vec<String>,
    options: &WildcardAdditionalOptions,
) -> Option<Vec<String>> {
    let plain = WildcardAdditionalOptions {
        opt_exclude: None,
        ..options.clone()
    };
    if plain != WildcardAdditionalOptions::default() {
        return None;
    }
    let excluded = match &options.opt_exclude {
        Some(ExcludeSelectItem::Single(name)) => std::slice::from_ref(name),
        Some(ExcludeSelectItem::Multiple(names)) => names,
        None => &[],
    };
    let excluded: Vec<String> = excluded.iter().filter_map(|n| parts(n).pop()).collect();
    names.retain(|name| !excluded.contains(name));
    Some(names)
}

/// The joins of a `FROM` that merge columns by their names.
#[derive(Default)]
struct Merged {
    natural: bool,
    using: bool,
    /// A field `$n` that a `USING` names.
    field: Option<String>,
}

impl Merged {
    fn read(&mut self, tables: &TableWithJoins) {
        let joined = tables.joins.iter().map(|j| &j.relation);
        for factor in std::iter::once(&tables.relation).chain(joined) {
            if let TableFactor::NestedJoin {
                table_with_joins, ..
            } = factor
            {
                self.read(table_with_joins);
            }
        }
        for join in &tables.joins {
            let Some(constraint) = constraint(&join.join_operator) else {
                continue;
            };
            match constraint {
                JoinConstraint::Natural => self.natural = true,
                JoinConstraint::Using(columns) => {
                    self.using = true;
                    let mut names = columns.iter().flat_map(parts);
                    self.field = self.field.take().or(names.find(|n| number(n).is_some()));
                }
                _ => {}
            }
        }
    }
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

/// The `$n` of the one location among `sources` that a `*` shows: those that the
/// path of a `FLATTEN` reads, as [`flattened_fields`] takes them. `None` where
/// that can't be told: with several locations, a source that stands for one,
/// another `LATERAL` source than a `FLATTEN` of a column, and an unqualified
/// `$n` before the location.
fn shown_fields(sources: &[&TableFactor]) -> Option<Vec<String>> {
    let mut locations = sources.iter().enumerate().filter(|(_, s)| is_location(s));
    let (Some((at, TableFactor::Table { alias, .. })), None) = (locations.next(), locations.next())
    else {
        return None;
    };
    // Two `FLATTEN`s have columns of one name, which a `$n` can't be told by.
    let laterals = sources
        .iter()
        .filter(|s| matches!(s, TableFactor::Derived { lateral: true, .. }));
    if laterals.count() > 1 || sources.iter().any(|s| stands_for(s).is_some()) {
        return None;
    }
    let location = alias
        .as_ref()
        .map_or_else(|| DEFAULT_ALIAS.to_string(), |a| a.name.value.clone());
    let mut names: Vec<String> = Vec::new();
    for (index, source) in sources.iter().enumerate() {
        if !matches!(source, TableFactor::Derived { lateral: true, .. }) {
            continue;
        }
        let (qualifier, name) = flattened(source)?;
        let this = match qualifier {
            Some(qualifier) => qualifier == location,
            None if number(name).is_some() && index < at => return None,
            None => true,
        };
        if this && number(name).is_some() && !names.iter().any(|n| n == name) {
            names.push(name.to_string());
        }
    }
    Some(names)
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
            keys: Keys::Only(BTreeSet::new()),
            metadata: BTreeSet::new(),
        });
        Ok(self.found.len() - 1)
    }

    fn source(&mut self, factor: &mut TableFactor) -> SfResult<Source> {
        let at = std::ptr::from_ref(&*factor);
        let width = width(factor);
        let mut table = None;
        let mut is_renamed = false;
        let location = stands_for(factor);
        let is_subquery = location.is_some();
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
                        let cte = self.ctes.get(written.last()).cloned().flatten();
                        is_renamed = cte.as_ref().is_some_and(|cte| cte.renamed);
                        cte.map(|cte| cte.names)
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
                    let number = UNNAMED + self.unnamed;
                    *alias = Some(named(&format!("{HIDDEN}{number}")));
                }
                let columns = match location {
                    Some(name) => Columns::Staged(self.staged(name)?),
                    None => self
                        .listed_query(subquery)
                        .map_or(Columns::Unknown, Columns::Known),
                };
                (alias.clone(), columns)
            }
            // One without an alias isn't a source of its own (`factors`).
            TableFactor::NestedJoin { .. } => return Err(crate::dml_errors::merged_join()),
            TableFactor::TableFunction { alias, .. }
            | TableFactor::Function { alias, .. }
            | TableFactor::UNNEST { alias, .. } => {
                // Nothing else makes these names canonical.
                let alias = alias.as_ref().map(|a| named(&canon(&a.name)));
                (alias, Columns::Unknown)
            }
            _ => {
                return Err(SfError::not_supported(format!(
                    "'{factor}' in a query over staged files"
                )));
            }
        };
        if let Columns::Known(names) = &mut columns {
            // Those that snowmock adds to a MERGE's query come last, and are no
            // columns to the statement.
            names.retain(|name| !name.starts_with(OWN));
        }
        if let Some(alias) = alias.as_ref().filter(|a| !a.columns.is_empty()) {
            if matches!(columns, Columns::Staged(_)) {
                return Err(SfError::not_supported(
                    "names for the columns of a staged location",
                ));
            }
            let count = match &columns {
                Columns::Known(names) => Some(names.len()),
                _ => width,
            };
            columns = renamed(alias, count).map_or(Columns::Unknown, Columns::Known);
            // A view's names and those of `VALUES` are snowmock's, with no place in
            // the statement: they hide nothing.
            is_renamed |= alias.columns.iter().any(|c| c.name.span != Span::empty());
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
            renamed: is_renamed,
            stands_for: is_subquery,
        })
    }

    /// The names of the columns of a subquery, those that a `*` shows included,
    /// or `None` when they can't be told.
    fn listed_query(&self, query: &Query) -> Option<Vec<String>> {
        if query.with.is_some() {
            // The names of its CTEs aren't known here.
            return known_columns(&query.body);
        }
        self.listed(&query.body)
    }

    fn listed(&self, body: &SetExpr) -> Option<Vec<String>> {
        let select = match body {
            SetExpr::Select(select) => select,
            SetExpr::SetOperation {
                left,
                right,
                set_quantifier,
                ..
            } => return names_of_both(*set_quantifier, self.listed(left)?, || self.listed(right)),
            SetExpr::Query(query) => return self.listed_query(query),
            SetExpr::Values(values) => {
                let width = values.rows.first()?.content.len();
                return Some((1..=width).map(|n| format!("COLUMN{n}")).collect());
            }
            _ => return None,
        };
        let mut names = Vec::new();
        for item in &select.projection {
            let (found, options) = match item {
                SelectItem::ExprWithAlias { alias, .. } => {
                    names.push(alias.value.clone());
                    continue;
                }
                SelectItem::UnnamedExpr(expr) => {
                    names.push(column_ref(expr)?.value.clone());
                    continue;
                }
                SelectItem::Wildcard(options) => (self.shown(select, None)?, options),
                SelectItem::QualifiedWildcard(
                    SelectItemQualifiedWildcardKind::ObjectName(name),
                    options,
                ) => (self.shown(select, parts(name).last())?, options),
                _ => return None,
            };
            names.extend(without_excluded(found, options)?);
        }
        Some(names)
    }

    /// The columns that `*`, or `t.*` for a `table`, shows in a `SELECT`.
    fn shown(&self, select: &Select, table: Option<&String>) -> Option<Vec<String>> {
        let mut merged = Merged::default();
        let mut sources = Vec::new();
        for tables in &select.from {
            merged.read(tables);
            sources.extend(relations(tables));
        }
        // The keys of these joins are shown once, and before the others.
        if merged.natural || merged.using {
            return match (table, select.from.as_slice()) {
                (None, [tables]) => self.shown_joined(tables),
                _ => None,
            };
        }
        // Beside a `LATERAL` source it can show a field of a location (see
        // `wildcards`): which is told only where there is one location.
        let lateral = |s: &&TableFactor| matches!(s, TableFactor::Derived { lateral: true, .. });
        let fields = if sources.iter().any(|s| is_location(s)) && sources.iter().any(lateral) {
            Some(shown_fields(&sources)?)
        } else {
            None
        };
        let names_of = |source: &TableFactor| match &fields {
            Some(fields) if is_location(source) => Some(fields.clone()),
            _ => self.names_of(source),
        };
        let Some(table) = table else {
            let names = sources.into_iter().map(names_of);
            return Some(names.collect::<Option<Vec<_>>>()?.concat());
        };
        let mut named = sources.into_iter().filter(|source| {
            let (TableFactor::Table { alias, .. } | TableFactor::Derived { alias, .. }) = source
            else {
                return false;
            };
            match (alias, source) {
                (Some(alias), _) => alias.name.value == *table,
                (None, TableFactor::Table { name, .. }) => parts(name).last() == Some(table),
                _ => false,
            }
        });
        match (named.next(), named.next()) {
            (Some(source), None) => names_of(source),
            _ => None,
        }
    }

    /// What `*` shows over one join that merges its keys, where the sources and
    /// the join are as [`joined`] takes them. Over a chain of joins Snowflake
    /// leaves out a repeated name of a later side (recorded 2027-01-01), which
    /// isn't counted here.
    fn shown_joined(&self, tables: &TableWithJoins) -> Option<Vec<String>> {
        if tables.joins.len() != 1 {
            return None;
        }
        let sources = relations(tables).into_iter().map(|factor| {
            // The columns of a staged location aren't listed.
            if is_location(factor) {
                return None;
            }
            let (TableFactor::Table { alias, .. } | TableFactor::Derived { alias, .. }) = factor
            else {
                return None;
            };
            let name = alias
                .as_ref()
                .map(|a| a.name.clone())
                .or_else(|| match factor {
                    TableFactor::Table { name, .. } => name.0.last()?.as_ident().cloned(),
                    _ => None,
                });
            Some(Source {
                factor: std::ptr::from_ref(factor),
                name,
                table: None,
                columns: Columns::Known(self.names_of(factor)?),
                renamed: false,
                stands_for: false,
            })
        });
        let shown = joined(tables, &sources.collect::<Option<Vec<_>>>()?)?;
        let shown = shown.into_iter().filter(|column| !column.hidden);
        Some(shown.map(|column| column.name).collect())
    }

    /// The names of all columns of one source, in their order; `None` for every
    /// source that isn't known completely.
    fn names_of(&self, factor: &TableFactor) -> Option<Vec<String>> {
        let (TableFactor::Table { alias, .. } | TableFactor::Derived { alias, .. }) = factor else {
            return None;
        };
        let names = match factor {
            TableFactor::Table { name, args, .. } => {
                let written = ObjName(parts(name));
                if is_staged(&written) {
                    Some(Vec::new())
                } else if args.is_some() {
                    None
                } else if self.sql.is_cte(name) {
                    let cte = self.ctes.get(written.last()).cloned().flatten();
                    cte.map(|cte| cte.names)
                } else {
                    (self.columns)(&(self.resolve)(&written).0)
                }
            }
            TableFactor::Derived { subquery, .. } => self.listed_query(subquery),
            _ => None,
        };
        match alias.as_ref().filter(|a| !a.columns.is_empty()) {
            Some(alias) => renamed(alias, names.map(|n| n.len()).or(width(factor))),
            None => names,
        }
    }

    /// Whether a source further out than the frame `at` has, or may have, the
    /// column `name`, for a name that is qualified with `qualifier`.
    fn is_further_out(&self, at: usize, qualifier: Option<&Ident>, name: &str) -> bool {
        self.frames[..at].iter().any(|frame| {
            let mut sources = frame.visible().iter();
            sources.any(|s| qualifier.is_none_or(|q| s.is(&q.value)) && s.has(name) != Has::No)
        })
    }

    /// The refusal of the column `written` of a `source` in the frame `at` when a
    /// source further in has its name: the engine would read that one.
    fn check_reachable(&self, at: usize, source: &Source, written: &str) -> SfResult<()> {
        let Some(name) = &source.name else {
            return Ok(());
        };
        let mut inner = self.frames[at + 1..].iter();
        if inner.any(|f| f.visible().iter().any(|s| s.is(&name.value))) {
            return Err(SfError::not_supported(format!(
                "'{written}' of an outer source whose name '{}' an inner one has too",
                name.value
            )));
        }
        Ok(())
    }

    fn select(&mut self, select: &mut Select) -> SfResult<()> {
        let mut sources = Vec::new();
        let mut all = Vec::new();
        let mut merged = Merged::default();
        for tables in &mut select.from {
            merged.read(tables);
            factors(tables, &mut all);
        }
        let mut inputs = Vec::new();
        for factor in all {
            sources.push(self.source(factor)?);
            let input = flattened(factor).map(|(q, n)| (q.map(str::to_string), n.to_string()));
            inputs.push(input);
        }
        if sources.iter().any(Source::is_location) {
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
            // The visitor doesn't get to see these names (recorded).
            if let Some(field) = merged.field {
                return Err(SfError::new(
                    "002004",
                    "42601",
                    format!("SQL compilation error:\nInvalid identifier {field}"),
                ));
            }
            if merged.natural {
                return Err(SfError::not_supported(
                    "NATURAL JOIN with a staged location",
                ));
            }
            wildcards(select, &sources, &inputs, merged.using)?;
        }
        let merged = merged.using || merged.natural;
        let shown = match select.from.as_slice() {
            [tables] if merged => joined(tables, &sources),
            _ => None,
        };
        let taken = taken_names(select);
        let shown = shown.map(|mut shown| {
            for column in &mut shown {
                column.taken = taken.contains(&column.name);
            }
            shown
        });
        self.frames.push(Frame {
            sources,
            limits: Vec::new(),
            results: None,
            closed: false,
            merged,
            shown,
        });
        self.check_items(select)
    }

    /// The error for an item of a select list that is a column which no source
    /// can have, because all are staged files. Elsewhere such a name can be
    /// another thing than a column (`DATEADD(day, …)`); the engine knows.
    fn check_items(&self, select: &Select) -> SfResult<()> {
        let only_staged = |f: &Frame| f.visible().iter().all(Source::is_location);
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
    /// `key` is the one that is read of its value, if nothing else is.
    fn column(
        &mut self,
        qualifier: Option<&Ident>,
        name: &Ident,
        key: Option<String>,
    ) -> SfResult<Option<Vec<Ident>>> {
        let field = number(&name.value);
        let written = || match qualifier {
            Some(q) => format!("{}.{}", q.value, name.value),
            None => name.value.clone(),
        };
        let start = qualifier.unwrap_or(name).span;
        // Any other name is left to the engine.
        let special = field.is_some() || METADATA.contains(&name.value.as_str());
        let mut any = false;
        let mut lacking = false;
        let innermost = self.frames.len().saturating_sub(1);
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
            // The places are those of the columns that `*` shows (recorded
            // 2026-12-26).
            if let Some(n) = field.filter(|_| frame.merged && qualifier.is_none()) {
                match of_join(frame, at == innermost, name, n)? {
                    Some(ids) => return Ok(Some(ids)),
                    None => continue,
                }
            }
            let source = if let Some(q) = qualifier {
                let Some(source) = sources.iter().find(|s| s.is(&q.value)) else {
                    continue;
                };
                match source.has(&name.value) {
                    Has::Yes => source,
                    Has::No if source.has_own(&name.value) => return Ok(None),
                    // A source further out of the same name may have it (recorded
                    // 2026-12-26).
                    Has::No if special => {
                        lacking = true;
                        continue;
                    }
                    Has::No if source.staged().is_some() => {
                        return Err(invalid_identifier(&written(), start));
                    }
                    Has::Maybe
                        if field.is_some()
                            || special && self.is_further_out(at, qualifier, &name.value) =>
                    {
                        return Err(unlisted(&written()));
                    }
                    _ => return Ok(None),
                }
            } else {
                let having = |has| {
                    sources
                        .iter()
                        .filter(move |s| s.has_bare(&name.value) == has)
                };
                match (having(Has::Yes).count(), having(Has::Maybe).count()) {
                    (0, 0) => continue,
                    // It may be the n-th column of this source, and the engine would
                    // take any other name from a source further out.
                    (0, _)
                        if field.is_some()
                            || special && self.is_further_out(at, None, &name.value) =>
                    {
                        return Err(unlisted(&name.value));
                    }
                    // The engine finds the name, or fails.
                    (0, 1) => return Ok(None),
                    (1, 0) => having(Has::Yes)
                        .next()
                        .ok_or_else(|| SfError::internal("a source of a column"))?,
                    (_, 0) => return Err(ambiguous(&name.value)),
                    _ => {
                        return Err(unlisted(&name.value));
                    }
                }
            };
            self.check_reachable(at, source, &written())?;
            let (column, by_place) = match &source.columns {
                Columns::Staged(_) if field.is_some_and(|n| n > MAX_FIELD) => {
                    return Err(no_such_field(field, &name.value, &written(), start));
                }
                Columns::Staged(index) => {
                    let read = &mut self.found[*index];
                    if let Some(n) = field {
                        read.fields.insert(n);
                        read.keys.add(key);
                    }
                    read.metadata
                        .extend(METADATA.iter().filter(|m| **m == name.value));
                    // `$01` is `$1`, unless a source has a column of that name.
                    let written = field.map_or_else(|| name.value.clone(), |n| format!("${n}"));
                    (written, false)
                }
                Columns::Known(names) => match field.and_then(|n| nth_of(names, n, &name.value)) {
                    Some(nth) => nth,
                    None => return Ok(None),
                },
                Columns::Unknown => return Ok(None),
            };
            return Ok(Some(read_by(source, name.span, column, by_place)));
        }
        // The `ORDER BY` of a set operation has no sources.
        if lacking || any && field.is_some() {
            return Err(invalid_identifier(&written(), start));
        }
        Ok(None)
    }

    /// Leaves staged files out of what the `*` in `OBJECT_CONSTRUCT(*)` stands
    /// for: it shows nothing of a location (recorded 2026-12-26).
    fn star(&self, function: &mut Function) -> SfResult<()> {
        let with_options = star::of_all(function).is_some() && star::of_object(function).is_none();
        if with_options
            && self
                .frames
                .last()
                .is_some_and(|frame| frame.visible().iter().any(|s| s.staged().is_some()))
        {
            return Err(SfError::not_supported(
                "OBJECT_CONSTRUCT(* …) with options over a staged location",
            ));
        }
        let table = match star::of_object(function) {
            None => return Ok(()),
            Some(star::Star::All) => None,
            Some(star::Star::Of(name)) => parts(name).pop(),
        };
        let Some(frame) = self.frames.last() else {
            return Ok(());
        };
        let sources = frame.visible();
        if let Some(table) = table {
            if sources.iter().any(|s| s.is(&table) && s.staged().is_some()) {
                star::set_star(function, None);
            }
            return Ok(());
        }
        let mut others = sources.iter().filter(|s| s.staged().is_none());
        match (others.next(), others.next()) {
            // No location, so nothing to leave out.
            _ if sources.iter().all(|s| s.staged().is_none()) => {}
            (None, _) => star::set_star(function, None),
            (Some(only), None) => {
                let name = only.name.clone().ok_or_else(|| {
                    SfError::not_supported(
                        "OBJECT_CONSTRUCT(*) over a staged location and a source without a name",
                    )
                })?;
                star::set_star(function, Some(ObjectName::from(vec![name])));
            }
            _ => {
                return Err(SfError::not_supported(
                    "OBJECT_CONSTRUCT(*) over a staged location and several other sources",
                ));
            }
        }
        Ok(())
    }

    fn expr(&mut self, expr: &mut Expr) -> SfResult<()> {
        if let Expr::Function(function) = expr {
            self.star(function)?;
        }
        if let Some((value, key)) = step(expr) {
            self.path = Some((std::ptr::from_ref(value), key.to_string()));
            return Ok(());
        }
        let at = std::ptr::from_ref(&*expr);
        let path = self
            .path
            .take()
            .filter(|(value, _)| std::ptr::eq(*value, at));
        let key = path.map(|(_, key)| key);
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
        let found = match self.column(qualifier, name, key) {
            Err(e) if self.lenient && e.code != AMBIGUOUS => return Ok(()),
            found => found?,
        };
        if let Some(mut ids) = found {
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
            let renamed = !cte.alias.columns.is_empty();
            let names = if renamed {
                let names = cte.alias.columns.iter().map(|c| c.name.value.clone());
                // As many as the query has, or the statement fails (001087).
                Some(names.collect())
            } else {
                known_columns(&cte.query.body)
            };
            names.map(|names| Listed { names, renamed })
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
        // The columns of a CTE that a `*` in it shows; its own CTEs are known here.
        let listed = self.listed(&query.body);
        if let Some(cte) = self.ctes.leave(query)
            && cte.alias.columns.is_empty()
            && cte.known.is_none()
        {
            cte.known = listed.map(|names| Listed {
                names,
                renamed: false,
            });
        }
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
                merged: false,
                shown: None,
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
            let lenient = self.lenient;
            if let Some(frame) = self.frames.last_mut() {
                let names = select.projection.iter().filter_map(|item| match item {
                    SelectItem::ExprWithAlias { alias, .. } => Some(alias.value.clone()),
                    SelectItem::UnnamedExpr(expr) => column_ref(expr).map(|id| id.value.clone()),
                    _ => None,
                });
                let mut names: Vec<String> = names.collect();
                // A column that a `*` brings in is one of the result too: `ORDER BY "$1"`
                // reads it, where several sources would be ambiguous (recorded
                // 2026-12-31). An unquoted `$n` is left as it was.
                if lenient {
                    names.extend(starred(select, &frame.sources));
                }
                frame.results = Some(names);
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
    /// Whether the query reads staged files, or names a column by its place,
    /// which [`with_staged`](Self::with_staged) has to find.
    #[must_use]
    pub fn reads_staged(&self) -> bool {
        reads(&self.query) || self.places || self.quoted_places
    }

    /// The query with each `$n` of its own made the column that it names, before
    /// the body of a function is put around an argument that has one, where it
    /// would name a column of the body's tables (#1476). `None` where no call has
    /// such an argument, for a query that reads staged files, and where not every
    /// place can be told yet, as with a source whose columns come with the
    /// bodies: the query is left as it is then.
    ///
    /// # Errors
    /// Those of [`Self::with_staged`] for a place that names no column or several.
    pub fn with_argument_places(
        &self,
        resolve: &dyn Fn(&ObjName) -> ObjName,
        columns: &ColumnsOf<'_>,
    ) -> SfResult<Option<Self>> {
        if !(self.places || self.quoted_places)
            || reads(&self.query)
            || !self.function_calls().iter().any(FunctionCall::has_places)
        {
            return Ok(None);
        }
        let mut query = match self.with_staged(resolve, columns) {
            Ok((query, _)) => query,
            Err(e) if e.code.starts_with("SNOWMOCK") => return Ok(None),
            Err(e) => return Err(e),
        };
        if has_places(&query.query) || has_quoted_places(&query.query) {
            return Ok(None);
        }
        query.places = false;
        query.quoted_places = false;
        Ok(Some(query))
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
            path: None,
            found: Vec::new(),
            lenient: !self.places && !reads(&self.query),
        };
        let lenient = resolver.lenient;
        if let ControlFlow::Break(e) = VisitMut::visit(&mut *out.query, &mut resolver) {
            // What the resolver can't read, such as a `PIVOT`, runs as it did.
            if lenient && e.code != AMBIGUOUS {
                return Ok((self.clone(), Vec::new()));
            }
            return Err(e);
        }
        let found = resolver.found;
        with_fields(&mut out.query, &found);
        Ok((out, found))
    }
}
