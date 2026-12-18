//! Session variables: `SET`, `UNSET`, `SHOW VARIABLES`, `$name` and
//! `GETVARIABLE`. They live on the session, so no other session sees them and
//! they end with it (see docs/internals/sessions.md).

use std::collections::BTreeMap;

use snowmock_catalog::show::ShowFilter;
use snowmock_core::{SfType, Timestamp, Value};

use crate::Column;

/// One session variable.
#[derive(Debug, Clone)]
pub(crate) struct Variable {
    /// The value; a NULL variable is `Value::Null`.
    pub value: Value,
    /// The type `$name` reports, fixed when the variable is set.
    pub ty: SfType,
    /// When the name was first set (kept when it is set again).
    pub created_on: Timestamp,
    /// When it was last set.
    pub updated_on: Timestamp,
}

/// A session's variables by canonical name.
pub(crate) type Variables = BTreeMap<String, Variable>;

/// Sets `name`: a new variable, or a new value for an existing one.
pub(crate) fn set(
    variables: &mut Variables,
    name: String,
    value: Value,
    ty: SfType,
    now: Timestamp,
) {
    let created_on = variables.get(&name).map_or(now, |v| v.created_on);
    variables.insert(
        name,
        Variable {
            value,
            ty,
            created_on,
            updated_on: now,
        },
    );
}

/// The value as text, as `SHOW VARIABLES` and `GETVARIABLE` give it; `None`
/// for NULL.
pub(crate) fn text(value: &Value) -> Option<String> {
    Some(match value {
        Value::Null => return None,
        Value::Text(s) => s.clone(),
        Value::Boolean(b) => if *b { "TRUE" } else { "FALSE" }.to_string(),
        Value::Float(f) => f.to_string(),
        Value::Number { unscaled, scale } => number_text(*unscaled, *scale),
        // SET only accepts the types above (literals, binds, context
        // functions); nothing else can be stored.
        other => format!("{other:?}"),
    })
}

fn number_text(unscaled: i128, scale: u8) -> String {
    if scale == 0 {
        return unscaled.to_string();
    }
    let digits = unscaled.unsigned_abs().to_string();
    let scale = usize::from(scale);
    let padded = format!("{digits:0>width$}", width = scale + 1);
    let (int, frac) = padded.split_at(padded.len() - scale);
    let sign = if unscaled < 0 { "-" } else { "" };
    format!("{sign}{int}.{frac}")
}

/// The `type` column of `SHOW VARIABLES` (Snowflake's internal type names).
fn type_name(ty: SfType) -> &'static str {
    match ty {
        SfType::Number { .. } => "fixed",
        SfType::Float => "real",
        SfType::Varchar { .. } => "text",
        SfType::Boolean => "boolean",
        SfType::Date => "date",
        SfType::Binary { .. } => "binary",
        SfType::Time { .. } => "time",
        SfType::TimestampNtz { .. } => "timestamp_ntz",
        SfType::TimestampLtz { .. } => "timestamp_ltz",
        SfType::TimestampTz { .. } => "timestamp_tz",
        _ => "variant",
    }
}

/// The columns of `SHOW VARIABLES`: all nullable, as recorded (#114).
pub(crate) fn show_columns() -> Vec<Column> {
    let col = |name: &str, ty: SfType| Column {
        name: name.to_string(),
        ty,
        nullable: true,
    };
    vec![
        col("session_id", SfType::INTEGER),
        col("created_on", SfType::TimestampLtz { scale: 3 }),
        col("updated_on", SfType::TimestampLtz { scale: 3 }),
        col("name", SfType::TEXT),
        col("value", SfType::TEXT),
        col("type", SfType::TEXT),
        col("comment", SfType::TEXT),
    ]
}

/// The rows of `SHOW VARIABLES` for `session_id`, in name order.
pub(crate) fn show_rows(
    variables: &Variables,
    session_id: u64,
    filter: &ShowFilter,
) -> Vec<Vec<Value>> {
    let rows: Vec<(&String, &Variable)> = variables.iter().collect();
    filter
        .apply(rows, |(name, _)| name.as_str())
        .into_iter()
        .map(|(name, v)| {
            vec![
                Value::Number {
                    unscaled: i128::from(session_id),
                    scale: 0,
                },
                Value::timestamp_ltz(v.created_on),
                Value::timestamp_ltz(v.updated_on),
                Value::text(name.as_str()),
                Value::opt_text(text(&v.value)),
                Value::text(type_name(v.ty)),
                Value::text(""),
            ]
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_print_with_their_scale() {
        assert_eq!(number_text(15, 1), "1.5");
        assert_eq!(number_text(-5, 3), "-0.005");
        assert_eq!(number_text(12_345_678_901, 0), "12345678901");
    }
}
