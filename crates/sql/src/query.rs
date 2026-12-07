//! Queries over tables (issue #61): `SELECT ... FROM` and the source of
//! `INSERT`, handed to the execution engine (DataFusion) as SQL text.
//!
//! Snowflake and DataFusion disagree on identifiers: Snowflake upper-cases
//! unquoted identifiers, DataFusion (by default) lower-cases them. Instead of
//! translating rules at run time, the query is normalised once here so that
//! every identifier is canonical *and quoted*: `select a from t` becomes
//! `SELECT "A" AS "A" FROM "DB"."S"."T"`. The engine runs with identifier
//! normalisation off, so quoted names match exactly. Function names are the
//! exception: they are lower-cased, which is how DataFusion registers them.
//!
//! Every projected expression also gets an explicit alias carrying the name
//! Snowflake would give the column, so result names need no fixing later.

use std::collections::BTreeSet;
use std::ops::ControlFlow;

use snowmock_core::Ident as SfIdent;
use sqlparser::ast::{
    Expr, Ident, ObjectName, ObjectNamePart, Query, SelectItem, SetExpr, TableFactor, Visit,
    VisitMut, Visitor, VisitorMut, WildcardAdditionalOptions, visit_relations,
};

use crate::names::ObjName;

/// Canonical and quoted: unquoted identifiers are upper-cased, then every
/// identifier is double-quoted so the engine matches it exactly.
fn canon_ident(id: &mut Ident) {
    if id.quote_style.is_none() {
        id.value = SfIdent::normalize(&id.value).as_str().to_string();
    }
    id.quote_style = Some('"');
}

fn canon_name(name: &mut ObjectName) {
    for part in &mut name.0 {
        if let ObjectNamePart::Identifier(id) = part {
            canon_ident(id);
        }
    }
}

/// Names a projected column the way Snowflake does: the alias, the column
/// name, or the expression text upper-cased.
fn output_name(item: &SelectItem) -> Option<String> {
    let canon = |id: &Ident| {
        let mut id = id.clone();
        canon_ident(&mut id);
        id.value
    };
    match item {
        SelectItem::ExprWithAlias { alias, .. } => Some(canon(alias)),
        SelectItem::UnnamedExpr(Expr::Identifier(id)) => Some(canon(id)),
        SelectItem::UnnamedExpr(Expr::CompoundIdentifier(ids)) => ids.last().map(canon),
        SelectItem::UnnamedExpr(expr) => Some(expr.to_string().to_uppercase()),
        _ => None,
    }
}

/// Normalises identifiers in place and aliases every projected expression.
struct Normalize;

impl VisitorMut for Normalize {
    type Break = ();

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        if let Some(with) = &mut query.with {
            for cte in &mut with.cte_tables {
                canon_ident(&mut cte.alias.name);
            }
        }
        alias_projection(&mut query.body);
        ControlFlow::Continue(())
    }

    fn pre_visit_relation(&mut self, relation: &mut ObjectName) -> ControlFlow<()> {
        canon_name(relation);
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &mut TableFactor) -> ControlFlow<()> {
        let (TableFactor::Table { alias, .. } | TableFactor::Derived { alias, .. }) = factor else {
            return ControlFlow::Continue(());
        };
        if let Some(alias) = alias {
            canon_ident(&mut alias.name);
            for col in &mut alias.columns {
                canon_ident(&mut col.name);
            }
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        match expr {
            Expr::Identifier(id) => canon_ident(id),
            Expr::CompoundIdentifier(ids) => ids.iter_mut().for_each(canon_ident),
            Expr::Function(f) => {
                for part in &mut f.name.0 {
                    if let ObjectNamePart::Identifier(id) = part
                        && id.quote_style.is_none()
                    {
                        id.value = id.value.to_ascii_lowercase();
                    }
                }
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }
}

/// Gives every projected expression of every SELECT in `body` an alias with
/// its Snowflake column name. Wildcards keep the table's column names.
fn alias_projection(body: &mut SetExpr) {
    match body {
        SetExpr::Select(select) => {
            for item in &mut select.projection {
                let Some(name) = output_name(item) else {
                    continue;
                };
                let alias = Ident::with_quote('"', name);
                *item = match std::mem::replace(
                    item,
                    SelectItem::Wildcard(WildcardAdditionalOptions::default()),
                ) {
                    SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => {
                        SelectItem::ExprWithAlias { expr, alias }
                    }
                    other => other,
                };
            }
        }
        SetExpr::SetOperation { left, right, .. } => {
            alias_projection(left);
            alias_projection(right);
        }
        SetExpr::Query(q) => alias_projection(&mut q.body),
        _ => {}
    }
}

/// Collects the names `WITH` defines anywhere in a query.
struct CteNames(BTreeSet<String>);

impl Visitor for CteNames {
    type Break = ();

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        if let Some(with) = &query.with {
            self.0
                .extend(with.cte_tables.iter().map(|c| c.alias.name.value.clone()));
        }
        ControlFlow::Continue(())
    }
}

/// A query over tables, normalised for the engine.
#[derive(Debug, Clone, PartialEq)]
pub struct SqlQuery {
    query: Box<Query>,
    /// Names defined by `WITH` anywhere in the query: not tables.
    ctes: BTreeSet<String>,
}

impl SqlQuery {
    /// Normalises `query` (see the module docs).
    #[must_use]
    pub fn new(mut query: Query) -> Self {
        let _ = VisitMut::visit(&mut query, &mut Normalize);
        let mut ctes = CteNames(BTreeSet::new());
        let _ = Visit::visit(&query, &mut ctes);
        Self {
            query: Box::new(query),
            ctes: ctes.0,
        }
    }

    fn is_cte(&self, name: &ObjectName) -> bool {
        matches!(name.0.as_slice(), [ObjectNamePart::Identifier(id)] if self.ctes.contains(&id.value))
    }

    /// The tables the query reads, canonical, without duplicates or CTE names.
    #[must_use]
    pub fn tables(&self) -> Vec<ObjName> {
        let mut out: Vec<ObjName> = Vec::new();
        let _ = visit_relations(&self.query, |rel| {
            if !self.is_cte(rel) {
                let name = ObjName(
                    rel.0
                        .iter()
                        .filter_map(|p| p.as_ident().map(|i| i.value.clone()))
                        .collect(),
                );
                if !out.contains(&name) {
                    out.push(name);
                }
            }
            ControlFlow::<()>::Continue(())
        });
        out
    }

    /// SQL text for the engine, with every table reference replaced by the
    /// fully qualified name `resolve` returns for it.
    #[must_use]
    pub fn render(&self, resolve: &dyn Fn(&ObjName) -> ObjName) -> String {
        let mut query = self.query.clone();
        let _ = sqlparser::ast::visit_relations_mut(&mut *query, |rel| {
            if !self.is_cte(rel) {
                let name = ObjName(
                    rel.0
                        .iter()
                        .filter_map(|p| p.as_ident().map(|i| i.value.clone()))
                        .collect(),
                );
                *rel = ObjectName::from(
                    resolve(&name)
                        .0
                        .into_iter()
                        .map(|part| Ident::with_quote('"', part))
                        .collect::<Vec<_>>(),
                );
            }
            ControlFlow::<()>::Continue(())
        });
        query.to_string()
    }

    /// Whether the query contains a bind placeholder (`?`, `:n`).
    #[must_use]
    pub fn has_placeholders(&self) -> bool {
        sqlparser::ast::visit_expressions(&self.query, |e| {
            if matches!(e, Expr::Value(v) if matches!(v.value, sqlparser::ast::Value::Placeholder(_))) {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })
        .is_break()
    }

    /// For a `VALUES` list: the same rows with every value cast to text.
    ///
    /// Snowflake converts each inserted value to its *target column's* type,
    /// while an engine types each `VALUES` column from its rows (`'12.50'`
    /// next to `7` would make the column an integer). Passing text and letting
    /// the INSERT cast to the target type gives Snowflake's behaviour and
    /// errors. `None` when the query is not a bare `VALUES` list.
    #[must_use]
    pub fn values_as_text(&self) -> Option<String> {
        let SetExpr::Values(values) = self.query.body.as_ref() else {
            return None;
        };
        let rows: Vec<String> = values
            .rows
            .iter()
            .map(|row| {
                let cells: Vec<String> = row
                    .iter()
                    .map(|e| format!("CAST({e} AS VARCHAR)"))
                    .collect();
                format!("({})", cells.join(", "))
            })
            .collect();
        Some(format!("VALUES {}", rows.join(", ")))
    }

    /// Whether the query is a bare `VALUES (...)` list.
    #[must_use]
    pub fn is_values(&self) -> bool {
        matches!(self.query.body.as_ref(), SetExpr::Values(_))
    }
}

/// Normalises a stand-alone expression (a column DEFAULT, kept as text in the
/// catalog) for the engine, like a query's expressions.
///
/// # Errors
/// `001003` when the text is not an expression.
pub fn engine_expr(text: &str) -> snowmock_core::SfResult<String> {
    let dialect = sqlparser::dialect::SnowflakeDialect {};
    let mut expr = sqlparser::parser::Parser::new(&dialect)
        .try_with_sql(text)
        .and_then(|mut p| p.parse_expr())
        .map_err(|e| {
            snowmock_core::SfError::new(
                "001003",
                "42000",
                format!("SQL compilation error:\nsyntax error in default expression: {e}"),
            )
        })?;
    let _ = VisitMut::visit(&mut expr, &mut Normalize);
    Ok(expr.to_string())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use sqlparser::ast::Statement;
    use sqlparser::dialect::SnowflakeDialect;
    use sqlparser::parser::Parser;

    use super::*;

    fn query(sql: &str) -> SqlQuery {
        let Statement::Query(q) = Parser::parse_sql(&SnowflakeDialect {}, sql)
            .unwrap()
            .remove(0)
        else {
            panic!("not a query")
        };
        SqlQuery::new(*q)
    }

    fn qualify(name: &ObjName) -> ObjName {
        let mut parts = vec!["DB".to_string(), "S".to_string()];
        parts.extend(name.0.iter().skip(name.0.len().saturating_sub(1)).cloned());
        ObjName(parts)
    }

    #[test]
    fn identifiers_are_canonical_quoted_and_aliased() {
        let q =
            query("select a, t.\"Mixed\", count(*), b + 1 as total from t where a > 1 order by a");
        assert_eq!(q.tables(), [ObjName(vec!["T".into()])]);
        assert_eq!(
            q.render(&qualify),
            r#"SELECT "A" AS "A", "T"."Mixed" AS "Mixed", count(*) AS "COUNT(*)", "B" + 1 AS "TOTAL" FROM "DB"."S"."T" WHERE "A" > 1 ORDER BY "A""#
        );
    }

    #[test]
    fn ctes_aliases_and_wildcards() {
        let q = query(
            "with x as (select * from raw.events e) select x.id from x join dim d on d.id = x.id",
        );
        let tables = q.tables();
        assert_eq!(
            tables,
            [
                ObjName(vec!["RAW".into(), "EVENTS".into()]),
                ObjName(vec!["DIM".into()])
            ]
        );
        let sql = q.render(&qualify);
        assert_eq!(
            sql,
            r#"WITH "X" AS (SELECT * FROM "DB"."S"."EVENTS" "E") SELECT "X"."ID" AS "ID" FROM "X" JOIN "DB"."S"."DIM" "D" ON "D"."ID" = "X"."ID""#
        );
    }

    #[test]
    fn default_expressions_are_normalised() {
        assert_eq!(
            engine_expr("CURRENT_TIMESTAMP()").unwrap(),
            "current_timestamp()"
        );
        assert_eq!(engine_expr("'n/a'").unwrap(), "'n/a'");
    }

    #[test]
    fn values_lists_are_recognised() {
        assert!(query("values (1, 'a'), (2, null)").is_values());
        assert_eq!(
            query("values (1, 'a'), (2 + x, null)")
                .values_as_text()
                .unwrap(),
            r#"VALUES (CAST(1 AS VARCHAR), CAST('a' AS VARCHAR)), (CAST(2 + "X" AS VARCHAR), CAST(NULL AS VARCHAR))"#
        );
        assert!(!query("select 1").is_values());
    }
}
