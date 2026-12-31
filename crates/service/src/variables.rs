//! Session variables: `SET`, `UNSET`, `SHOW VARIABLES`, `$name` and
//! `GETVARIABLE`. They live on the session, so no other session sees them and
//! they end with it (see docs/internals/sessions.md).

use std::collections::BTreeMap;

use snowmock_catalog::show::ShowFilter;
use snowmock_core::civil;
use snowmock_core::{SfError, SfResult, SfType, Timestamp, Value};
use snowmock_sql::{BindLiteral, Placeholder, VariableRef};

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

/// The most bytes a BINARY holds (what a stored binary variable reports as
/// its length).
const MAX_BINARY: u32 = 67_108_864;

/// The type and value a variable keeps for a `SET` result of type `ty`.
///
/// A number has the type its digits give it (`12::NUMBER(10, 2)` is stored as
/// `12`, `NUMBER(2, 0)`); a NULL is a zero-length `VARCHAR` and a binary has
/// the largest length; every other type is the expression's.
pub(crate) fn stored(value: Value, ty: SfType) -> (Value, SfType) {
    match value {
        Value::Null => (Value::Null, SfType::Varchar { length: 0 }),
        Value::Number {
            mut unscaled,
            mut scale,
        } => {
            while scale > 0 && unscaled % 10 == 0 {
                unscaled /= 10;
                scale -= 1;
            }
            let value = Value::Number { unscaled, scale };
            let ty = value.literal_type().unwrap_or(ty);
            (value, ty)
        }
        Value::Binary(b) => (Value::Binary(b), SfType::Binary { length: MAX_BINARY }),
        other => (other, ty),
    }
}

/// The value as text, as `SHOW VARIABLES` gives it; `None` for NULL.
pub(crate) fn text(value: &Value) -> Option<String> {
    Some(match value {
        Value::Null => return None,
        Value::Text(s) => s.clone(),
        Value::Boolean(b) => if *b { "TRUE" } else { "FALSE" }.to_string(),
        Value::Float(f) => f.to_string(),
        Value::Number { unscaled, scale } => number_text(*unscaled, *scale),
        Value::Date(days) => civil::date_text(*days),
        Value::Time(nanos) => civil::time_text(*nanos),
        // Timestamps print the UTC instant (a wall-clock value as if in UTC)
        // with a trailing `Z`; a TIMESTAMP_TZ adds its offset as minutes
        // past 24 hours (`tz=1980` is +09:00).
        Value::TimestampNtz(nanos) | Value::TimestampLtz(nanos) => {
            format!("{}Z", civil::timestamp_text(*nanos))
        }
        Value::TimestampTz {
            nanos,
            offset_minutes,
        } => format!(
            "{}Ztz={}",
            civil::timestamp_text(*nanos),
            i32::from(*offset_minutes) + 1440
        ),
        Value::Binary(b) => civil::hex_text(b),
    })
}

/// The value as `GETVARIABLE` gives it: like [`text`], except that binary
/// values read as `X'<hex>'`.
pub(crate) fn getvariable_text(value: &Value) -> Option<String> {
    match value {
        Value::Binary(b) => Some(format!("X'{}'", civil::hex_text(b))),
        other => text(other),
    }
}

/// The literal that stands for a variable's value inside a query. Dates,
/// times, timestamps and binary values become casts of their text, so the
/// query sees the stored type.
pub(crate) fn literal(v: &Variable) -> SfResult<BindLiteral> {
    let cast = |text: String, ty: &str| BindLiteral::Cast {
        text: Some(text),
        ty: ty.to_string(),
    };
    // No format of the session applies to these.
    let own = |text: String| format!("{}{text}", snowmock_exec::OWN_TEXT);
    Ok(match &v.value {
        Value::Null => BindLiteral::Null,
        Value::Boolean(b) => BindLiteral::Boolean(*b),
        Value::Text(t) if v.ty == SfType::Uuid => cast(t.clone(), "UUID"),
        Value::Text(t) => BindLiteral::Text(t.clone()),
        // A plain number literal would be a NUMBER; the variable is a FLOAT.
        Value::Float(f) if f.is_finite() => cast(format!("{f:?}"), "FLOAT"),
        Value::Float(_) => return Err(SfError::not_supported("a non-finite FLOAT variable")),
        Value::Number { unscaled, scale } => BindLiteral::Number(number_text(*unscaled, *scale)),
        Value::Date(days) => cast(own(civil::date_text(*days)), "DATE"),
        Value::Time(nanos) => cast(own(civil::time_text(*nanos)), "TIME(9)"),
        Value::TimestampNtz(nanos) => cast(own(civil::timestamp_text(*nanos)), "TIMESTAMP_NTZ(9)"),
        Value::TimestampLtz(nanos) => cast(
            own(format!("{} +0000", civil::timestamp_text(*nanos))),
            "TIMESTAMP_LTZ(9)",
        ),
        Value::TimestampTz {
            nanos,
            offset_minutes,
        } => {
            let local = nanos + i128::from(*offset_minutes) * 60_000_000_000;
            let sign = if *offset_minutes < 0 { '-' } else { '+' };
            let minutes = offset_minutes.unsigned_abs();
            cast(
                own(format!(
                    "{} {sign}{:02}:{:02}",
                    civil::timestamp_text(local),
                    minutes / 60,
                    minutes % 60
                )),
                "TIMESTAMP_TZ(9)",
            )
        }
        Value::Binary(b) => cast(civil::hex_text(b), "BINARY"),
    })
}

/// The literal for a value of type `ty`, a variable of a block. Texts have their own
/// length; every other value has the type.
pub(crate) fn typed_literal(ty: SfType, value: &Value) -> SfResult<BindLiteral> {
    let now = Timestamp::from_micros(0);
    let own = literal(&Variable {
        value: value.clone(),
        ty,
        created_on: now,
        updated_on: now,
    })?;
    Ok(match (own, ty, value) {
        (_, SfType::Variant | SfType::Object | SfType::Array, Value::Text(text)) => {
            BindLiteral::Json {
                text: text.clone(),
                ty: ty.to_string(),
            }
        }
        (BindLiteral::Number(text), ..) => BindLiteral::Cast {
            text: Some(text),
            ty: ty.to_string(),
        },
        (BindLiteral::Null, ..) => BindLiteral::Cast {
            text: None,
            ty: ty.to_string(),
        },
        // A `BINARY` keeps the cast that reads its bytes alike in every session.
        (BindLiteral::Cast { text, .. }, ty, _) if !matches!(ty, SfType::Binary { .. }) => {
            BindLiteral::Cast {
                text,
                ty: ty.to_string(),
            }
        }
        (own, ..) => own,
    })
}

/// A value of type `ty` as SQL, for statements that take no binds. In one with a query
/// a number has its type; elsewhere only a plain one can stand.
pub(crate) fn sql_literal(value: &Value, ty: SfType, in_query: bool) -> SfResult<String> {
    let quoted = |text: &str| format!("'{}'", text.replace('\\', "\\\\").replace('\'', "''"));
    let own = |text: &str| format!("CAST('{}{text}' AS {ty})", snowmock_exec::OWN_TEXT);
    Ok(match value {
        Value::Null if in_query => format!("CAST(NULL AS {ty})"),
        Value::Null => "NULL".to_string(),
        Value::Boolean(yes) => yes.to_string().to_uppercase(),
        Value::Text(text) if matches!(ty, SfType::Varchar { .. }) => quoted(text),
        Value::Text(text) if ty == SfType::Uuid => format!("CAST({} AS UUID)", quoted(text)),
        Value::Text(text) => format!("CAST(PARSE_JSON({}) AS {ty})", quoted(text)),
        Value::Number { unscaled, scale } => {
            let number = number_text(*unscaled, *scale);
            if in_query {
                format!("CAST({number} AS {ty})")
            } else {
                number
            }
        }
        // No format of the session applies to these. Only the engine knows them.
        Value::Date(days) if in_query => own(&civil::date_text(*days)),
        Value::Time(nanos) if in_query => own(&civil::time_text(*nanos)),
        Value::TimestampNtz(nanos) if in_query => own(&civil::timestamp_text(*nanos)),
        Value::Float(f) if f.is_finite() => format!("CAST('{f:?}' AS FLOAT)"),
        _ => {
            return Err(SfError::not_supported(format!(
                "a variable of type {ty} in this statement of a block"
            )));
        }
    })
}

/// What `$name` or `GETVARIABLE('name')` stands for inside a query.
pub(crate) fn reference(
    variables: &Variables,
    reference: VariableRef<'_>,
    at: &Placeholder,
) -> SfResult<BindLiteral> {
    match reference {
        VariableRef::Dollar(name) => match variables.get(name) {
            Some(v) => literal(v),
            None => Err(at.missing_variable(name)),
        },
        VariableRef::Get(name) => Ok(get_literal(variables, Some(name))),
        // The caller computes the name first, see `get_literal`.
        VariableRef::GetComputed(_) => Err(SfError::internal("GETVARIABLE of an expression")),
    }
}

/// What `GETVARIABLE(name)` stands for inside a query: the variable's text,
/// or NULL. The name is matched as given: `'a'` does not find `A`.
pub(crate) fn get_literal(variables: &Variables, name: Option<&str>) -> BindLiteral {
    BindLiteral::Cast {
        text: name
            .and_then(|n| variables.get(n))
            .and_then(|v| getvariable_text(&v.value)),
        ty: "VARCHAR(134217728)".to_string(),
    }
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
        SfType::Uuid => "uuid",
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
