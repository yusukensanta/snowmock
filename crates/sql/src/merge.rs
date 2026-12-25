//! `MERGE INTO t USING s ON … WHEN [NOT] MATCHED [AND …] THEN …`.
//!
//! Like `DELETE` and `UPDATE` (`dml.rs`), a `MERGE` writes the table's next
//! version, and what the engine needs for that is a query. This module writes
//! it: a full outer join of the target with the source, so that it has a row
//! for every pair that the `ON` condition joins, for every target row without
//! a source row and for every source row without a target row. It gives, in
//! order:
//!
//! 1. the target's columns;
//! 2. `__SNOWMOCK_ROW`, the number of the target row, NULL where the source
//!    row found none. The engine tells with it which joined rows are one
//!    target row;
//! 3. `__SNOWMOCK_SOURCE`, true where there is a source row, else NULL;
//! 4. `__SNOWMOCK_CLAUSE`, the index of the first `WHEN` clause of the row's
//!    kind (matched, not matched) whose condition holds, else NULL;
//! 5. one column per value of the clauses, in the order of the statement:
//!    an `UPDATE`'s new values and an `INSERT`'s values.
//!
//! An `UPDATE`'s value is computed only for the rows that its clause takes.
//! A `WHEN NOT MATCHED` clause reads the source alone: a name that both
//! sides have is the source's there. So its condition and its values are
//! computed in the subquery that reads the source, for every source row
//! whose condition holds, matched or not.
//!
//! The statement's expressions are used more than once (a clause's condition
//! guards each of its values), so every `?` first gets the position it has in
//! the statement and is written `:n`.

use std::fmt::Write as _;
use std::ops::ControlFlow;

use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{
    Assignment, Expr, Ident, Merge as ParsedMerge, MergeAction, MergeClause as ParsedClause,
    MergeClauseKind, MergeInsertExpr, MergeInsertKind, MergeUpdateExpr, MergeUpdateKind,
    ObjectNamePart, Query, SetExpr, Statement, TableAlias, TableFactor, TableWithJoins,
    UpdateTableFromKind, Value as AstValue, Visit, VisitMut, VisitorMut, visit_expressions_mut,
};

use crate::names::{ObjName, canon, obj_name};
use crate::placeholder::Positions;
use crate::{Compiled, SqlQuery, dml, limits};

/// The alias of a source that has none of its own (a subquery).
const USING: &str = "__SNOWMOCK_USING";
/// What an expression of the statement stands in for in the template, and a number.
const SLOT: &str = "__SNOWMOCK_E_";

/// What one `WHEN` clause does, and which of the source's value columns are its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeClause {
    /// `WHEN MATCHED … THEN UPDATE SET`: the assigned columns, canonical, in
    /// order. The source has one value column for each.
    Update(Vec<String>),
    /// `WHEN MATCHED … THEN DELETE`. No value column.
    Delete,
    /// `WHEN NOT MATCHED … THEN INSERT [(columns)] VALUES (…)`.
    Insert {
        /// The named columns, canonical; empty means all, in table order.
        columns: Vec<String>,
        /// For each value, whether it is an expression (and has a value
        /// column in the source) or the keyword `DEFAULT` (and has none).
        given: Vec<bool>,
    },
}

/// The statement a [`Merge`] was written as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeStatement {
    /// `MERGE`.
    Merge,
    /// `UPDATE … FROM`: one clause, which updates the matched rows.
    Update,
    /// `DELETE … USING`: one clause, which deletes the matched rows.
    Delete,
}

impl MergeStatement {
    /// The statement's first word.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Merge => "MERGE",
            Self::Update => "UPDATE",
            Self::Delete => "DELETE",
        }
    }

    /// The statement in an error message.
    fn described(self) -> &'static str {
        match self {
            Self::Merge => "a MERGE",
            Self::Update => "an UPDATE ... FROM",
            Self::Delete => "a DELETE ... USING",
        }
    }
}

/// A compiled `MERGE`, or an `UPDATE … FROM` or a `DELETE … USING`, which
/// join their table with a source in the same way.
#[derive(Debug, Clone, PartialEq)]
pub struct Merge {
    /// How the statement was written.
    pub statement: MergeStatement,
    /// The table to change.
    pub table: ObjName,
    /// The `WHEN` clauses, in order.
    pub clauses: Vec<MergeClause>,
    /// The joined rows, and what happens to each (see the module).
    pub source: SqlQuery,
}

fn broken() -> SfError {
    SfError::internal("the MERGE source template has another shape")
}

/// The expressions of the statement that the template has a slot for.
#[derive(Default)]
struct Slots(Vec<Option<Expr>>);

impl Slots {
    /// The text that stands for `expr` in the template.
    fn slot(&mut self, expr: Expr) -> String {
        self.0.push(Some(expr));
        format!("(\"{SLOT}{}\")", self.0.len() - 1)
    }
}

impl VisitorMut for Slots {
    type Break = ();

    // After its operands, so that what is put in isn't searched for slots.
    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        if let Expr::Identifier(Ident {
            value,
            quote_style: Some('"'),
            ..
        }) = expr
            && let Some(n) = value
                .strip_prefix(SLOT)
                .and_then(|n| n.parse::<usize>().ok())
            && let Some(filled) = self.0.get_mut(n).and_then(Option::take)
        {
            *expr = filled;
        }
        ControlFlow::Continue(())
    }
}

/// Gives every `?` its position as `:n`, in the order of the statement.
pub(crate) fn number_placeholders(statement: &mut impl VisitMut) {
    let mut positions = Positions::new();
    let _ = visit_expressions_mut(statement, |e| {
        if let Expr::Value(v) = e
            && let AstValue::Placeholder(p) = &mut v.value
            && p == "?"
            && let Some(n) = positions.position(p)
        {
            *p = format!(":{n}");
        }
        ControlFlow::<()>::Continue(())
    });
}

/// The name the source's columns are qualified with.
fn source_qualifier(source: &TableFactor, statement: &str) -> SfResult<Ident> {
    match source {
        TableFactor::Table {
            alias: Some(TableAlias { name, .. }),
            ..
        }
        | TableFactor::Derived {
            alias: Some(TableAlias { name, .. }),
            ..
        } => Ok(name.clone()),
        TableFactor::Table {
            name, alias: None, ..
        } => match name.0.last() {
            Some(ObjectNamePart::Identifier(last)) => Ok(last.clone()),
            _ => Err(SfError::not_supported(format!("name '{name}'"))),
        },
        TableFactor::Derived { alias: None, .. } => Ok(Ident::with_quote('"', USING)),
        other => Err(SfError::not_supported(format!(
            "{statement} with a source that is neither a table nor a subquery ('{other}')"
        ))),
    }
}

/// Whether a condition or a value has a window function of its own. One
/// inside a subquery is computed over the subquery's rows, and doesn't count.
pub(crate) fn has_window(tree: &impl Visit) -> bool {
    struct Windows(usize);
    impl sqlparser::ast::Visitor for Windows {
        type Break = ();
        fn pre_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
            self.0 += 1;
            ControlFlow::Continue(())
        }
        fn post_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
            self.0 -= 1;
            ControlFlow::Continue(())
        }
        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            match expr {
                Expr::Function(function) if self.0 == 0 && function.over.is_some() => {
                    ControlFlow::Break(())
                }
                _ => ControlFlow::Continue(()),
            }
        }
    }
    tree.visit(&mut Windows(0)).is_break()
}

/// Whether an expression has a subquery.
fn has_query(expr: &Expr) -> bool {
    struct Queries;
    impl sqlparser::ast::Visitor for Queries {
        type Break = ();
        fn pre_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
            ControlFlow::Break(())
        }
    }
    expr.visit(&mut Queries).is_break()
}

/// One clause as the template needs it.
struct Clause {
    /// `WHEN MATCHED`, as opposed to `WHEN NOT MATCHED`.
    matched: bool,
    /// `AND …`.
    condition: Option<Expr>,
    /// What it does.
    action: MergeClause,
    /// Its value expressions, in order.
    values: Vec<Expr>,
}

/// `UPDATE SET a = …[, …]` of a `WHEN MATCHED` clause.
fn update(update: MergeUpdateExpr, target: &Ident) -> SfResult<(MergeClause, Vec<Expr>)> {
    let MergeUpdateExpr {
        update_token: _,
        kind,
        update_predicate,
        delete_predicate,
    } = update;
    let MergeUpdateKind::Set(assignments) = kind else {
        return Err(SfError::not_supported("MERGE ... UPDATE SET *"));
    };
    if update_predicate.is_some() || delete_predicate.is_some() {
        return Err(SfError::not_supported("MERGE ... UPDATE ... WHERE"));
    }
    set(assignments, target)
}

/// The columns `SET` assigns, and their new values.
fn set(assignments: Vec<Assignment>, target: &Ident) -> SfResult<(MergeClause, Vec<Expr>)> {
    let mut columns = Vec::with_capacity(assignments.len());
    let mut values = Vec::with_capacity(assignments.len());
    for Assignment {
        target: column,
        value,
    } in assignments
    {
        columns.push(dml::assigned(&column, target)?);
        values.push(value);
    }
    Ok((MergeClause::Update(columns), values))
}

/// Whether a value of an `INSERT` is the keyword `DEFAULT`.
fn is_default(expr: &Expr) -> bool {
    matches!(expr, Expr::Identifier(Ident { value, quote_style: None, .. })
        if value.eq_ignore_ascii_case("DEFAULT"))
}

/// `INSERT [(a, …)] VALUES (…)` of a `WHEN NOT MATCHED` clause.
fn insert(insert: MergeInsertExpr) -> SfResult<(MergeClause, Vec<Expr>)> {
    let MergeInsertExpr {
        insert_token: _,
        columns,
        kind_token: _,
        kind,
        insert_predicate,
    } = insert;
    let MergeInsertKind::Values(values) = kind else {
        return Err(SfError::not_supported(
            "MERGE ... INSERT without VALUES (...)",
        ));
    };
    let mut rows = values.rows;
    let (Some(row), true, false, None) = (
        rows.pop(),
        rows.is_empty(),
        values.explicit_row,
        insert_predicate,
    ) else {
        return Err(SfError::not_supported(
            "MERGE ... INSERT with anything but one VALUES (...) list",
        ));
    };
    let columns = columns
        .iter()
        .map(|c| obj_name(c, 1).map(|n| n.last().to_string()))
        .collect::<SfResult<Vec<_>>>()?;
    let given: Vec<bool> = row.iter().map(|v| !is_default(v)).collect();
    let values = row.content.into_iter().filter(|v| !is_default(v)).collect();
    Ok((MergeClause::Insert { columns, given }, values))
}

/// One `WHEN` clause.
fn clause(parsed: ParsedClause, target: &Ident) -> SfResult<Clause> {
    let ParsedClause {
        when_token: _,
        clause_kind,
        predicate,
        action,
    } = parsed;
    let matched = match clause_kind {
        MergeClauseKind::Matched => true,
        MergeClauseKind::NotMatched => false,
        MergeClauseKind::NotMatchedByTarget | MergeClauseKind::NotMatchedBySource => {
            return Err(SfError::not_supported(format!(
                "MERGE ... WHEN {clause_kind}"
            )));
        }
    };
    let (action, values) = match (matched, action) {
        (true, MergeAction::Update(set)) => update(set, target)?,
        (true, MergeAction::Delete { .. }) => (MergeClause::Delete, Vec::new()),
        (false, MergeAction::Insert(values)) => insert(values)?,
        (_, action) => {
            return Err(SfError::not_supported(format!(
                "MERGE ... WHEN {clause_kind} THEN {action}"
            )));
        }
    };
    Ok(Clause {
        matched,
        condition: predicate,
        action,
        values,
    })
}

/// The clauses of a statement. A clause without a condition takes every row
/// of its kind, so no clause of that kind may follow it.
fn clauses(parsed: Vec<ParsedClause>, target: &Ident) -> SfResult<Vec<Clause>> {
    if parsed.is_empty() {
        return Err(SfError::not_supported("MERGE without a WHEN clause"));
    }
    let clauses = parsed
        .into_iter()
        .map(|c| clause(c, target))
        .collect::<SfResult<Vec<_>>>()?;
    for (n, clause) in clauses.iter().enumerate() {
        if clause.condition.is_none()
            && clauses[n + 1..].iter().any(|c| c.matched == clause.matched)
        {
            return Err(SfError::not_supported(format!(
                "MERGE with a WHEN {}MATCHED clause after one of that kind without a condition",
                if clause.matched { "" } else { "NOT " }
            )));
        }
    }
    Ok(clauses)
}

/// The index of the first clause of one kind (`WHEN MATCHED`, or `WHEN NOT
/// MATCHED`) whose condition holds, as template text.
fn first(clauses: &[Clause], matched: bool, slots: &mut Slots) -> String {
    let mut arms = String::new();
    for (n, clause) in clauses.iter().enumerate() {
        if clause.matched != matched {
            continue;
        }
        let condition = clause
            .condition
            .clone()
            .map_or_else(|| "TRUE".to_string(), |c| slots.slot(c));
        let _ = write!(arms, " WHEN {condition} THEN {n}");
    }
    if arms.is_empty() {
        "NULL".to_string()
    } else {
        format!("CASE{arms} END")
    }
}

/// The query of the module's description, with the statement's parts in it.
fn joined(
    table: TableFactor,
    source: TableFactor,
    on: Expr,
    clauses: &[Clause],
    qualifiers: (&Ident, &Ident),
) -> SfResult<Query> {
    let (target, using) = qualifiers;
    let mut slots = Slots::default();
    // The clause of a row that has a target row and a source row.
    let update = |slots: &mut Slots| {
        format!(
            "CASE WHEN {target}.\"__SNOWMOCK_ROW\" IS NULL THEN NULL \
             WHEN {using}.\"__SNOWMOCK_SOURCE\" THEN {} END",
            first(clauses, true, slots)
        )
    };
    let mut outer = format!(
        "SELECT {target}.*, {using}.\"__SNOWMOCK_SOURCE\", \
         CASE WHEN {target}.\"__SNOWMOCK_ROW\" IS NULL THEN {using}.\"__SNOWMOCK_INSERT\" \
         ELSE {} END AS \"__SNOWMOCK_CLAUSE\"",
        update(&mut slots)
    );
    let mut inner = format!(
        "SELECT *, TRUE AS \"__SNOWMOCK_SOURCE\", {} AS \"__SNOWMOCK_INSERT\"",
        first(clauses, false, &mut slots)
    );
    let mut column = 0;
    for (n, clause) in clauses.iter().enumerate() {
        for value in &clause.values {
            if clause.matched {
                let taken = update(&mut slots);
                let value = slots.slot(value.clone());
                let _ = write!(
                    outer,
                    ", CASE WHEN {taken} = {n} THEN {value} END AS \"__SNOWMOCK_SET_{column}\""
                );
            } else {
                // An INSERT reads the source only, so its values are computed there.
                let taken = first(clauses, false, &mut slots);
                let value = slots.slot(value.clone());
                let _ = write!(
                    inner,
                    ", CASE WHEN {taken} = {n} THEN {value} END AS \"__SNOWMOCK_SET_{column}\""
                );
                let _ = write!(outer, ", {using}.\"__SNOWMOCK_SET_{column}\"");
            }
            column += 1;
        }
    }
    let text = format!(
        "{outer} FROM (SELECT *, row_number() OVER () AS \"__SNOWMOCK_ROW\" FROM x) AS {target} \
         FULL JOIN ({inner} FROM y) AS {using} ON {}",
        slots.slot(on)
    );
    let Some(Statement::Query(mut query)) = limits::parse(&text)?.pop() else {
        return Err(broken());
    };
    let _ = VisitMut::visit(query.as_mut(), &mut slots);
    let SetExpr::Select(select) = query.body.as_mut() else {
        return Err(broken());
    };
    let [TableWithJoins { relation, joins }] = select.from.as_mut_slice() else {
        return Err(broken());
    };
    let [join] = joins.as_mut_slice() else {
        return Err(broken());
    };
    for (side, factor) in [(relation, table), (&mut join.relation, source)] {
        let TableFactor::Derived { subquery, .. } = side else {
            return Err(broken());
        };
        let SetExpr::Select(inner) = subquery.body.as_mut() else {
            return Err(broken());
        };
        let [from] = inner.from.as_mut_slice() else {
            return Err(broken());
        };
        from.relation = factor;
    }
    Ok(*query)
}

/// The error for a statement that didn't parse, if it is a `MERGE` with
/// `UPDATE ALL BY NAME` or `INSERT ALL BY NAME`: Snowflake has these, the
/// parser doesn't.
pub(crate) fn unparsed(sql: &str) -> Option<SfError> {
    let mut words = sql
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|word| !word.is_empty())
        .map(str::to_ascii_uppercase);
    if words.next()? != "MERGE" {
        return None;
    }
    let words: Vec<String> = words.collect();
    words
        .windows(4)
        .any(|w| matches!(w[0].as_str(), "UPDATE" | "INSERT") && w[1..] == ["ALL", "BY", "NAME"])
        .then(|| SfError::not_supported("MERGE ... ALL BY NAME"))
}

/// The parts of a statement that joins its table with a source.
struct Parts {
    statement: MergeStatement,
    /// The table to change.
    table: TableWithJoins,
    source: TableFactor,
    /// The condition that joins them.
    on: Expr,
}

impl Parts {
    /// The name the target's columns are qualified with.
    fn target(&self) -> SfResult<Ident> {
        dml::target(&self.table, self.statement.name()).map(|(_, qualifier)| qualifier)
    }

    /// The compiled statement, with `clauses`.
    fn compile(self, clauses: Vec<Clause>, sql: &str) -> SfResult<Compiled> {
        let statement = self.statement.name();
        let (name, target) = dml::target(&self.table, statement)?;
        let using = source_qualifier(&self.source, statement)?;
        // Both are written into the template's text.
        if let Some(odd) = [&target, &using]
            .into_iter()
            .find(|q| !matches!(q.quote_style, None | Some('"')))
        {
            return Err(SfError::not_supported(format!(
                "{statement} with the alias {odd}"
            )));
        }
        let windows = clauses
            .iter()
            .flat_map(|c| c.condition.iter().chain(&c.values))
            .any(has_window);
        if windows || has_window(&self.on) {
            // It would be computed over all joined rows, not those of its clause.
            return Err(SfError::not_supported(format!(
                "a window function in {}",
                self.statement.described()
            )));
        }
        // The template writes a condition more than once, and each copy would
        // take a value of its own. `t.nextval` can also be a column.
        let sequence = clauses
            .iter()
            .filter_map(|c| c.condition.as_ref())
            .flat_map(crate::sequence::candidates)
            .any(|name| {
                let [name] = name.0.as_slice() else {
                    return true;
                };
                *name != canon(&target) && *name != canon(&using)
            });
        if sequence {
            return Err(SfError::not_supported(format!(
                "a sequence in the condition of a WHEN clause of {}",
                self.statement.described()
            )));
        }
        if has_query(&self.on) {
            // The engine doesn't plan a subquery in an outer join's condition.
            return Err(SfError::not_supported(format!(
                "a subquery in the condition that joins the tables of {}",
                self.statement.described()
            )));
        }
        if canon(&using) == canon(&target) {
            return Err(SfError::not_supported(format!(
                "{statement} whose target and source are both named '{target}'"
            )));
        }
        let query = joined(
            self.table.relation,
            self.source,
            self.on,
            &clauses,
            (&target, &using),
        )?;
        Ok(Compiled::Merge(Box::new(Merge {
            statement: self.statement,
            table: name,
            clauses: clauses.into_iter().map(|c| c.action).collect(),
            source: SqlQuery::new(query, sql),
        })))
    }
}

/// `MERGE INTO t USING s ON … WHEN …`.
pub(crate) fn merge(mut statement: Statement, sql: &str) -> SfResult<Compiled> {
    number_placeholders(&mut statement);
    let Statement::Merge(ParsedMerge {
        merge_token: _,
        optimizer_hints,
        into,
        table,
        source,
        on,
        clauses: parsed,
        output,
    }) = statement
    else {
        return Err(SfError::internal("not a MERGE"));
    };
    if !into || output.is_some() || !optimizer_hints.is_empty() {
        return Err(SfError::not_supported(
            "MERGE with anything but INTO, USING, ON and WHEN clauses",
        ));
    }
    let parts = Parts {
        statement: MergeStatement::Merge,
        table: TableWithJoins {
            relation: table,
            joins: Vec::new(),
        },
        source,
        on: *on,
    };
    let clauses = clauses(parsed, &parts.target()?)?;
    parts.compile(clauses, sql)
}

/// The one table or subquery after `FROM` or `USING`.
fn one_source(mut sources: Vec<TableWithJoins>, clause: &str) -> SfResult<TableFactor> {
    match (sources.pop(), sources.is_empty()) {
        (Some(TableWithJoins { relation, joins }), true) if joins.is_empty() => Ok(relation),
        _ => Err(SfError::not_supported(format!(
            "{clause} with several tables or a join"
        ))),
    }
}

/// `UPDATE t SET … FROM s [WHERE …]`: a `MERGE` that updates every target
/// row the condition joins with a source row. The caller has numbered the
/// placeholders ([`number_placeholders`]).
pub(crate) fn update_from(
    table: TableWithJoins,
    assignments: Vec<Assignment>,
    from: UpdateTableFromKind,
    selection: Option<Expr>,
    sql: &str,
) -> SfResult<Compiled> {
    let UpdateTableFromKind::AfterSet(from) = from else {
        return Err(SfError::not_supported("UPDATE ... FROM before SET"));
    };
    let parts = Parts {
        statement: MergeStatement::Update,
        table,
        source: one_source(from, "UPDATE ... FROM")?,
        on: selection.unwrap_or_else(always),
    };
    let (action, values) = set(assignments, &parts.target()?)?;
    let clause = Clause {
        matched: true,
        condition: None,
        action,
        values,
    };
    parts.compile(vec![clause], sql)
}

/// `DELETE FROM t USING s [WHERE …]`: a `MERGE` that deletes every target
/// row the condition joins with a source row. The caller has numbered the
/// placeholders ([`number_placeholders`]).
pub(crate) fn delete_using(
    table: TableWithJoins,
    using: Vec<TableWithJoins>,
    selection: Option<Expr>,
    sql: &str,
) -> SfResult<Compiled> {
    let parts = Parts {
        statement: MergeStatement::Delete,
        table,
        source: one_source(using, "DELETE ... USING")?,
        on: selection.unwrap_or_else(always),
    };
    let clause = Clause {
        matched: true,
        condition: None,
        action: MergeClause::Delete,
        values: Vec::new(),
    };
    parts.compile(vec![clause], sql)
}

/// The condition of a statement without `WHERE`.
fn always() -> Expr {
    Expr::value(AstValue::Boolean(true))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::compile;

    fn merge(sql: &str) -> Merge {
        match compile(sql).unwrap() {
            Compiled::Merge(merge) => *merge,
            other => panic!("{sql}: {other:?}"),
        }
    }

    fn rendered(sql: &str) -> String {
        merge(sql).source.render(&|name| name.clone())
    }

    #[test]
    fn the_source_joins_both_tables_and_names_the_clause_of_each_row() {
        let merge = merge(
            "merge into raw.t using src s on t.id = s.id \
             when matched and s.gone then delete \
             when matched then update set v = s.v, \"n\" = t.\"n\" + 1 \
             when not matched and s.id > 0 then insert (id, v) values (s.id, default)",
        );
        assert_eq!(merge.table, ObjName(vec!["RAW".into(), "T".into()]));
        assert_eq!(
            merge.clauses,
            [
                MergeClause::Delete,
                MergeClause::Update(vec!["V".into(), "n".into()]),
                MergeClause::Insert {
                    columns: vec!["ID".into(), "V".into()],
                    given: vec![true, false]
                }
            ]
        );
        assert_eq!(
            merge.source.tables(),
            [
                ObjName(vec!["RAW".into(), "T".into()]),
                ObjName(vec!["SRC".into()])
            ]
        );
        let update = concat!(
            r#"snowmock_case(CASE WHEN "T"."__SNOWMOCK_ROW" IS NULL THEN NULL "#,
            r#"WHEN "S"."__SNOWMOCK_SOURCE" THEN snowmock_case(CASE WHEN ("S"."GONE") THEN 0 WHEN true THEN 1 END) END)"#
        );
        let insert = r#"snowmock_case(CASE WHEN ("S"."ID" > 0) THEN 2 END)"#;
        assert_eq!(
            merge.source.render(&|name| name.clone()),
            format!(
                concat!(
                    r#"SELECT "T".*, "S"."__SNOWMOCK_SOURCE" AS "__SNOWMOCK_SOURCE", "#,
                    r#"snowmock_case(CASE WHEN "T"."__SNOWMOCK_ROW" IS NULL THEN "S"."__SNOWMOCK_INSERT" ELSE {update} END) AS "__SNOWMOCK_CLAUSE", "#,
                    r#"snowmock_case(CASE WHEN {update} = 1 THEN ("S"."V") END) AS "__SNOWMOCK_SET_0", "#,
                    r#"snowmock_case(CASE WHEN {update} = 1 THEN ("T"."n" + 1) END) AS "__SNOWMOCK_SET_1", "#,
                    r#""S"."__SNOWMOCK_SET_2" AS "__SNOWMOCK_SET_2" "#,
                    r#"FROM (SELECT *, row_number() OVER () AS "__SNOWMOCK_ROW" FROM "RAW"."T") AS "T" "#,
                    r#"FULL JOIN (SELECT *, true AS "__SNOWMOCK_SOURCE", {insert} AS "__SNOWMOCK_INSERT", "#,
                    r#"snowmock_case(CASE WHEN {insert} = 2 THEN ("S"."ID") END) AS "__SNOWMOCK_SET_2" FROM "SRC" "S") AS "S" "#,
                    r#"ON ("T"."ID" = "S"."ID")"#
                ),
                update = update,
                insert = insert
            )
        );
    }

    #[test]
    fn aliases_name_the_two_sides() {
        let sql = rendered(
            "merge into t x using (select 1 id) on x.id = id when matched then update set x.id = 2",
        );
        assert!(sql.contains(r#"FROM "T" "X") AS "X" FULL JOIN"#), "{sql}");
        assert!(
            sql.ends_with(r#") AS "__SNOWMOCK_USING" ON ("X"."ID" = "ID")"#),
            "{sql}"
        );
        assert_eq!(
            compile("merge into t using s on t.a = s.a when matched then update set s.a = 1")
                .unwrap_err()
                .code,
            "000904"
        );
    }

    #[test]
    fn placeholders_keep_the_positions_of_the_statement() {
        let sql = "merge into t using (select ? id, ? v) s on t.id = s.id and t.k = ? \
                   when matched and s.v <> ? then update set v = ? \
                   when not matched then insert (id, v) values (s.id, ?)";
        assert_eq!(crate::bind_count(sql), 6);
        let bound = merge(sql)
            .source
            .bind(&|position, _| Ok(crate::BindLiteral::Number((position * 11).to_string())))
            .unwrap()
            .render(&|name| name.clone());
        for part in [
            r#"SELECT 11 AS "ID", 22 AS "V""#,
            r#""T"."K" = 33"#,
            r#"WHEN ("S"."V" <> 44) THEN 0"#,
            r#"= 0 THEN (55) END) AS "__SNOWMOCK_SET_0""#,
            r#"= 1 THEN (66) END) AS "__SNOWMOCK_SET_2" FROM"#,
        ] {
            assert!(bound.contains(part), "{part}: {bound}");
        }
        assert!(!bound.contains("77"), "{bound}");
        // `:n` names a position and doesn't move `?` on.
        let sql = "merge into t using s on t.k = :2 when matched then update set v = ?, w = :2";
        assert_eq!(crate::bind_count(sql), 2);
        let bound = merge(sql)
            .source
            .bind(&|position, _| Ok(crate::BindLiteral::Number((position * 11).to_string())))
            .unwrap()
            .render(&|name| name.clone());
        for part in [r#""T"."K" = 22"#, "THEN (11) END", "THEN (22) END"] {
            assert!(bound.contains(part), "{part}: {bound}");
        }
    }

    #[test]
    fn forms_that_snowmock_cannot_run_as_snowflake_are_refused() {
        for (sql, what) in [
            (
                "merge t using s on t.a = s.a when matched then delete",
                "INTO",
            ),
            (
                "merge into t using s on t.a = s.a when matched then delete when matched then delete",
                "after one of that kind without a condition",
            ),
            (
                "merge into t using s on t.a = s.a when not matched then insert values (1) \
                 when not matched and s.a = 1 then insert values (2)",
                "after one of that kind without a condition",
            ),
            (
                "merge into t using s on t.a = s.a when matched then update set a = rank() over (order by s.a)",
                "window function",
            ),
            (
                "merge into t using s on t.a = s.a when not matched and row_number() over (order by s.a) = 1 \
                 then insert (a) values (s.a)",
                "window function",
            ),
            (
                "merge into t using s on t.a = s.a when not matched then do nothing",
                "DO NOTHING",
            ),
            (
                "merge into t using t on t.a = t.a when matched then delete",
                "both named",
            ),
            (
                "merge into t using s on t.a = s.a when matched then update set (a, b) = (1, 2)",
                "SET (a, b)",
            ),
            (
                "merge into t using s on t.a = s.a when not matched by source then delete",
                "BY SOURCE",
            ),
            (
                "merge into t join u on t.a = u.a using s on t.a = s.a when matched then delete",
                "",
            ),
            (
                "merge into t using s on t.a = s.a when matched then update all by name",
                "ALL BY NAME",
            ),
            (
                "Merge into t using s on t.a = s.a when not matched then\n insert all by name",
                "ALL BY NAME",
            ),
        ] {
            match compile(sql) {
                Err(e) if e.code == "SNOWMOCK-0001" => {
                    assert!(e.message.contains(what), "{sql}: {}", e.message);
                }
                // What the parser refuses is a syntax error.
                Err(e) => assert_eq!(e.code, "001003", "{sql}: {}", e.message),
                Ok(other) => panic!("{sql}: {other:?}"),
            }
        }
    }
}
