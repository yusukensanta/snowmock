//! Mapping between the service's types and the driver wire format.

use snowmock_core::{SfType, Value};
use snowmock_protocol::login::SessionInfo;
use snowmock_protocol::query::{QueryResponseData, statement_type};
use snowmock_protocol::{ColumnMeta, NameValue, encode};
use snowmock_service::{Column, QueryOutcome, SessionContext, StatementKind};

/// Session parameters reported to clients. Drivers use `TIMEZONE` to decode
/// `TIMESTAMP_LTZ` values; Snowflake's default is `America/Los_Angeles`.
pub(crate) fn session_parameters() -> Vec<NameValue> {
    vec![
        NameValue::new("TIMEZONE", "America/Los_Angeles"),
        NameValue::new("CLIENT_SESSION_KEEP_ALIVE", false),
        NameValue::new("CLIENT_SESSION_KEEP_ALIVE_HEARTBEAT_FREQUENCY", 3600),
    ]
}

pub(crate) fn session_info(ctx: &SessionContext) -> SessionInfo {
    SessionInfo {
        database_name: ctx.database.clone(),
        schema_name: ctx.schema.clone(),
        warehouse_name: ctx.warehouse.clone(),
        role_name: Some(ctx.role.clone()),
    }
}

fn column_meta(col: &Column) -> ColumnMeta {
    let meta = match col.ty {
        SfType::Number { precision, scale } => ColumnMeta::fixed(&col.name, precision, scale),
        SfType::Float => ColumnMeta::real(&col.name),
        SfType::Varchar { length } => ColumnMeta::text(&col.name, length),
        SfType::Boolean => ColumnMeta::boolean(&col.name),
    };
    if col.nullable { meta } else { meta.not_null() }
}

fn encode_value(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::Number { unscaled, scale } => Some(encode::fixed(*unscaled, *scale)),
        Value::Float(f) => Some(encode::real(*f)),
        Value::Text(s) => Some(s.clone()),
        Value::Boolean(b) => Some(encode::boolean(*b)),
    }
}

/// Builds the JSON result for a finished statement.
pub(crate) fn query_response(out: &QueryOutcome) -> QueryResponseData {
    let statement_type_id = match out.kind {
        StatementKind::Select => statement_type::SELECT,
    };
    let mut data = QueryResponseData::json(
        out.query_id.clone(),
        out.columns.iter().map(column_meta).collect(),
        out.rows
            .iter()
            .map(|row| row.iter().map(encode_value).collect())
            .collect(),
        statement_type_id,
        session_info(&out.context),
        out.finished_at.as_micros() / 1000,
    );
    data.parameters = session_parameters();
    data
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_encode_by_type() {
        assert_eq!(
            encode_value(&Value::Number {
                unscaled: 1250,
                scale: 2
            })
            .as_deref(),
            Some("12.50")
        );
        assert_eq!(encode_value(&Value::Boolean(true)).as_deref(), Some("1"));
        assert_eq!(encode_value(&Value::Null), None);
    }

    #[test]
    fn non_null_columns_are_marked() {
        let col = Column {
            name: "1".into(),
            ty: SfType::Number {
                precision: 1,
                scale: 0,
            },
            nullable: false,
        };
        let meta = column_meta(&col);
        assert!(!meta.nullable);
        assert_eq!(meta.precision, Some(1));
    }
}
