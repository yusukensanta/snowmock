//! `UNPIVOT`: a subquery that joins each row with the names of the listed columns
//! and picks the value of each (`snowmock_unpivot`, in `snowmock_exec`). As for
//! `PIVOT` (`pivot.rs`), `using.rs` calls it with the columns of the source.

use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{Expr, Ident, NullInclusion, Query, SetExpr, TableFactor, Value};

use crate::pivot::{
    call_of, empty_table, item, number_outputs, rename, set_arguments, source_alias, template,
};
use crate::query::{canon_ident, column_name};
use crate::using::quoted;

/// The name of the table of names that an `UNPIVOT` is joined with. `*` shows
/// no column of such a name (`star.rs`).
const NAMES: &str = "__SNOWMOCK_UNPIVOT";

/// One column of the `IN` list.
struct Unpivoted {
    /// Its engine name.
    column: String,
    /// What the name column holds for it.
    label: String,
}

/// Reads an item of the list: a column, unqualified, and maybe an alias.
fn unpivoted(expr: &Expr, alias: Option<&Ident>) -> SfResult<Unpivoted> {
    let syntax = |found: &dyn std::fmt::Display| {
        SfError::new(
            "001003",
            "42000",
            format!("SQL compilation error:\nsyntax error unexpected '{found}'."),
        )
    };
    let Expr::Identifier(column) = expr else {
        return Err(syntax(expr));
    };
    let label = match alias {
        Some(alias) if alias.quote_style == Some('\'') => return Err(syntax(alias)),
        Some(alias) => {
            let mut alias = alias.clone();
            canon_ident(&mut alias);
            alias.value
        }
        None => column_name(&column.value).to_string(),
    };
    Ok(Unpivoted {
        column: column.value.clone(),
        label,
    })
}

fn duplicate(name: &str) -> SfError {
    SfError::new(
        "002025",
        "42S21",
        format!("SQL compilation error:\nduplicate column name '{name}'"),
    )
}

/// Replaces `factor`, an `UNPIVOT`, with the subquery that computes it, as
/// `pivot::rewrite` does a `PIVOT`.
///
/// # Errors
/// `001003` for an item of the list that is no column, `002025` for a new column
/// named like one of the source. The engine fails with `000904` for a column that
/// the source lacks, and with `001090` for columns of different types.
pub(crate) fn rewrite(factor: &mut TableFactor, columns: &[String]) -> SfResult<Vec<String>> {
    let TableFactor::Unpivot {
        table,
        value,
        name,
        columns: list,
        null_inclusion,
        alias,
    } = factor
    else {
        return Err(SfError::internal("no UNPIVOT"));
    };
    let Expr::Identifier(value) = value else {
        return Err(SfError::not_supported("this form of UNPIVOT"));
    };
    let (mut value, mut name) = (value.clone(), name.clone());
    canon_ident(&mut value);
    canon_ident(&mut name);
    let listed = list
        .iter()
        .map(|item| unpivoted(&item.expr, item.alias.as_ref()))
        .collect::<SfResult<Vec<_>>>()?;
    for new in [&name.value, &value.value] {
        if columns.iter().any(|column| column_name(column) == new) {
            return Err(duplicate(new));
        }
    }
    for item in &listed {
        let shown = column_name(&item.column);
        if columns.iter().filter(|c| column_name(c) == shown).count() > 1 {
            return Err(SfError::new(
                "002028",
                "42601",
                format!("SQL compilation error:\nambiguous column name '{shown}'"),
            ));
        }
        if item.label.contains('\\') || item.column.contains('\\') {
            return Err(SfError::not_supported(
                "UNPIVOT of a column with a backslash in its name",
            ));
        }
    }

    let kept: Vec<&String> = columns
        .iter()
        .filter(|column| listed.iter().all(|item| item.column != **column))
        .collect();
    let mut output: Vec<String> = kept.iter().map(|c| column_name(c).to_string()).collect();
    output.push(name.value);
    output.push(value.value);
    let mut alias = alias.clone().or_else(|| source_alias(table));
    if let Some(alias) = &mut alias {
        // Snowflake ignores names that no column is left for.
        rename(alias, &mut output);
    }
    number_outputs(&mut output);

    let mut query = joined_with_names(&listed, std::mem::replace(table.as_mut(), empty_table()))?;
    let SetExpr::Select(select) = query.body.as_mut() else {
        return Err(SfError::internal("an UNPIVOT template that is no SELECT"));
    };

    let own = |column: &str| Expr::CompoundIdentifier(vec![quoted(NAMES), quoted(column)]);
    let mut pick = call_of("SELECT snowmock_unpivot(1)")?;
    let mut arguments = vec![own("__SNOWMOCK_AT")];
    for item in &listed {
        arguments.push(string(column_name(&item.column)));
        arguments.push(Expr::Identifier(quoted(&item.column)));
    }
    set_arguments(&mut pick, arguments);
    // As wide as Snowflake types it, not as long as the longest name; a
    // `TRY_CAST`, which takes NULL as Snowflake's column does.
    let mut label = call_of("SELECT snowmock_cast_varchar(1, 1, false)")?;
    set_arguments(
        &mut label,
        vec![
            own("__SNOWMOCK_NAME"),
            number_value(crate::CAST_VARCHAR_LENGTH as usize),
            Expr::value(Value::Boolean(true)),
        ],
    );
    let mut items: Vec<Expr> = kept
        .iter()
        .map(|column| Expr::Identifier(quoted(column)))
        .collect();
    items.push(Expr::Function(label));
    items.push(Expr::Function(pick.clone()));
    select.projection = items
        .into_iter()
        .zip(&output)
        .map(|(expr, name)| item(expr, name))
        .collect();
    if *null_inclusion != Some(NullInclusion::IncludeNulls) {
        select.selection = Some(Expr::IsNotNull(Box::new(Expr::Function(pick))));
    }
    *factor = TableFactor::Derived {
        lateral: false,
        subquery: Box::new(query),
        alias,
        sample: None,
    };
    Ok(output)
}

/// The source joined with a row for each listed column: its place and its name.
fn joined_with_names(listed: &[Unpivoted], source: TableFactor) -> SfResult<Query> {
    let mut query = template(
        "SELECT 1 FROM t CROSS JOIN (VALUES (0, 'a')) AS \"__SNOWMOCK_UNPIVOT\" \
         (\"__SNOWMOCK_AT\", \"__SNOWMOCK_NAME\")",
    )?;
    let SetExpr::Select(select) = query.body.as_mut() else {
        return Err(SfError::internal("an UNPIVOT template that is no SELECT"));
    };
    let [from] = select.from.as_mut_slice() else {
        return Err(SfError::internal("an UNPIVOT template without a FROM"));
    };
    from.relation = source;
    let Some(TableFactor::Derived { subquery, .. }) =
        from.joins.first_mut().map(|join| &mut join.relation)
    else {
        return Err(SfError::internal("an UNPIVOT template without names"));
    };
    let SetExpr::Values(values) = subquery.body.as_mut() else {
        return Err(SfError::internal("an UNPIVOT template without VALUES"));
    };
    let Some(row) = values.rows.pop() else {
        return Err(SfError::internal("an UNPIVOT template without a row"));
    };
    for (at, item) in listed.iter().enumerate() {
        let mut row = row.clone();
        row.content = vec![number_value(at), string(&item.label)];
        values.rows.push(row);
    }

    Ok(query)
}

fn number_value(n: usize) -> Expr {
    Expr::value(Value::Number(n.to_string(), false))
}

fn string(text: &str) -> Expr {
    Expr::value(Value::SingleQuotedString(text.to_string()))
}
