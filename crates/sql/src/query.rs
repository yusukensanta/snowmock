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
//! Snowflake would give the column. A name repeated within one projection gets
//! a suffix the engine needs and [`column_name`] removes.

use crate::placeholder::{Placeholder, Positions};
use std::collections::{BTreeMap, BTreeSet};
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

/// Separates a column name from the number that keeps a repeat of it
/// distinct in the engine (see [`column_name`]).
const REPEAT: char = '\u{1f}';

/// The Snowflake name of an engine result column. Snowflake lets a result
/// repeat a name (`select 7, 7`; recorded in #139) but the engine does not, so
/// within one projection the second `A` is aliased `A` + U+001F + `2`, the
/// third `A` + U+001F + `3`, and so on. The separator is a control character
/// so that it can't clash with a name someone wrote.
#[must_use]
pub fn column_name(engine: &str) -> &str {
    engine.split_once(REPEAT).map_or(engine, |(name, _)| name)
}

/// Gives every projected expression of every SELECT in `body` an alias with
/// its Snowflake column name, made distinct within the projection as
/// [`column_name`] describes. Wildcards keep the table's column names.
fn alias_projection(body: &mut SetExpr) {
    match body {
        SetExpr::Select(select) => {
            let mut seen: BTreeMap<String, usize> = BTreeMap::new();
            for item in &mut select.projection {
                let Some(name) = output_name(item) else {
                    continue;
                };
                let count = seen.entry(name.clone()).or_insert(0);
                *count += 1;
                let alias = if *count == 1 {
                    Ident::with_quote('"', name)
                } else {
                    Ident::with_quote('"', format!("{name}{REPEAT}{count}"))
                };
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

/// A bind value as a SQL literal. Built from the bind's type and value by the
/// service; rendered by sqlparser, which does the quoting, so a value can never
/// change the statement's structure.
#[derive(Debug, Clone, PartialEq)]
pub enum BindLiteral {
    /// NULL.
    Null,
    /// A number, already validated, as decimal text (`12.50`, `-3`, `1e3`).
    Number(String),
    /// Text (quoted when rendered).
    Text(String),
    /// TRUE / FALSE.
    Boolean(bool),
}

impl BindLiteral {
    fn into_expr(self) -> Expr {
        use sqlparser::ast::Value as V;
        Expr::value(match self {
            Self::Null => V::Null,
            Self::Number(n) => V::Number(n, false),
            Self::Text(t) => V::SingleQuotedString(t),
            Self::Boolean(b) => V::Boolean(b),
        })
    }
}

/// Replaces placeholders in `node` with literals from `value(position,
/// placeholder)`; `?` is numbered in order of appearance, `:n` names `n`.
fn substitute<T: VisitMut>(
    node: &mut T,
    value: &dyn Fn(usize, &Placeholder) -> snowmock_core::SfResult<BindLiteral>,
) -> snowmock_core::SfResult<()> {
    let mut positions = Positions::new();
    let mut failure = None;
    let _ = sqlparser::ast::visit_expressions_mut(node, |e| {
        let Expr::Value(v) = e else {
            return ControlFlow::Continue(());
        };
        let sqlparser::ast::Value::Placeholder(p) = &v.value else {
            return ControlFlow::Continue(());
        };
        let literal = positions
            .position(p)
            .ok_or_else(|| snowmock_core::SfError::not_supported(format!("bind placeholder {p}")))
            .and_then(|pos| value(pos, &Placeholder::new(p, v.span.start)));
        match literal {
            Ok(l) => {
                *e = l.into_expr();
                ControlFlow::Continue(())
            }
            Err(err) => {
                failure = Some(err);
                ControlFlow::Break(())
            }
        }
    });
    failure.map_or(Ok(()), Err)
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

    /// The query with every placeholder replaced by its bind's literal.
    ///
    /// # Errors
    /// Whatever `value` returns (e.g. `002049` for a missing bind).
    pub fn bind(
        &self,
        value: &dyn Fn(usize, &Placeholder) -> snowmock_core::SfResult<BindLiteral>,
    ) -> snowmock_core::SfResult<Self> {
        let mut out = self.clone();
        substitute(&mut *out.query, value)?;
        Ok(out)
    }

    /// Array binding (bulk INSERT): a one-row `VALUES (?, ...)` repeated
    /// `rows` times, row `r` taking its values from `value(r, position,
    /// placeholder)`.
    ///
    /// # Errors
    /// `SNOWMOCK-0001` unless the query is a one-row `VALUES` list; whatever
    /// `value` returns.
    pub fn bind_rows(
        &self,
        rows: usize,
        value: &dyn Fn(usize, usize, &Placeholder) -> snowmock_core::SfResult<BindLiteral>,
    ) -> snowmock_core::SfResult<Self> {
        let SetExpr::Values(values) = self.query.body.as_ref() else {
            return Err(snowmock_core::SfError::not_supported(
                "array binding outside INSERT ... VALUES",
            ));
        };
        let [template] = values.rows.as_slice() else {
            return Err(snowmock_core::SfError::not_supported(
                "array binding with more than one VALUES row",
            ));
        };
        let mut expanded = Vec::with_capacity(rows);
        for r in 0..rows {
            let mut row = template.clone();
            substitute(&mut row, &|pos, p| value(r, pos, p))?;
            expanded.push(row);
        }
        let mut out = self.clone();
        if let SetExpr::Values(v) = out.query.body.as_mut() {
            v.rows = expanded;
        }
        Ok(out)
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

    /// Whether the query is a `VALUES` list with exactly one row (the shape
    /// [`Self::bind_rows`] expands).
    #[must_use]
    pub fn is_single_row_values(&self) -> bool {
        matches!(self.query.body.as_ref(), SetExpr::Values(v) if v.rows.len() == 1)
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
    fn binds_become_quoted_literals() {
        let q = query("select a from t where b = ? and c = :1 and d = ?");
        let bound = q
            .bind(&|pos, _| {
                Ok(match pos {
                    1 => BindLiteral::Text("x'); drop table t; --".into()),
                    _ => BindLiteral::Number("42".into()),
                })
            })
            .unwrap();
        assert_eq!(
            bound.render(&qualify),
            r#"SELECT "A" AS "A" FROM "DB"."S"."T" WHERE "B" = 'x''); drop table t; --' AND "C" = 'x''); drop table t; --' AND "D" = 42"#
        );
        let missing = q.bind(&|pos, p| {
            if pos == 2 {
                Err(p.missing_bind())
            } else {
                Ok(BindLiteral::Null)
            }
        });
        let err = missing.unwrap_err();
        assert_eq!(
            (err.code.as_str(), err.sqlstate.as_str()),
            ("002049", "42601")
        );
        // The second `?` is at 0-based column 47 of line 1.
        assert_eq!(
            err.message,
            "SQL compilation error: error line 1 at position 47\nBind variable ? not set."
        );
    }

    #[test]
    fn array_binding_expands_one_values_row() {
        let q = query("values (?, ?, 'k')");
        let bound = q
            .bind_rows(3, &|row, pos, _| {
                Ok(if pos == 1 {
                    BindLiteral::Number(row.to_string())
                } else {
                    BindLiteral::Null
                })
            })
            .unwrap();
        assert_eq!(
            bound.values_as_text().unwrap(),
            "VALUES (CAST(0 AS VARCHAR), CAST(NULL AS VARCHAR), CAST('k' AS VARCHAR)), (CAST(1 AS VARCHAR), CAST(NULL AS VARCHAR), CAST('k' AS VARCHAR)), (CAST(2 AS VARCHAR), CAST(NULL AS VARCHAR), CAST('k' AS VARCHAR))"
        );
        assert_eq!(
            query("select ?")
                .bind_rows(2, &|_, _, _| Ok(BindLiteral::Null))
                .unwrap_err()
                .code,
            "SNOWMOCK-0001"
        );
    }

    #[test]
    fn repeated_output_names_get_distinct_engine_aliases() {
        let q =
            query("select 7, 7, 1 as a, 2 as a, 3 as \"a\", 7 union all select 1, 2, 3, 4, 5, 6");
        let sql = q.render(&qualify);
        assert_eq!(
            sql,
            "SELECT 7 AS \"7\", 7 AS \"7\u{1f}2\", 1 AS \"A\", 2 AS \"A\u{1f}2\", 3 AS \"a\", 7 AS \"7\u{1f}3\" \
             UNION ALL SELECT 1 AS \"1\", 2 AS \"2\", 3 AS \"3\", 4 AS \"4\", 5 AS \"5\", 6 AS \"6\""
        );
        for (engine, name) in [("7", "7"), ("7\u{1f}2", "7"), ("A\u{1f}2", "A"), ("a", "a")] {
            assert_eq!(column_name(engine), name);
        }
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
