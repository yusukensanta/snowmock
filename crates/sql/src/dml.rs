//! `DELETE`, `UPDATE` and `TRUNCATE TABLE`: what their parsed statements may
//! say. `merge.rs` writes the query of the first two.

use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{
    AssignmentTarget, Delete, FromTable, Ident, ObjectNamePart, TableAlias, TableFactor,
    TableWithJoins, Truncate, Update, UpdateTableFromKind,
};

use crate::dml_errors::Tokens;
use crate::names::{ObjName, canon, obj_name};
use crate::{Compiled, merge};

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

/// `DELETE FROM t [WHERE …]`.
pub(crate) fn delete(delete: Delete, sql: &str) -> SfResult<Compiled> {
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
    if !order_by.is_empty() || limit.is_some() {
        return Err(Tokens::of(sql).order_or_limit());
    }
    if returning.is_some() {
        return Err(Tokens::of(sql).clause(&["RETURNING"]));
    }
    if !tables.is_empty()
        || output.is_some()
        || on_cluster.is_some()
        || settings.is_some()
        || !optimizer_hints.is_empty()
    {
        return Err(SfError::not_supported(
            "DELETE with anything but FROM <table> and WHERE",
        ));
    }
    let mut from = match from {
        FromTable::WithFromKeyword(from) => from,
        FromTable::WithoutKeyword(_) => return Err(Tokens::of(sql).unexpected(&[1])),
    };
    let (Some(table), true) = (from.pop(), from.is_empty()) else {
        return Err(Tokens::of(sql).comma());
    };
    merge::delete_from(table, using.unwrap_or_default(), selection, sql)
}

/// The column an assignment sets. A qualifier must name the table.
pub(crate) fn assigned(
    target: &AssignmentTarget,
    qualifier: &Ident,
    sql: &str,
) -> SfResult<String> {
    let AssignmentTarget::ColumnName(name) = target else {
        return Err(Tokens::of(sql).assigned_tuple());
    };
    let idents: Option<Vec<&Ident>> = name.0.iter().map(ObjectNamePart::as_ident).collect();
    match idents.as_deref() {
        Some([column]) => Ok(canon(column)),
        Some([table, column]) if canon(table) == canon(qualifier) => Ok(canon(column)),
        Some([table, column]) => Err(SfError::new(
            "000904",
            "42000",
            format!(
                "SQL compilation error: error line 0 at position 0\ninvalid identifier '{}.{}'",
                canon(table),
                canon(column)
            ),
        )),
        // Snowflake reads one dot here.
        Some([_, table, ..]) => Err(Tokens::of(sql).unexpected_from(table.span.end)),
        _ => Err(SfError::not_supported(format!(
            "UPDATE ... SET of '{name}'"
        ))),
    }
}

/// `UPDATE t SET c = expr [, …] [WHERE …]`.
pub(crate) fn update(update: Update, sql: &str) -> SfResult<Compiled> {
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
    if !order_by.is_empty() || limit.is_some() {
        return Err(Tokens::of(sql).order_or_limit());
    }
    if returning.is_some() {
        return Err(Tokens::of(sql).clause(&["RETURNING"]));
    }
    if output.is_some()
        || or.is_some()
        || on_cluster.is_some()
        || settings.is_some()
        || !optimizer_hints.is_empty()
    {
        return Err(SfError::not_supported(
            "UPDATE with anything but SET and WHERE",
        ));
    }
    let sources = match from {
        None => Vec::new(),
        Some(UpdateTableFromKind::AfterSet(from)) => from,
        Some(UpdateTableFromKind::BeforeSet(_)) => {
            return Err(SfError::not_supported("UPDATE ... FROM before SET"));
        }
    };
    merge::update_table(table, assignments, sources, selection, sql)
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
    use crate::{Merge, MergeClause, MergeStatement, compile};

    fn changed(sql: &str) -> Merge {
        match compile(sql).unwrap() {
            Compiled::Merge(merge) => *merge,
            other => panic!("{sql}: {other:?}"),
        }
    }

    /// The part of the source that finds the changed rows.
    fn found(sql: &str) -> String {
        let source = changed(sql).source.render(&|name| name.clone());
        let (_, rest) = source.split_once("LEFT JOIN (").unwrap();
        rest.split_once(r#") AS "__SNOWMOCK_NEW" ON"#)
            .unwrap()
            .0
            .to_string()
    }

    #[test]
    fn delete_reads_all_rows_and_finds_those_that_go() {
        let merge = changed("delete from raw.t where a > 1 or \"b\" is null");
        assert_eq!(merge.statement, MergeStatement::Delete);
        assert_eq!(merge.table, ObjName(vec!["RAW".into(), "T".into()]));
        assert_eq!(merge.clauses, [MergeClause::Delete]);
        assert_eq!(
            merge.source.render(&|name| name.clone()),
            concat!(
                r#"SELECT "__SNOWMOCK_ALL".*, "__SNOWMOCK_NEW"."__SNOWMOCK_SOURCE" AS "__SNOWMOCK_SOURCE", "#,
                r#"snowmock_case(CASE WHEN "__SNOWMOCK_NEW"."__SNOWMOCK_SOURCE" THEN 0 END) AS "__SNOWMOCK_CLAUSE" "#,
                r#"FROM "__SNOWMOCK_TARGET" AS "__SNOWMOCK_ALL" LEFT JOIN ("#,
                r#"SELECT "T"."__SNOWMOCK_ROW" AS "__SNOWMOCK_MATCH", true AS "__SNOWMOCK_SOURCE" "#,
                r#"FROM "__SNOWMOCK_TARGET" AS "T" WHERE ("A" > 1 OR "b" IS NULL)) AS "__SNOWMOCK_NEW" "#,
                r#"ON "__SNOWMOCK_ALL"."__SNOWMOCK_ROW" = "__SNOWMOCK_NEW"."__SNOWMOCK_MATCH""#
            )
        );
        // No WHERE matches every row, and an alias names the rows.
        assert!(found("delete from t").ends_with(r#"FROM "__SNOWMOCK_TARGET" AS "T""#));
        assert!(
            found("delete from t as x where x.a = 1")
                .ends_with(r#"FROM "__SNOWMOCK_TARGET" AS "X" WHERE ("X"."A" = 1)"#)
        );
        // So does the whole name of a table without an alias.
        assert!(
            found("delete from d.s.t where d.s.t.a = 1 and a in (select d.s.t.a from d.s.t)")
                .ends_with(
                    r#"WHERE ("T"."A" = 1 AND "A" IN (SELECT "D"."S"."T"."A" AS "A" FROM "D"."S"."T"))"#
                )
        );
    }

    #[test]
    fn update_computes_new_values_for_the_matched_rows_only() {
        let sql = "update t set a = a + 1, \"b\" = upper(t.c), d = default where c like 'x%'";
        let merge = changed(sql);
        assert_eq!(merge.statement, MergeStatement::Update);
        assert_eq!(
            merge.clauses,
            [MergeClause::Update {
                columns: vec!["A".into(), "b".into(), "D".into()],
                given: vec![true, true, false]
            }]
        );
        assert_eq!(
            found(sql),
            concat!(
                r#"SELECT "T"."__SNOWMOCK_ROW" AS "__SNOWMOCK_MATCH", true AS "__SNOWMOCK_SOURCE", "#,
                r#"("A" + 1) AS "__SNOWMOCK_NEW_0", (upper("T"."C")) AS "__SNOWMOCK_NEW_1" "#,
                r#"FROM "__SNOWMOCK_TARGET" AS "T" WHERE ("C" LIKE 'x%')"#
            )
        );
        // The alias names the rows, also in a qualified target.
        let merge = changed("update s.t x set x.a = x.b");
        assert!(matches!(&merge.clauses[..],
            [MergeClause::Update { columns, .. }] if columns == &["A"]));
        assert_eq!(compile("update t set u.a = 1").unwrap_err().code, "000904");
    }

    #[test]
    fn sources_are_joined_as_they_are_written() {
        assert!(
            found("update t set a = x from u, v left join w on v.k = w.k where t.k = u.k")
                .ends_with(concat!(
                    r#"FROM "__SNOWMOCK_TARGET" AS "T", "U", "V" LEFT JOIN "W" ON "V"."K" = "W"."K" "#,
                    r#"WHERE ("T"."K" = "U"."K")"#
                ))
        );
        assert!(
            found("delete from t using (select 1 id) s, t other where t.id = s.id").contains(
                r#"FROM "__SNOWMOCK_TARGET" AS "T", (SELECT snowmock_digits(1, 1) AS "ID") "S", "T" "OTHER""#
            )
        );
        for (sql, name) in [
            ("delete from t using t", "T"),
            ("delete from t using u t", "T"),
            ("update t set a = 1 from u, v u", "U"),
            ("update t set a = 1 from u join s.u on u.a = 1", "U"),
        ] {
            let error = compile(sql).unwrap_err();
            assert_eq!(error.code, "002027", "{sql}");
            assert!(error.message.ends_with(&format!("alias '{name}'")), "{sql}");
        }
    }

    #[test]
    fn placeholders_keep_the_order_of_the_statement() {
        let bound = changed("update t set a = ?, b = ? from (select ? k) s where c = ?")
            .source
            .bind(&|position, _| Ok(crate::BindLiteral::Number(position.to_string())))
            .unwrap()
            .render(&|name| name.clone());
        for part in [
            r#"(1) AS "__SNOWMOCK_NEW_0""#,
            r#"(2) AS "__SNOWMOCK_NEW_1""#,
            r#"SELECT 3 AS "K""#,
            r#"("C" = 4)"#,
        ] {
            assert!(bound.contains(part), "{part}: {bound}");
        }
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
            ("truncate table t, u", "several tables"),
            ("delete from t at (offset => -60) where a = 1", ""),
            ("update t join u on t.k = u.k set t.a = 1", "join"),
            ("update t from u set a = 1", "before SET"),
        ] {
            let err = compile(sql).unwrap_err();
            assert_eq!(err.code, "SNOWMOCK-0001", "{sql}: {}", err.message);
            assert!(err.message.contains(what), "{sql}: {}", err.message);
        }
    }

    #[test]
    fn a_window_function_in_a_condition_is_an_error() {
        for (sql, code) in [
            ("update t set n = sum(n) over ()", "090026"),
            (
                "update t set n = 1 where row_number() over (order by n) = 1",
                "090026",
            ),
            ("delete from t where rank() over (order by n) = 1", "002063"),
        ] {
            assert_eq!(compile(sql).unwrap_err().code, code, "{sql}");
        }
        assert_eq!(
            compile("delete from t where rank() over (partition by a order by n desc) = 1")
                .unwrap_err()
                .message,
            "SQL compilation error:\nWindow function [RANK() OVER (PARTITION BY T.A ORDER BY T.N DESC NULLS FIRST)] \
             appears outside of SELECT, QUALIFY, and ORDER BY clauses."
        );
    }
}
