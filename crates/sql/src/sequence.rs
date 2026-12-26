//! `<sequence>.NEXTVAL` in queries and column defaults.
//!
//! In Snowflake a sequence is read with an expression that looks like a
//! column of a table: `seq.NEXTVAL`, `schema.seq.NEXTVAL` or
//! `db.schema.seq.NEXTVAL`. Every occurrence gives every row a value of its
//! own. The parser can't tell such a reference from a column named `NEXTVAL`,
//! so this module only finds the candidates ([`candidates`]) and, once the
//! caller has looked the names up in the catalog, replaces the ones that are
//! sequences by a call of the engine function [`NEXTVAL_FUNCTION`] with the
//! sequence's full name ([`replace`]). A candidate that is no sequence stays
//! the column reference it was written as.

use std::ops::ControlFlow;

use sqlparser::ast::{
    ExcludeSelectItem, Expr, Ident, IdentWithAlias, ObjectName, Query, RenameSelectItem, Select,
    SelectItem, SelectItemQualifiedWildcardKind, SetExpr, SetQuantifier, TableAlias, TableFactor,
    TableWithJoins, Visit, VisitMut, Visitor, WildcardAdditionalOptions,
};

use snowmock_catalog::show::like_matches;

use crate::default_value::EngineExpr;
use crate::names::ObjName;
use crate::query::call;

/// The engine function that hands out a sequence's values. Its arguments are
/// the sequence's database, schema and name as string literals.
pub const NEXTVAL_FUNCTION: &str = "snowmock_nextval";

/// The pseudo-column that reads a sequence.
const NEXTVAL: &str = "NEXTVAL";

/// A sequence's database, schema and name, canonical.
pub type SequenceName = [String; 3];

/// The name before `.NEXTVAL`, if `expr` has that form.
fn sequence_of(expr: &Expr) -> Option<ObjName> {
    let Expr::CompoundIdentifier(parts) = expr else {
        return None;
    };
    let (last, name) = parts.split_last()?;
    // A quoted name is the pseudo-column only as `"NEXTVAL"`.
    let reads = |id: &Ident| match id.quote_style {
        None => id.value.eq_ignore_ascii_case(NEXTVAL),
        Some(_) => id.value == NEXTVAL,
    };
    (reads(last) && (1..=3).contains(&name.len())).then(|| {
        ObjName(
            name.iter()
                .map(|id| {
                    let mut id = id.clone();
                    crate::query::canon_ident(&mut id);
                    id.value
                })
                .collect(),
        )
    })
}

/// The names that `node` reads `.NEXTVAL` of, without duplicates. Each is a
/// sequence or the table (or alias) of a column named `NEXTVAL`.
pub(crate) fn candidates<T: VisitMut + Clone>(node: &T) -> Vec<ObjName> {
    let mut names = Vec::new();
    // The visitor for expressions takes its tree mutably.
    let mut tree = node.clone();
    let _ = sqlparser::ast::visit_expressions_mut(&mut tree, |e| {
        if let Some(name) = sequence_of(e)
            && !names.contains(&name)
        {
            names.push(name);
        }
        ControlFlow::<()>::Continue(())
    });
    names
}

/// Replaces each `<name>.NEXTVAL` in `node` for which `resolve` gives a
/// sequence by a call of [`NEXTVAL_FUNCTION`].
pub(crate) fn replace<T: VisitMut>(
    node: &mut T,
    resolve: &dyn Fn(&ObjName) -> Option<SequenceName>,
) {
    let _ = sqlparser::ast::visit_expressions_mut(node, |e| {
        if let Some(sequence) = sequence_of(e).and_then(|name| resolve(&name)) {
            let args = sequence
                .into_iter()
                .map(|part| Expr::value(crate::query::string_literal(part)))
                .collect();
            *e = call(NEXTVAL_FUNCTION, args);
        }
        ControlFlow::<()>::Continue(())
    });
}

/// Writes each `<name>.NEXTVAL` in `node` for which `short` gives another name
/// with that one.
pub(crate) fn shorten<T: VisitMut>(node: &mut T, short: &dyn Fn(&ObjName) -> Option<String>) {
    let _ = sqlparser::ast::visit_expressions_mut(node, |e| {
        if let Some(short) = sequence_of(e).and_then(|name| short(&name)) {
            let column = Ident::with_quote('"', NEXTVAL);
            *e = Expr::CompoundIdentifier(vec![Ident::with_quote('"', short), column]);
        }
        ControlFlow::<()>::Continue(())
    });
}

/// The engine's SQL for a call of [`NEXTVAL_FUNCTION`] with `names`: a
/// sequence's three, or a table's three and a column's for the sequence of an
/// `AUTOINCREMENT` / `IDENTITY` column. The names are written as literals
/// that the engine reads back unchanged, whatever characters they have.
#[must_use]
pub fn nextval_call(names: &[&str]) -> EngineExpr {
    let args = names
        .iter()
        .map(|name| Expr::value(crate::query::string_literal((*name).to_string())))
        .collect();
    EngineExpr(call(NEXTVAL_FUNCTION, args))
}

/// The name of the sequence that a column DEFAULT reads, when the DEFAULT is
/// `<name>.NEXTVAL` and nothing else.
///
/// # Errors
/// `001003` when the text is not an expression.
pub fn default_reference(text: &str) -> snowmock_core::SfResult<Option<ObjName>> {
    let expr = crate::limits::parse_expr(text)?;
    let mut inner = &expr;
    while let Expr::Nested(e) = inner {
        inner = e;
    }
    Ok(sequence_of(inner))
}

/// A relation in a FROM clause, as far as `<name>.NEXTVAL` needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Relation {
    /// The table's name as written, when it is a table.
    pub table: Option<ObjName>,
    /// The name its columns are reached by: the alias, or a CTE's name.
    pub alias: Option<String>,
    /// Whether it has a column `NEXTVAL`, or can have one.
    pub has_nextval: bool,
}

/// The CTEs that can be read at a place in the query, the innermost last, and
/// whether each has a column `NEXTVAL`.
type Ctes = Vec<(String, bool)>;

/// `has`, or whether `alias` names the column, if it names columns.
fn renamed(has: bool, alias: Option<&TableAlias>) -> bool {
    match alias {
        Some(alias) if !alias.columns.is_empty() => {
            alias.columns.iter().any(|c| canonical(&c.name) == NEXTVAL)
        }
        _ => has,
    }
}

/// The table functions that are known to have no column `NEXTVAL`. Another
/// one, such as `RESULT_SCAN`, can have it.
const WITHOUT_NEXTVAL: &[&str] = &[
    "GENERATOR",
    "FLATTEN",
    "SPLIT_TO_TABLE",
    "STRTOK_SPLIT_TO_TABLE",
];

/// The canonical text of an identifier.
fn canonical(id: &Ident) -> String {
    let mut id = id.clone();
    crate::query::canon_ident(&mut id);
    id.value
}

pub(crate) fn table_name(name: &ObjectName) -> ObjName {
    ObjName(
        name.0
            .iter()
            .filter_map(|part| part.as_ident().map(canonical))
            .collect(),
    )
}

/// Whether the result of a table function can have the column.
fn function(name: &ObjectName) -> bool {
    !name
        .0
        .last()
        .and_then(|part| part.as_ident())
        .is_some_and(|id| WITHOUT_NEXTVAL.contains(&id.value.to_ascii_uppercase().as_str()))
}

/// Finds the relations of a query and whether they have a column `NEXTVAL`.
struct Finder<'a> {
    /// Whether the table of this name has the column.
    table: &'a dyn Fn(&ObjName) -> bool,
    ctes: Ctes,
    /// The queries around the place that is visited.
    open: Vec<Open>,
    found: Vec<Relation>,
}

/// A query whose parts are being visited.
struct Open {
    /// How many CTEs could be read outside it.
    outside: usize,
    /// Its CTEs that are not visited yet, the first one last.
    ctes: Vec<TableAlias>,
}

impl Finder<'_> {
    /// Whether the result of `query` has the column.
    fn query(&mut self, query: &Query) -> bool {
        let outside = self.ctes.len();
        for cte in query.with.iter().flat_map(|with| &with.cte_tables) {
            // Each can read the ones before it.
            let has = renamed(self.query(&cte.query), Some(&cte.alias));
            self.ctes.push((canonical(&cte.alias.name), has));
        }
        let has = self.body(&query.body);
        self.ctes.truncate(outside);
        has
    }

    fn body(&mut self, body: &SetExpr) -> bool {
        let mut parts = vec![body];
        while let Some(part) = parts.pop() {
            let has = match part {
                SetExpr::Select(select) => self.select(select),
                SetExpr::Query(inner) => self.query(inner),
                SetExpr::SetOperation {
                    left,
                    right,
                    set_quantifier,
                    ..
                } => {
                    parts.push(left);
                    // The names are the first query's, or both's `BY NAME`
                    // (recorded 2026-12-25).
                    if matches!(
                        set_quantifier,
                        SetQuantifier::ByName
                            | SetQuantifier::AllByName
                            | SetQuantifier::DistinctByName
                    ) {
                        parts.push(right);
                    }
                    false
                }
                // Its columns are COLUMN1, COLUMN2, ...
                SetExpr::Values(_) => false,
                _ => true,
            };
            if has {
                return true;
            }
        }
        false
    }

    fn select(&mut self, select: &Select) -> bool {
        // Only a `*` needs them.
        let mut from: Option<Vec<Relation>> = None;
        for item in &select.projection {
            let (of, options) = match item {
                SelectItem::ExprWithAlias { alias, .. } if canonical(alias) == NEXTVAL => {
                    return true;
                }
                SelectItem::UnnamedExpr(Expr::Identifier(id)) if canonical(id) == NEXTVAL => {
                    return true;
                }
                SelectItem::UnnamedExpr(Expr::CompoundIdentifier(parts))
                    if parts.last().is_some_and(|id| canonical(id) == NEXTVAL) =>
                {
                    return true;
                }
                SelectItem::Wildcard(options) => (None, options),
                SelectItem::QualifiedWildcard(
                    SelectItemQualifiedWildcardKind::ObjectName(name),
                    options,
                ) => (Some(table_name(name)), options),
                SelectItem::QualifiedWildcard(..) => return true,
                _ => continue,
            };
            let from = from.get_or_insert_with(|| {
                let mut from = Vec::new();
                for tables in &select.from {
                    self.joined(tables, &mut from);
                }
                from
            });
            if wildcard(from, of.as_ref(), options) {
                return true;
            }
        }
        false
    }

    /// Adds the relations of `tables` to `out`.
    fn joined(&mut self, tables: &TableWithJoins, out: &mut Vec<Relation>) {
        let joins = tables.joins.iter().map(|j| &j.relation);
        for factor in std::iter::once(&tables.relation).chain(joins) {
            match factor {
                TableFactor::NestedJoin {
                    table_with_joins, ..
                } => self.joined(table_with_joins, out),
                _ => out.push(self.relation(factor)),
            }
        }
    }

    /// The relation that `factor` is.
    fn relation(&mut self, factor: &TableFactor) -> Relation {
        let mut table = None;
        let mut own = None;
        let (has, alias) = match factor {
            TableFactor::Table {
                name,
                alias,
                args: None,
                ..
            } => {
                let name = table_name(name);
                let cte = match name.0.as_slice() {
                    [one] => self.ctes.iter().rev().find(|(cte, _)| cte == one),
                    _ => None,
                };
                let has = if let Some((cte, has)) = cte {
                    own = Some(cte.clone());
                    *has
                } else {
                    let has = (self.table)(&name);
                    table = Some(name);
                    has
                };
                (has, alias.as_ref())
            }
            TableFactor::Table { name, alias, .. } | TableFactor::Function { name, alias, .. } => {
                (function(name), alias.as_ref())
            }
            TableFactor::TableFunction { expr, alias } => {
                let has = match expr {
                    Expr::Function(f) => function(&f.name),
                    _ => true,
                };
                (has, alias.as_ref())
            }
            TableFactor::Derived {
                subquery, alias, ..
            } => (self.query(subquery), alias.as_ref()),
            TableFactor::Pivot { alias, .. }
            | TableFactor::Unpivot { alias, .. }
            | TableFactor::MatchRecognize { alias, .. } => (true, alias.as_ref()),
            _ => (true, None),
        };
        Relation {
            table,
            alias: alias.map(|alias| canonical(&alias.name)).or(own),
            has_nextval: renamed(has, alias),
        }
    }
}

/// Whether `*`, or `<of>.*`, takes the column from the relations `from`.
fn wildcard(from: &[Relation], of: Option<&ObjName>, options: &WildcardAdditionalOptions) -> bool {
    let renames: &[IdentWithAlias] = match &options.opt_rename {
        Some(RenameSelectItem::Single(one)) => std::slice::from_ref(one),
        Some(RenameSelectItem::Multiple(all)) => all,
        None => &[],
    };
    if renames.iter().any(|r| canonical(&r.alias) == NEXTVAL) {
        return true;
    }
    let excluded: &[ObjectName] = match &options.opt_exclude {
        Some(ExcludeSelectItem::Single(one)) => std::slice::from_ref(one),
        Some(ExcludeSelectItem::Multiple(all)) => all,
        None => &[],
    };
    let left_out = options
        .opt_ilike
        .as_ref()
        .is_some_and(|ilike| !like_matches(&ilike.pattern.to_uppercase(), NEXTVAL));
    let is_it = |name: &ObjectName| table_name(name).0.last().is_some_and(|n| n == NEXTVAL);
    if left_out
        || renames.iter().any(|r| canonical(&r.ident) == NEXTVAL)
        || excluded.iter().any(is_it)
    {
        return false;
    }
    let Some(of) = of else {
        return from.iter().any(|relation| relation.has_nextval);
    };
    let mut named = from
        .iter()
        .filter(|relation| {
            let table = || relation.table.as_ref()?.0.last();
            relation.alias.as_ref().or_else(table) == of.0.last()
        })
        .peekable();
    // `<of>` can be a relation of an outer query.
    named.peek().is_none() || named.any(|relation| relation.has_nextval)
}

impl Visitor for Finder<'_> {
    type Break = ();

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        let outside = self.ctes.len();
        // A query's CTEs are visited first, in their order. A recursive one
        // can read itself.
        if let Some(alias) = self.open.last().and_then(|open| open.ctes.last())
            && matches!(*query.body, SetExpr::SetOperation { .. })
        {
            let alias = alias.clone();
            let has = renamed(self.query(query), Some(&alias));
            self.ctes.push((canonical(&alias.name), has));
        }
        let ctes = query.with.iter().flat_map(|with| &with.cte_tables);
        self.open.push(Open {
            outside,
            ctes: ctes.rev().map(|cte| cte.alias.clone()).collect(),
        });
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        if let Some(open) = self.open.pop() {
            self.ctes.truncate(open.outside);
        }
        // The CTEs after this one, and the query itself, can read it.
        if let Some(alias) = self.open.last_mut().and_then(|open| open.ctes.pop()) {
            let has = renamed(self.query(query), Some(&alias));
            self.ctes.push((canonical(&alias.name), has));
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
        // The relations in the brackets are visited too.
        if !matches!(factor, TableFactor::NestedJoin { .. }) {
            let relation = self.relation(factor);
            self.found.push(relation);
        }
        ControlFlow::Continue(())
    }
}

/// The relations of every FROM clause in `query`. `table` tells whether the
/// table of a name has a column `NEXTVAL`.
pub(crate) fn relations(query: &Query, table: &dyn Fn(&ObjName) -> bool) -> Vec<Relation> {
    let mut finder = Finder {
        table,
        ctes: Vec::new(),
        open: Vec::new(),
        found: Vec::new(),
    };
    let _ = query.visit(&mut finder);
    finder.found
}

/// The names that the expression `text` (a column DEFAULT) reads `.NEXTVAL`
/// of.
///
/// # Errors
/// `001003` when the text is not an expression.
pub fn expr_sequences(text: &str) -> snowmock_core::SfResult<Vec<ObjName>> {
    Ok(candidates(&crate::limits::parse_expr(text)?))
}

/// [`crate::engine_expr`] for an expression that reads sequences: each
/// `<name>.NEXTVAL` for which `resolve` gives a sequence becomes a call of
/// [`NEXTVAL_FUNCTION`].
///
/// # Errors
/// `001003` when the text is not an expression.
pub fn engine_expr_with_sequences(
    text: &str,
    resolve: &dyn Fn(&ObjName) -> Option<SequenceName>,
) -> snowmock_core::SfResult<EngineExpr> {
    let mut expr = crate::limits::parse_expr(text)?;
    replace(&mut expr, resolve);
    Ok(crate::query::engine_expr_of(expr))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::fmt::Write as _;

    use super::*;

    fn in_db(name: &ObjName) -> Option<SequenceName> {
        (name.last() != "T").then(|| ["DB".to_string(), "S".to_string(), name.last().to_string()])
    }

    #[test]
    fn a_cte_is_read_after_it_and_by_itself_when_it_is_recursive() {
        // The relations by their names, with `+` for the column. The tables
        // N and T have it.
        let found = |sql: &str| {
            let dialect = sqlparser::dialect::SnowflakeDialect {};
            let mut parsed = sqlparser::parser::Parser::parse_sql(&dialect, sql).unwrap();
            let Some(sqlparser::ast::Statement::Query(query)) = parsed.pop() else {
                panic!("{sql}")
            };
            relations(&query, &|table| matches!(table.last(), "N" | "T"))
                .iter()
                .map(|r| {
                    let table = r.table.as_ref().map(|t| t.last().to_string());
                    let name = r.alias.clone().or(table).unwrap_or_default();
                    format!("{name}{}", if r.has_nextval { "+" } else { "-" })
                })
                .collect::<Vec<_>>()
                .join(" ")
        };
        for (sql, relations) in [
            // The table T, then the CTE.
            (
                "with a as (select 1 b from t), t as (select 1 c) select 1 from a, t",
                "T+ A- T-",
            ),
            ("with t as (select 1 c from t) select 1 from t", "T+ T-"),
            (
                "with t as (select 1 c) select 1 from (with t as (select * from n) select 1 from t) x, t",
                "X- N+ T+ T-",
            ),
            (
                "with r as (select 1 nextval union all select 2 from r) select 1 from r",
                "R+ R+",
            ),
            (
                "with r(nextval) as (select 1 union all select 2 from r) select 1 from r",
                "R+ R+",
            ),
            (
                "select 1 from (select 1 a union all by name select * from n) x",
                "X+ N+",
            ),
            (
                "select 1 from (select 1 a union all select * from n) x",
                "X- N+",
            ),
            (
                "select 1 from (select * from (t cross join o)) x",
                "X+ T+ O-",
            ),
            ("select 1 from (select o.* from t, o) x", "X- T+ O-"),
        ] {
            assert_eq!(found(sql), relations, "{sql}");
        }
        // Many CTEs over a wide join: nothing is copied for each of them.
        let wide = "o, ".repeat(500);
        let many = (0..2000).fold(String::new(), |mut sql, i| {
            let _ = write!(sql, ", c{i} as (select * from b)");
            sql
        });
        let sql = format!("with b as (select * from {wide} n){many} select 1 from c1999");
        assert!(found(&sql).ends_with("B+ C1999+"));
    }

    #[test]
    fn a_default_reads_a_sequence() {
        let names = expr_sequences("seq1.nextval").unwrap();
        assert_eq!(names, vec![ObjName(vec!["SEQ1".into()])]);
        assert_eq!(
            engine_expr_with_sequences("seq1.nextval", &in_db)
                .unwrap()
                .sql(),
            "snowmock_nextval('DB', 'S', 'SEQ1')"
        );
        assert_eq!(
            engine_expr_with_sequences(r#"db2."my s"."Seq".NEXTVAL + 1"#, &in_db)
                .unwrap()
                .sql(),
            "snowmock_nextval('DB', 'S', 'Seq') + 1"
        );
        // No sequence: the column it was.
        assert_eq!(
            engine_expr_with_sequences("t.nextval", &in_db)
                .unwrap()
                .sql(),
            r#""T"."NEXTVAL""#
        );
        assert_eq!(expr_sequences("1 + 2").unwrap().len(), 0);
        assert_eq!(
            nextval_call(&["DB", "S", "it's", r"a\b"]).sql(),
            r"snowmock_nextval('DB', 'S', 'it''s', $$a\b$$)"
        );
        assert_eq!(expr_sequences(r#"seq1."nextval""#).unwrap().len(), 0);
        assert_eq!(expr_sequences(r#"seq1."NEXTVAL""#).unwrap().len(), 1);
        assert_eq!(expr_sequences("nextval").unwrap().len(), 0);
        assert_eq!(expr_sequences("a.b.c.d.nextval").unwrap().len(), 0);
    }
}
