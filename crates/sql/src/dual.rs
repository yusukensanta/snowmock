//! `FROM DUAL`: a table of one row with the column `COLUMN1`, which is `NULL`.
//!
//! Recorded on Snowflake (2027-01-02, #1780): the name, unquoted and unqualified in any
//! case, is this table even where the schema has a table `DUAL` or the statement a `WITH`
//! query of that name. `"DUAL"` and a qualified name are ordinary names.

use sqlparser::ast::{ObjectName, SetExpr, Statement, TableFactor};

/// Whether `name` is this table's.
pub(crate) fn is_dual(name: &ObjectName) -> bool {
    let [part] = name.0.as_slice() else {
        return false;
    };
    part.as_ident().is_some_and(|ident| {
        ident.quote_style.is_none() && ident.value.eq_ignore_ascii_case("dual")
    })
}

/// `factor` as a subquery over one row, if it names `DUAL`. With `AT` or `BEFORE` it
/// stays a table of that name, which the clause is about.
pub(crate) fn factor(factor: &mut TableFactor) {
    let TableFactor::Table {
        name,
        alias,
        args: None,
        version: None,
        sample,
        ..
    } = factor
    else {
        return;
    };
    if !is_dual(name) {
        return;
    }
    let (alias, sample) = (alias.take(), sample.take());
    let Some(mut one_row) = one_row() else {
        return;
    };
    if let TableFactor::Derived {
        alias: own,
        sample: sampled,
        ..
    } = &mut one_row
    {
        *own = alias;
        *sampled = sample;
    }
    *factor = one_row;
}

/// `(VALUES (NULL))`.
fn one_row() -> Option<TableFactor> {
    let mut statements = crate::limits::parse("SELECT * FROM (VALUES (NULL))").ok()?;
    let Statement::Query(query) = statements.pop()? else {
        return None;
    };
    let SetExpr::Select(select) = *query.body else {
        return None;
    };
    select.from.into_iter().next().map(|from| from.relation)
}
