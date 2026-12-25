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

use sqlparser::ast::{Expr, Ident, ObjectName, Query, TableFactor, Visit, VisitMut, Visitor};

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
    /// The table, or `None` for a subquery, a CTE or a table function.
    pub table: Option<ObjName>,
    /// The name its columns are reached by: the alias, or a CTE's name.
    pub alias: Option<String>,
}

/// The relations of every FROM clause in `query`. `is_cte` tells a CTE's name
/// from a table's.
pub(crate) fn relations(query: &Query, is_cte: &dyn Fn(&ObjectName) -> bool) -> Vec<Relation> {
    struct Find<'a>(&'a dyn Fn(&ObjectName) -> bool, Vec<Relation>);
    impl Visitor for Find<'_> {
        type Break = ();
        fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
            let (name, alias) = match factor {
                TableFactor::Table {
                    name, alias, args, ..
                } => (args.is_none().then_some(name), alias),
                TableFactor::Derived { alias, .. }
                | TableFactor::TableFunction { alias, .. }
                | TableFactor::Function { alias, .. } => (None, alias),
                _ => return ControlFlow::Continue(()),
            };
            let canonical = |id: &Ident| {
                let mut id = id.clone();
                crate::query::canon_ident(&mut id);
                id.value
            };
            let table = name.map(|name| {
                ObjName(
                    name.0
                        .iter()
                        .filter_map(|part| part.as_ident().map(canonical))
                        .collect(),
                )
            });
            let cte = name.is_some_and(self.0);
            let alias = match alias {
                Some(alias) => Some(canonical(&alias.name)),
                None if cte => table.as_ref().map(|t| t.last().to_string()),
                None => None,
            };
            self.1.push(Relation {
                table: table.filter(|_| !cte),
                alias,
            });
            ControlFlow::Continue(())
        }
    }
    let mut find = Find(is_cte, Vec::new());
    let _ = query.visit(&mut find);
    find.1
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
