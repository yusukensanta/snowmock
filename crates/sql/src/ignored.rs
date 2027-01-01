//! Clauses that the parser reads and the engine then drops.
//!
//! The engine plans a statement from the parser's tree and looks only at the fields it
//! knows. A clause in any other field would change nothing: `t SAMPLE (0)` would return
//! every row and `t AT(OFFSET => -3600)` the current table, without an error (#354). So
//! each such clause is refused here, before the statement goes anywhere.
//!
//! The patterns for `Query`, `Select`, `Join` and the three table factors that the engine
//! plans (a table, a subquery, a function) name all their fields, without `..`. A new
//! version of the parser that adds a field to one of them then fails to compile here, and
//! whoever updates it has to decide whether the engine applies the field. Other types
//! aren't covered: the types of an alias's columns (`t AS x (a INT)`) are still dropped.

use std::ops::ControlFlow;

use crate::walk::Visit;
use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{
    DuplicateTreatment, Expr, FromTable, FunctionArg, FunctionArgExpr, FunctionArguments, Join,
    LimitClause, LockType, ObjectNamePart, OffsetRows, Query, Select, SetExpr, SetOperator,
    SetQuantifier, Statement, TableFactor, TableVersion, Visitor,
};

use crate::query::{canon_ident, refers_to};
use crate::time_travel;

/// Fails if `tree`, a statement or a query, holds a clause at any depth that the engine
/// would drop.
///
/// # Errors
/// - `000002` / `0A000` for `FOR UPDATE`, `EXCEPT ALL` and `INTERSECT ALL`, as on Snowflake.
/// - `SNOWMOCK-0001` / `0A000` for every other such clause.
pub(crate) fn check(tree: &impl Visit) -> SfResult<()> {
    match tree.visit(&mut Ignored) {
        ControlFlow::Break(error) => Err(error),
        ControlFlow::Continue(()) => Ok(()),
    }
}

struct Ignored;

fn refuse(clause: &str) -> ControlFlow<SfError> {
    ControlFlow::Break(SfError::not_supported(clause))
}

/// `001003` for a word that Snowflake's grammar has no place for.
fn syntax_error(word: &str) -> ControlFlow<SfError> {
    ControlFlow::Break(SfError::new(
        "001003",
        "42000",
        format!("SQL compilation error:\nsyntax error unexpected '{word}'."),
    ))
}

/// Refuses `ALL` after anything but `UNION`, as Snowflake does: the engine
/// doesn't count the duplicates there, and gave wrong rows.
fn set_all(body: &SetExpr) -> ControlFlow<SfError> {
    let SetExpr::SetOperation {
        op,
        set_quantifier,
        left,
        right,
    } = body
    else {
        return ControlFlow::Continue(());
    };
    set_all(left)?;
    set_all(right)?;
    // Snowflake's grammar has `DISTINCT` and `BY NAME` after `UNION` only.
    if *op != SetOperator::Union {
        match set_quantifier {
            SetQuantifier::Distinct => return syntax_error("DISTINCT"),
            SetQuantifier::ByName | SetQuantifier::DistinctByName => return syntax_error("BY"),
            _ => {}
        }
    }
    let shown = match op {
        SetOperator::Union => return ControlFlow::Continue(()),
        SetOperator::Except | SetOperator::Minus => "MINUS ALL",
        SetOperator::Intersect => "INTERSECT ALL",
    };
    if !matches!(
        set_quantifier,
        SetQuantifier::All | SetQuantifier::AllByName
    ) {
        return ControlFlow::Continue(());
    }
    ControlFlow::Break(SfError::new(
        "000002",
        "0A000",
        format!("Unsupported feature '{shown}'."),
    ))
}

/// Whether `query` or a branch of its set operations has a `FETCH`.
fn fetches(query: &Query) -> bool {
    fn branches(body: &SetExpr) -> bool {
        match body {
            SetExpr::SetOperation { left, right, .. } => branches(left) || branches(right),
            SetExpr::Query(query) => fetches(query),
            _ => false,
        }
    }
    query.fetch.is_some() || branches(&query.body)
}

/// Refuses a `GLOBAL` before one of `joins`, which the engine doesn't read.
fn global_join(joins: &[Join]) -> ControlFlow<SfError> {
    for join in joins {
        let Join {
            relation: _,
            global,
            join_operator: _,
        } = join;
        if *global {
            return refuse("GLOBAL before a join");
        }
    }
    ControlFlow::Continue(())
}

/// Fails for a `SAMPLE` of the table that a statement changes, which would
/// change all rows. Snowflake's grammar has none there.
fn sampled_target(target: &TableFactor) -> ControlFlow<SfError> {
    if crate::sample::is_in(target) {
        return ControlFlow::Break(SfError::new(
            "001003",
            "42000",
            "SQL compilation error:\nsyntax error unexpected 'sample'.",
        ));
    }
    ControlFlow::Continue(())
}

impl Visitor for Ignored {
    type Break = SfError;

    fn pre_visit_statement(&mut self, statement: &Statement) -> ControlFlow<SfError> {
        match statement {
            Statement::Update(update) => sampled_target(&update.table.relation),
            Statement::Delete(delete) => {
                let (FromTable::WithFromKeyword(from) | FromTable::WithoutKeyword(from)) =
                    &delete.from;
                from.iter()
                    .try_for_each(|table| sampled_target(&table.relation))
            }
            Statement::Merge(merge) => sampled_target(&merge.table),
            _ => ControlFlow::Continue(()),
        }
    }

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<SfError> {
        let Query {
            with,
            body,
            order_by: _,
            limit_clause,
            // The engine refuses it.
            fetch,
            locks,
            for_clause,
            settings,
            format_clause,
            pipe_operators: _,
        } = query;
        set_all(body)?;
        // Snowflake has an `OFFSET` only beside a `LIMIT` or a `FETCH`.
        if let Some(LimitClause::LimitOffset {
            limit: None,
            offset: Some(_),
            ..
        }) = limit_clause
            && fetch.is_none()
            // After the rows of an `INSERT`, the error has its place (#764).
            && !matches!(body.as_ref(), SetExpr::Values(_))
        {
            return syntax_error("<EOF>");
        }
        // And `ROWS` with a `FETCH` only (recorded 2026-12-26).
        if let Some(LimitClause::LimitOffset {
            limit: Some(_),
            offset: Some(offset),
            ..
        }) = limit_clause
            && offset.rows != OffsetRows::None
            && fetch.is_none()
        {
            return syntax_error("rows");
        }
        // After the syntax errors above, which come first.
        if let Err(error) = crate::row_counts::check(query) {
            return ControlFlow::Break(error);
        }
        // The engine drops the `FETCH` of a recursive CTE, and Snowflake has no
        // limit in a recursive term.
        for cte in with.iter().flat_map(|with| &with.cte_tables) {
            let mut name = cte.alias.name.clone();
            canon_ident(&mut name);
            if refers_to(&cte.query, &name) && fetches(&cte.query) {
                return refuse("FETCH in a recursive CTE");
            }
        }
        if let Some(lock) = locks.first() {
            return match lock.lock_type {
                LockType::Update => ControlFlow::Break(SfError::new(
                    "000002",
                    "0A000",
                    "Unsupported feature 'FOR UPDATE clause'.",
                )),
                LockType::Share => refuse("FOR SHARE"),
            };
        }
        if for_clause.is_some() {
            return refuse("FOR XML, FOR JSON and FOR BROWSE");
        }
        if settings.is_some() {
            return refuse("SETTINGS");
        }
        if format_clause.is_some() {
            return refuse("FORMAT");
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<SfError> {
        // `TRIM(<text>, <characters>)` is all Snowflake has (recorded 2026-12-26).
        if let Expr::Trim {
            trim_where,
            trim_what,
            ..
        } = expr
            && (trim_where.is_some() || trim_what.is_some())
        {
            return ControlFlow::Break(SfError::new(
                "001003",
                "42000",
                "SQL compilation error:\nsyntax error: TRIM takes no FROM, BOTH, LEADING or TRAILING",
            ));
        }
        // Snowflake counts the rows without a NULL (recorded 2026-12-26), the
        // engine those of a subquery with one too.
        if let Expr::Function(function) = expr
            && let FunctionArguments::List(list) = &function.args
            && function.name.to_string().eq_ignore_ascii_case("count")
            && list.args.iter().any(|arg| {
                matches!(
                    arg,
                    FunctionArg::Unnamed(FunctionArgExpr::QualifiedWildcard(_))
                )
            })
        {
            return refuse("COUNT(<name>.*)");
        }
        // The engine counted 1 for this. The name can be quoted.
        if let Expr::Function(function) = expr
            && let FunctionArguments::List(list) = &function.args
            && let [ObjectNamePart::Identifier(name)] = function.name.0.as_slice()
            && name.value.eq_ignore_ascii_case("count")
            && list.duplicate_treatment == Some(DuplicateTreatment::Distinct)
            && list
                .args
                .iter()
                .any(|arg| matches!(arg, FunctionArg::Unnamed(FunctionArgExpr::Wildcard)))
        {
            return ControlFlow::Break(SfError::new(
                "000002",
                "0A000",
                "Unsupported feature 'TOK_STAR'.",
            ));
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, select: &Select) -> ControlFlow<SfError> {
        let Select {
            select_token: _,
            // A hint never changes a result.
            optimizer_hints: _,
            distinct: _,
            select_modifiers,
            // The engine refuses `TOP`, wherever it stands.
            top: _,
            top_before_distinct: _,
            projection: _,
            exclude,
            into,
            from,
            // The engine refuses `lateral_views`, `cluster_by` and `sort_by`, and a
            // `distribute_by` only repartitions.
            lateral_views: _,
            prewhere,
            selection: _,
            connect_by,
            group_by: _,
            cluster_by: _,
            distribute_by: _,
            sort_by: _,
            having: _,
            named_window,
            qualify: _,
            // Whether `FROM` comes first changes no result.
            window_before_qualify: _,
            value_table_mode,
            flavor: _,
        } = select;
        if select_modifiers.is_some() {
            return refuse("a modifier such as HIGH_PRIORITY or SQL_NO_CACHE after SELECT");
        }
        if exclude.is_some() {
            return refuse("EXCLUDE after the select list");
        }
        if into.is_some() {
            return refuse("SELECT … INTO");
        }
        if prewhere.is_some() {
            return refuse("PREWHERE");
        }
        if !connect_by.is_empty() {
            return refuse("CONNECT BY");
        }
        if let Some(window) = named_window.first() {
            // Snowflake's grammar has no `WINDOW` (recorded 2026-12-26).
            return ControlFlow::Break(SfError::new(
                "001003",
                "42000",
                format!(
                    "SQL compilation error:\nsyntax error unexpected '{}'.",
                    window.0
                ),
            ));
        }
        if value_table_mode.is_some() {
            return refuse("SELECT AS STRUCT and SELECT AS VALUE");
        }
        for table in from {
            global_join(&table.joins)?;
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<SfError> {
        match factor {
            TableFactor::Table {
                name: _,
                alias: _,
                args: _,
                with_hints,
                version,
                with_ordinality,
                partitions,
                json_path,
                sample: _,
                index_directives,
                inheritance,
            } => {
                if let Some(version) = version {
                    if let TableVersion::Function(clause) = version
                        && let Some(word) = time_travel::malformed(clause)
                    {
                        return ControlFlow::Break(SfError::new(
                            "001003",
                            "42000",
                            format!("SQL compilation error:\nsyntax error: unexpected '{word}'"),
                        ));
                    }
                    return refuse(match version {
                        TableVersion::Changes { .. } => "the CHANGES clause",
                        TableVersion::Function(_) => "Time Travel (AT and BEFORE)",
                        TableVersion::ForSystemTimeAsOf(_)
                        | TableVersion::TimestampAsOf(_)
                        | TableVersion::VersionAsOf(_) => "reading a table AS OF a version",
                    });
                }
                if !with_hints.is_empty() {
                    return refuse("WITH (<hint>) after a table");
                }
                if *with_ordinality {
                    return refuse("WITH ORDINALITY");
                }
                if !partitions.is_empty() {
                    return refuse("PARTITION (…) after a table");
                }
                if json_path.is_some() {
                    return refuse("a path after a table name");
                }
                if !index_directives.is_empty() {
                    return refuse("USE, IGNORE and FORCE INDEX");
                }
                if inheritance.is_some() {
                    return refuse("ONLY before a table and * after it");
                }
            }
            TableFactor::Function {
                // The engine reads its arguments against the outer query either way.
                lateral: _,
                name: _,
                args: _,
                with_ordinality,
                alias: _,
            } => {
                if *with_ordinality {
                    return refuse("WITH ORDINALITY");
                }
            }
            TableFactor::NestedJoin {
                table_with_joins,
                alias: _,
            } => global_join(&table_with_joins.joins)?,
            // `sample.rs` writes the `SAMPLE` of a subquery into the query. The engine
            // plans every field of the others, or refuses the whole factor.
            TableFactor::Derived {
                lateral: _,
                subquery: _,
                alias: _,
                sample: _,
            }
            | TableFactor::TableFunction { .. }
            | TableFactor::UNNEST { .. }
            | TableFactor::JsonTable { .. }
            | TableFactor::OpenJsonTable { .. }
            | TableFactor::Pivot { .. }
            | TableFactor::Unpivot { .. }
            | TableFactor::UnpivotExpr { .. }
            | TableFactor::MatchRecognize { .. }
            | TableFactor::XmlTable { .. }
            | TableFactor::SemanticView { .. } => {}
        }
        ControlFlow::Continue(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use crate::compile;

    fn error(sql: &str) -> (String, String, String) {
        match compile(sql) {
            Ok(compiled) => panic!("{sql}: compiled to {compiled:?}"),
            Err(e) => (e.code, e.sqlstate, e.message),
        }
    }

    #[test]
    fn for_update_fails_as_on_snowflake() {
        // Recorded in #354.
        for sql in [
            "select id from t for update",
            "select id from (select id from t for update)",
            "select id from t where id in (select id from t for update)",
            "with c as (select id from t for update) select * from c",
            "insert into u select id from t for update",
        ] {
            let (code, state, message) = error(sql);
            assert_eq!(
                (code.as_str(), state.as_str()),
                ("000002", "0A000"),
                "{sql}"
            );
            assert_eq!(message, "Unsupported feature 'FOR UPDATE clause'.", "{sql}");
        }
    }

    #[test]
    fn clauses_that_the_engine_would_drop_are_refused() {
        for (sql, clause) in [
            ("select count(*) from t at(offset => -3600)", "Time Travel"),
            ("select count(t.*) from t", "COUNT(<name>.*)"),
            (
                "select Count(distinct x.*) from (select * from t) x",
                "COUNT(<name>.*)",
            ),
            (
                "select count(*) from t at(timestamp => '2001-01-01'::timestamp)",
                "Time Travel",
            ),
            (
                "select count(*) from t before(statement => '01b1c1c1-0000-0000-0000-000000000000')",
                "Time Travel",
            ),
            (
                "select count(*) from t changes(information => default) at(offset => -1)",
                "CHANGES",
            ),
            ("select id from t for share", "FOR SHARE"),
            (
                "select count(*) from t x global join u on x.id = u.id",
                "GLOBAL",
            ),
            (
                "select count(*) from (t x global join u on x.id = u.id)",
                "GLOBAL",
            ),
            ("select id into x from t", "INTO"),
            ("select id from t with (nolock)", "hint"),
            ("select id from t for json auto", "FOR JSON"),
            // In the source of an INSERT and below other statements too.
            (
                "insert into u select id from t at(offset => -1)",
                "Time Travel",
            ),
        ] {
            let (code, state, message) = error(sql);
            assert_eq!(
                (code.as_str(), state.as_str()),
                ("SNOWMOCK-0001", "0A000"),
                "{sql}: {message}"
            );
            assert!(message.contains(clause), "{sql}: {message}");
        }
    }

    #[test]
    fn a_statement_cannot_sample_the_table_it_changes() {
        for sql in [
            "delete from t sample (0)",
            "update t sample (0) set id = 1",
            "merge into t sample (0) using u on t.id = u.id when matched then delete",
        ] {
            assert_eq!(error(sql).0, "001003", "{sql}");
        }
    }

    #[test]
    fn statements_without_such_a_clause_still_compile() {
        for sql in [
            "select id from t",
            "select t.id from t as x join u on x.id = u.id where x.id > 1 order by 1 limit 2",
            "select id from (select id from t) as d",
            "with c as (select id from t) select * from c",
            "select id from t qualify row_number() over (order by id) = 1",
            "insert into u select id from t",
            "select 1",
        ] {
            assert!(compile(sql).is_ok(), "{sql}");
        }
    }
}
