//! `EXECUTE IMMEDIATE`: finds the statement that a text holds.

use std::collections::BTreeMap;

use snowmock_core::{SfError, SfResult, Value};
use snowmock_sql::{StatementText, execute_immediate};

use crate::Bind;
use crate::variables::{self, Variables};

/// How many texts can be inside each other. More are a variable that runs itself.
const DEEPEST: usize = 100;

/// The statement that `sql`, an `EXECUTE IMMEDIATE`, runs, also when that is another
/// one; `None` when `sql` is something else. The binds of the request are those of
/// every text.
pub(crate) fn text(
    sql: &str,
    binds: &BTreeMap<usize, Bind>,
    variables: &Variables,
) -> SfResult<Option<String>> {
    let mut found: Option<String> = None;
    for _ in 0..DEEPEST {
        let next = match execute_immediate(found.as_deref().unwrap_or(sql))? {
            None => return found.map_or(Ok(None), |sql| check(&sql).map(|()| Some(sql))),
            Some(StatementText::Given(text)) => text,
            // One that is NULL doesn't exist here (recorded).
            Some(StatementText::Variable { name, at }) => variables
                .get(&name)
                .and_then(|v| variables::text(&v.value))
                .ok_or_else(|| at.missing_variable(at.text.trim_start_matches('$')))?,
            Some(StatementText::Bind { position, at }) => {
                let bind = binds.get(&position).ok_or_else(|| at.missing_bind())?;
                let (_, value) = bind.to_value()?;
                let is_null = matches!(value, Value::Null);
                match variables::text(&value) {
                    Some(text) if !is_null && !text.is_empty() => text,
                    _ => {
                        return Err(SfError::new(
                            "092238",
                            "P0000",
                            "Executing NULL or empty statement is not permitted.",
                        ));
                    }
                }
            }
        };
        found = Some(next);
    }
    Err(SfError::new(
        "001796",
        "42601",
        "SQL compilation error: error line 1 at position 0\nstatement is too large",
    ))
}

/// Refuses what a driver does itself when it reads the statement: it doesn't see
/// this one, and would take it for done.
fn check(sql: &str) -> SfResult<()> {
    match snowmock_sql::first_word(sql).as_deref() {
        Some(verb @ ("PUT" | "GET")) => Err(SfError::not_supported(format!(
            "{verb} in EXECUTE IMMEDIATE"
        ))),
        _ => Ok(()),
    }
}
