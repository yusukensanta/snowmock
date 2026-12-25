//! `DELETE`, `UPDATE` and `TRUNCATE TABLE` over one table.
//!
//! Partitions are immutable, so a statement that changes rows writes the
//! table's next version. What the engine needs for that is a query over the
//! table's current version, and this module writes it. It gives, in order:
//!
//! 1. the table's columns (`*`);
//! 2. `__SNOWMOCK_MATCHED`, true for the rows the `WHERE` matches. A condition that is
//!    NULL matches nothing, and no `WHERE` matches every row;
//! 3. for an `UPDATE`, one column per assignment with the row's new value,
//!    computed only for the rows that match (`SET a = 1 / b WHERE b <> 0`
//!    never divides by zero).
//!
//! The query is built from the statement's own parsed expressions, so they
//! get a `SELECT`'s names, casts and errors. An `UPDATE` reads the table
//! through a subquery that carries the table's alias (or its name), and the
//! assignments come before it: placeholders keep the order they have in the
//! statement, `SET` before `WHERE`.

use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{
    Assignment, AssignmentTarget, Delete, Expr, FromTable, Ident, ObjectNamePart, SelectItem,
    SetExpr, Statement, TableAlias, TableFactor, TableWithJoins, Truncate, Update, Value,
};

use crate::names::{ObjName, canon, obj_name};
use crate::query::is_string;
use crate::{Compiled, SqlQuery, limits, merge};

/// The source columns of an UPDATE's new values are this and a number.
const SET: &str = "__SNOWMOCK_SET_";

/// What a `DELETE`'s source is made from: the condition and the table are replaced.
const DELETE: &str = r#"SELECT *, (0) IS TRUE AS "__SNOWMOCK_MATCHED" FROM x"#;
/// What an `UPDATE`'s source is made from.
const UPDATE: &str = r#"SELECT *, CASE WHEN "__SNOWMOCK_MATCHED" THEN 0 END AS "__SNOWMOCK_SET_" FROM (SELECT *, (0) IS TRUE AS "__SNOWMOCK_MATCHED" FROM x) AS y"#;

fn broken() -> SfError {
    SfError::internal("the DML source template has another shape")
}

/// The query of a template.
fn template(text: &str) -> SfResult<sqlparser::ast::Query> {
    match limits::parse(text)?.pop() {
        Some(Statement::Query(query)) => Ok(*query),
        _ => Err(broken()),
    }
}

/// The one table a statement changes: its name, and the name its columns are
/// qualified with (its alias, or the table's own name).
pub(crate) fn target(table: &TableWithJoins, statement: &str) -> SfResult<(ObjName, Ident)> {
    if !table.joins.is_empty() {
        return Err(SfError::not_supported(format!("{statement} of a join")));
    }
    let TableFactor::Table {
        name,
        alias,
        args: None,
        with_hints,
        version: None,
        with_ordinality: false,
        partitions,
        json_path: None,
        sample: None,
        index_directives,
        inheritance: None,
    } = &table.relation
    else {
        return Err(SfError::not_supported(format!(
            "{statement} of anything but a plain table ('{}')",
            table.relation
        )));
    };
    if !with_hints.is_empty() || !partitions.is_empty() || !index_directives.is_empty() {
        return Err(SfError::not_supported(format!(
            "{statement} of '{}'",
            table.relation
        )));
    }
    let qualifier = match alias {
        Some(TableAlias { name, columns, .. }) if columns.is_empty() => name.clone(),
        Some(alias) => {
            return Err(SfError::not_supported(format!(
                "{statement} with the table alias '{alias}'"
            )));
        }
        None => match name.0.last() {
            Some(ObjectNamePart::Identifier(last)) => last.clone(),
            _ => return Err(SfError::not_supported(format!("name '{name}'"))),
        },
    };
    Ok((obj_name(name, 3)?, qualifier))
}

/// `(0) IS TRUE` of a template's item, with `condition` (or TRUE) for the 0.
fn set_condition(item: &mut SelectItem, condition: Option<Expr>) -> SfResult<()> {
    let SelectItem::ExprWithAlias {
        expr: Expr::IsTrue(operand),
        ..
    } = item
    else {
        return Err(broken());
    };
    let Expr::Nested(inner) = operand.as_mut() else {
        return Err(broken());
    };
    **inner = condition.unwrap_or_else(|| Expr::value(sqlparser::ast::Value::Boolean(true)));
    Ok(())
}

/// `SELECT *, (<condition>) IS TRUE AS "__SNOWMOCK_MATCHED" FROM <relation>` in `body`.
fn matched_rows(
    body: &mut SetExpr,
    relation: TableFactor,
    condition: Option<Expr>,
) -> SfResult<()> {
    let SetExpr::Select(select) = body else {
        return Err(broken());
    };
    let ([_, flag], [from]) = (select.projection.as_mut_slice(), select.from.as_mut_slice()) else {
        return Err(broken());
    };
    set_condition(flag, condition)?;
    from.relation = relation;
    Ok(())
}

/// `DELETE FROM t [WHERE …]`.
pub(crate) fn delete(mut delete: Delete, sql: &str) -> SfResult<Compiled> {
    if delete.using.is_some() {
        merge::number_placeholders(&mut delete);
    }
    let Delete {
        tables,
        from,
        using,
        selection,
        returning,
        output,
        order_by,
        limit,
        on_cluster,
        settings,
        optimizer_hints,
        delete_token: _,
    } = delete;
    if !tables.is_empty()
        || returning.is_some()
        || output.is_some()
        || !order_by.is_empty()
        || limit.is_some()
        || on_cluster.is_some()
        || settings.is_some()
        || !optimizer_hints.is_empty()
    {
        return Err(SfError::not_supported(
            "DELETE with anything but FROM <table> and WHERE",
        ));
    }
    let (FromTable::WithFromKeyword(mut from) | FromTable::WithoutKeyword(mut from)) = from;
    let (Some(table), true) = (from.pop(), from.is_empty()) else {
        return Err(SfError::not_supported("DELETE from several tables"));
    };
    if let Some(using) = using {
        return merge::delete_using(table, using, selection, sql);
    }
    if selection.as_ref().is_some_and(merge::has_window) {
        // It would be computed over every row of the table.
        return Err(SfError::not_supported("a window function in a DELETE"));
    }
    let (name, _) = target(&table, "DELETE")?;
    let mut query = template(DELETE)?;
    matched_rows(&mut query.body, table.relation, selection)?;
    Ok(Compiled::Delete {
        table: name,
        source: SqlQuery::new(query, sql),
    })
}

/// The column an assignment sets. A qualifier must name the table.
pub(crate) fn assigned(target: &AssignmentTarget, qualifier: &Ident) -> SfResult<String> {
    let AssignmentTarget::ColumnName(name) = target else {
        return Err(SfError::not_supported("UPDATE ... SET (a, b) = ..."));
    };
    let idents: Option<Vec<&Ident>> = name.0.iter().map(ObjectNamePart::as_ident).collect();
    match idents.as_deref() {
        Some([column]) => Ok(canon(column)),
        Some([table, column]) if canon(table) == canon(qualifier) => Ok(canon(column)),
        Some([_, _]) => Err(SfError::new(
            "000904",
            "42000",
            format!(
                "SQL compilation error: error line 0 at position 0\ninvalid identifier '{name}'"
            ),
        )),
        _ => Err(SfError::not_supported(format!(
            "UPDATE ... SET of '{name}'"
        ))),
    }
}

/// `UPDATE t SET c = expr [, …] [WHERE …]`.
pub(crate) fn update(mut update: Update, sql: &str) -> SfResult<Compiled> {
    if update.from.is_some() {
        merge::number_placeholders(&mut update);
    }
    let Update {
        table,
        assignments,
        from,
        selection,
        returning,
        output,
        or,
        order_by,
        limit,
        on_cluster,
        settings,
        optimizer_hints,
        update_token: _,
    } = update;
    if returning.is_some()
        || output.is_some()
        || or.is_some()
        || !order_by.is_empty()
        || limit.is_some()
        || on_cluster.is_some()
        || settings.is_some()
        || !optimizer_hints.is_empty()
    {
        return Err(SfError::not_supported(
            "UPDATE with anything but SET and WHERE",
        ));
    }
    if let Some(from) = from {
        return merge::update_from(table, assignments, from, selection, sql);
    }
    if assignments.iter().any(merge::has_window)
        || selection.as_ref().is_some_and(merge::has_window)
    {
        // It would be computed over every row of the table, not the matched ones.
        return Err(SfError::not_supported("a window function in an UPDATE"));
    }
    let (name, qualifier) = target(&table, "UPDATE")?;
    let mut query = template(UPDATE)?;
    let SetExpr::Select(outer) = query.body.as_mut() else {
        return Err(broken());
    };
    let ([_, _], [from]) = (outer.projection.as_slice(), outer.from.as_mut_slice()) else {
        return Err(broken());
    };
    let TableFactor::Derived {
        subquery,
        alias: Some(alias),
        ..
    } = &mut from.relation
    else {
        return Err(broken());
    };
    matched_rows(&mut subquery.body, table.relation, selection)?;
    alias.name = qualifier.clone();
    let value = outer.projection.pop().ok_or_else(broken)?;
    let mut columns = Vec::with_capacity(assignments.len());
    let mut constants = Vec::with_capacity(assignments.len());
    for (n, Assignment { target, value: new }) in assignments.into_iter().enumerate() {
        columns.push(assigned(&target, &qualifier)?);
        let bound = matches!(&new, Expr::Value(v) if matches!(v.value, Value::Placeholder(_)));
        constants.push(bound || is_string(&new));
        let mut item = value.clone();
        let SelectItem::ExprWithAlias {
            expr: Expr::Case { conditions, .. },
            alias,
        } = &mut item
        else {
            return Err(broken());
        };
        let [when] = conditions.as_mut_slice() else {
            return Err(broken());
        };
        when.result = new;
        *alias = Ident::with_quote('"', format!("{SET}{n}"));
        outer.projection.push(item);
    }
    Ok(Compiled::Update {
        table: name,
        columns,
        constants,
        source: SqlQuery::new(query, sql),
    })
}

/// `TRUNCATE [TABLE] [IF EXISTS] t`.
pub(crate) fn truncate(truncate: &Truncate) -> SfResult<Compiled> {
    let [table] = truncate.table_names.as_slice() else {
        return Err(SfError::not_supported("TRUNCATE of several tables"));
    };
    if truncate.partitions.is_some()
        || truncate.identity.is_some()
        || truncate.cascade.is_some()
        || truncate.on_cluster.is_some()
        || table.only
        || table.has_asterisk
    {
        return Err(SfError::not_supported(format!(
            "'{truncate}': only TRUNCATE [TABLE] [IF EXISTS] <name>"
        )));
    }
    Ok(Compiled::Truncate {
        table: obj_name(&table.name, 3)?,
        if_exists: truncate.if_exists,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::compile;

    fn rendered(sql: &str) -> String {
        match compile(sql).unwrap() {
            Compiled::Delete { source, .. } | Compiled::Update { source, .. } => {
                source.render(&|name| name.clone())
            }
            other => panic!("{sql}: {other:?}"),
        }
    }

    #[test]
    fn delete_reads_the_table_and_marks_the_matched_rows() {
        let Compiled::Delete { table, source } =
            compile("delete from raw.t where a > 1 or \"b\" is null").unwrap()
        else {
            panic!("not a delete")
        };
        assert_eq!(table, ObjName(vec!["RAW".into(), "T".into()]));
        assert_eq!(table, source.tables()[0]);
        assert_eq!(
            source.render(&|name| name.clone()),
            r#"SELECT *, ("A" > 1 OR "b" IS NULL) IS TRUE AS "__SNOWMOCK_MATCHED" FROM "RAW"."T""#
        );
        // No WHERE matches every row; an alias stays on the table.
        assert_eq!(
            rendered("delete from t"),
            r#"SELECT *, (true) IS TRUE AS "__SNOWMOCK_MATCHED" FROM "T""#
        );
        assert_eq!(
            rendered("delete from t as x where x.a = 1"),
            r#"SELECT *, ("X"."A" = 1) IS TRUE AS "__SNOWMOCK_MATCHED" FROM "T" AS "X""#
        );
    }

    #[test]
    fn update_computes_new_values_for_the_matched_rows_only() {
        let Compiled::Update {
            table,
            columns,
            constants,
            source,
        } = compile("update t set a = a + 1, \"b\" = upper(t.c) where c like 'x%'").unwrap()
        else {
            panic!("not an update")
        };
        assert_eq!(table, ObjName(vec!["T".into()]));
        assert_eq!(columns, ["A", "b"]);
        assert_eq!(constants, [false, false]);
        assert_eq!(source.tables(), [ObjName(vec!["T".into()])]);
        assert_eq!(
            source.render(&|name| name.clone()),
            concat!(
                r#"SELECT *, snowmock_case(CASE WHEN "__SNOWMOCK_MATCHED" THEN "A" + 1 END) AS "__SNOWMOCK_SET_0", "#,
                r#"snowmock_case(CASE WHEN "__SNOWMOCK_MATCHED" THEN upper("T"."C") END) AS "__SNOWMOCK_SET_1" "#,
                r#"FROM (SELECT *, ("C" LIKE 'x%') IS TRUE AS "__SNOWMOCK_MATCHED" FROM "T") AS "T""#
            )
        );
        // The alias names the rows, also in a qualified target.
        let Compiled::Update { columns, .. } = compile("update s.t x set x.a = x.b").unwrap()
        else {
            panic!("not an update")
        };
        assert_eq!(columns, ["A"]);
        assert!(rendered("update s.t x set x.a = x.b").ends_with(r#"FROM "S"."T" "X") AS "X""#));
        assert_eq!(compile("update t set u.a = 1").unwrap_err().code, "000904");
    }

    #[test]
    fn placeholders_keep_the_order_of_the_statement() {
        let Compiled::Update { source, .. } =
            compile("update t set a = ?, b = ? where c = ?").unwrap()
        else {
            panic!("not an update")
        };
        let bound = source
            .bind(&|position, _| Ok(crate::BindLiteral::Number(position.to_string())))
            .unwrap()
            .render(&|name| name.clone());
        assert!(
            bound.contains(r#"THEN 1 END) AS "__SNOWMOCK_SET_0""#),
            "{bound}"
        );
        assert!(
            bound.contains(r#"THEN 2 END) AS "__SNOWMOCK_SET_1""#),
            "{bound}"
        );
        assert!(bound.contains(r#"("C" = 3) IS TRUE"#), "{bound}");
        assert_eq!(crate::bind_count("delete from t where a = ? and b = ?"), 2);
    }

    #[test]
    fn a_window_function_inside_a_subquery_is_the_subquery_s() {
        for sql in [
            "update t set n = 0 where id in (select id from t qualify row_number() over (partition by n order by id) > 1)",
            "update t set n = (select max(x) from (select sum(n) over () as x from u))",
            "delete from t where id in (select id from t qualify row_number() over (order by id) > 1)",
        ] {
            assert!(compile(sql).is_ok(), "{sql}");
        }
    }

    #[test]
    fn truncate_names_one_table() {
        for (sql, if_exists) in [
            ("truncate table s.t", false),
            ("truncate s.t", false),
            ("truncate table if exists s.t", true),
        ] {
            assert_eq!(
                compile(sql).unwrap(),
                Compiled::Truncate {
                    table: ObjName(vec!["S".into(), "T".into()]),
                    if_exists
                },
                "{sql}"
            );
        }
    }

    #[test]
    fn forms_out_of_scope_are_rejected_by_name() {
        for (sql, what) in [
            (
                "delete from t using u, v where t.a = u.a",
                "DELETE ... USING with several tables",
            ),
            (
                "update t set a = u.a from u join v on u.k = v.k where t.k = u.k",
                "UPDATE ... FROM with several tables",
            ),
            ("update t set (a, b) = (1, 2)", "SET (a, b)"),
            ("update t set n = sum(n) over ()", "window function"),
            (
                "delete from t where rank() over (order by n) = 1",
                "window function",
            ),
            (
                "update t set n = 1 where row_number() over (order by n) = 1",
                "window function",
            ),
            ("truncate table t, u", "several tables"),
            ("delete from t at (offset => -60) where a = 1", ""),
            ("update t join u on t.k = u.k set t.a = 1", "join"),
            ("delete from t where a = 1 limit 1", ""),
        ] {
            let err = compile(sql).unwrap_err();
            assert_eq!(err.code, "SNOWMOCK-0001", "{sql}: {}", err.message);
            assert!(err.message.contains(what), "{sql}: {}", err.message);
        }
    }
}
