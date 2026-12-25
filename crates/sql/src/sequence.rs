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
    ExcludeSelectItem, Expr, Ident, IdentWithAlias, ObjectName, Query, RenameSelectItem,
    SelectItem, SelectItemQualifiedWildcardKind, SetExpr, TableAlias, TableFactor, TableWithJoins,
    Visit, VisitMut, Visitor, WildcardAdditionalOptions,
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
    /// Whether it has a column `NEXTVAL`.
    pub nextval: HasNextval,
}

/// Whether a relation has a column `NEXTVAL`: as far as the statement tells,
/// or if one of the tables that a `*` takes its columns from has.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HasNextval {
    /// The statement gives it the column, or doesn't tell.
    pub known: bool,
    /// It has the column if one of these tables has.
    pub tables: Vec<ObjName>,
}

impl HasNextval {
    fn known(known: bool) -> Self {
        Self {
            known,
            tables: Vec::new(),
        }
    }

    fn add(&mut self, other: Self) {
        self.known |= other.known;
        for table in other.tables {
            if !self.tables.contains(&table) {
                self.tables.push(table);
            }
        }
    }

    /// The same with the column names of `alias`, if it has any.
    fn renamed(self, alias: Option<&TableAlias>) -> Self {
        match alias {
            Some(alias) if !alias.columns.is_empty() => {
                Self::known(alias.columns.iter().any(|c| canonical(&c.name) == NEXTVAL))
            }
            _ => self,
        }
    }
}

/// The CTEs that can be read at a place in the query, the innermost last.
type Ctes = Vec<(String, HasNextval)>;

/// The table functions that are known to have no column `NEXTVAL`. Another
/// one, such as `RESULT_SCAN`, can have it.
const WITHOUT_NEXTVAL: &[&str] = &["GENERATOR", "FLATTEN", "SPLIT_TO_TABLE"];

/// The canonical text of an identifier.
fn canonical(id: &Ident) -> String {
    let mut id = id.clone();
    crate::query::canon_ident(&mut id);
    id.value
}

fn table_name(name: &ObjectName) -> ObjName {
    ObjName(
        name.0
            .iter()
            .filter_map(|part| part.as_ident().map(canonical))
            .collect(),
    )
}

fn function(name: &ObjectName) -> HasNextval {
    let known = name
        .0
        .last()
        .and_then(|part| part.as_ident())
        .is_some_and(|id| WITHOUT_NEXTVAL.contains(&id.value.to_ascii_uppercase().as_str()));
    HasNextval::known(!known)
}

/// Adds the CTEs of `query` to `ctes`. Each can read the ones before it.
fn add_ctes(query: &Query, ctes: &mut Ctes) {
    for cte in query.with.iter().flat_map(|with| &with.cte_tables) {
        let columns = columns_of(&cte.query, ctes).renamed(Some(&cte.alias));
        ctes.push((canonical(&cte.alias.name), columns));
    }
}

/// What the columns of `query` are, by its first SELECT.
fn columns_of(query: &Query, outer: &Ctes) -> HasNextval {
    let mut ctes = outer.clone();
    add_ctes(query, &mut ctes);
    let mut body = query.body.as_ref();
    let select = loop {
        match body {
            SetExpr::Select(select) => break select,
            SetExpr::Query(inner) => return columns_of(inner, &ctes),
            SetExpr::SetOperation { left, .. } => body = left,
            // Its columns are COLUMN1, COLUMN2, ...
            SetExpr::Values(_) => return HasNextval::known(false),
            _ => return HasNextval::known(true),
        }
    };
    let mut from = Vec::new();
    for tables in &select.from {
        joined(tables, &ctes, &mut from);
    }
    let mut out = HasNextval::default();
    for item in &select.projection {
        out.add(match item {
            SelectItem::ExprWithAlias { alias, .. } => {
                HasNextval::known(canonical(alias) == NEXTVAL)
            }
            SelectItem::UnnamedExpr(Expr::Identifier(id)) => {
                HasNextval::known(canonical(id) == NEXTVAL)
            }
            SelectItem::UnnamedExpr(Expr::CompoundIdentifier(parts)) => {
                HasNextval::known(parts.last().is_some_and(|id| canonical(id) == NEXTVAL))
            }
            SelectItem::Wildcard(options) => wildcard(&from, None, options),
            SelectItem::QualifiedWildcard(
                SelectItemQualifiedWildcardKind::ObjectName(name),
                options,
            ) => wildcard(&from, Some(&table_name(name)), options),
            SelectItem::QualifiedWildcard(..) => HasNextval::known(true),
            _ => HasNextval::default(),
        });
    }
    out
}

/// What `*`, or `<of>.*`, takes from the relations `from`.
fn wildcard(
    from: &[Relation],
    of: Option<&ObjName>,
    options: &WildcardAdditionalOptions,
) -> HasNextval {
    let renames: &[IdentWithAlias] = match &options.opt_rename {
        Some(RenameSelectItem::Single(one)) => std::slice::from_ref(one),
        Some(RenameSelectItem::Multiple(all)) => all,
        None => &[],
    };
    if renames.iter().any(|r| canonical(&r.alias) == NEXTVAL) {
        return HasNextval::known(true);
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
        return HasNextval::default();
    }
    let mut out = HasNextval::default();
    let mut found = false;
    for relation in from {
        let own = relation
            .alias
            .as_ref()
            .or_else(|| relation.table.as_ref()?.0.last());
        if of.is_none_or(|of| of.0.last() == own) {
            found = true;
            out.add(relation.nextval.clone());
        }
    }
    // `<of>` can be a relation of an outer query.
    out.known |= !found && of.is_some();
    out
}

/// Adds the relations of `tables` to `out`.
fn joined(tables: &TableWithJoins, ctes: &Ctes, out: &mut Vec<Relation>) {
    let factors = std::iter::once(&tables.relation).chain(tables.joins.iter().map(|j| &j.relation));
    for factor in factors {
        match factor {
            TableFactor::NestedJoin {
                table_with_joins,
                alias: None,
            } => joined(table_with_joins, ctes, out),
            _ => out.push(relation(factor, ctes)),
        }
    }
}

/// The relation that `factor` is.
fn relation(factor: &TableFactor, ctes: &Ctes) -> Relation {
    let mut table = None;
    let mut own = None;
    let (nextval, alias) = match factor {
        TableFactor::Table {
            name,
            alias,
            args: None,
            ..
        } => {
            let name = table_name(name);
            let cte = match name.0.as_slice() {
                [one] => ctes.iter().rev().find(|(cte, _)| cte == one),
                _ => None,
            };
            let nextval = if let Some((cte, columns)) = cte {
                own = Some(cte.clone());
                columns.clone()
            } else {
                table = Some(name.clone());
                HasNextval {
                    known: false,
                    tables: vec![name],
                }
            };
            (nextval, alias.as_ref())
        }
        TableFactor::Table { name, alias, .. } | TableFactor::Function { name, alias, .. } => {
            (function(name), alias.as_ref())
        }
        TableFactor::TableFunction { expr, alias } => {
            let nextval = match expr {
                Expr::Function(f) => function(&f.name),
                _ => HasNextval::known(true),
            };
            (nextval, alias.as_ref())
        }
        TableFactor::Derived {
            subquery, alias, ..
        } => (columns_of(subquery, ctes), alias.as_ref()),
        _ => (HasNextval::known(true), None),
    };
    Relation {
        table,
        alias: alias.map(|alias| canonical(&alias.name)).or(own),
        nextval: nextval.renamed(alias),
    }
}

/// The relations of every FROM clause in `query`.
pub(crate) fn relations(query: &Query) -> Vec<Relation> {
    /// The CTEs in reach, how many there were outside each open query, and
    /// what was found.
    #[derive(Default)]
    struct Find(Ctes, Vec<usize>, Vec<Relation>);
    impl Visitor for Find {
        type Break = ();
        fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
            self.1.push(self.0.len());
            add_ctes(query, &mut self.0);
            ControlFlow::Continue(())
        }
        fn post_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
            self.0.truncate(self.1.pop().unwrap_or_default());
            ControlFlow::Continue(())
        }
        fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
            if !matches!(factor, TableFactor::NestedJoin { alias: None, .. }) {
                self.2.push(relation(factor, &self.0));
            }
            ControlFlow::Continue(())
        }
    }
    let mut find = Find::default();
    let _ = query.visit(&mut find);
    find.2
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
    use super::*;

    fn in_db(name: &ObjName) -> Option<SequenceName> {
        (name.last() != "T").then(|| ["DB".to_string(), "S".to_string(), name.last().to_string()])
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
