//! Column metadata (`rowtype`) sent with every result.
//!
//! Drivers pick a decoder per column from `type`, and use `scale` for NUMBER,
//! TIME and TIMESTAMP values, so these fields must be exact. Type names are the
//! lowercase internal names (`fixed` for NUMBER, `text` for VARCHAR, …).

use serde::{Deserialize, Serialize};

/// Snowflake's internal type names, as used in `rowtype[].type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SfTypeName {
    /// NUMBER / DECIMAL / INT (any precision and scale).
    Fixed,
    /// FLOAT / DOUBLE / REAL.
    Real,
    /// VARCHAR / STRING / TEXT.
    Text,
    /// BINARY / VARBINARY.
    Binary,
    /// BOOLEAN.
    Boolean,
    /// DATE.
    Date,
    /// TIME.
    Time,
    /// `TIMESTAMP_LTZ` (session time zone).
    TimestampLtz,
    /// `TIMESTAMP_NTZ` (no time zone).
    TimestampNtz,
    /// `TIMESTAMP_TZ` (time zone offset stored per value).
    TimestampTz,
    /// VARIANT.
    Variant,
    /// OBJECT.
    Object,
    /// ARRAY.
    Array,
}

/// Largest VARCHAR length Snowflake reports for an unbounded string (16 MiB).
pub const MAX_TEXT_LENGTH: u32 = 16_777_216;

/// One entry of `rowtype`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ColumnMeta {
    /// Column name as the client sees it (already case-normalised).
    pub name: String,
    /// Source database, or empty for computed columns.
    pub database: String,
    /// Source schema, or empty.
    pub schema: String,
    /// Source table, or empty.
    pub table: String,
    /// Maximum size in bytes, for TEXT and BINARY.
    pub byte_length: Option<u32>,
    /// Maximum length in characters, for TEXT and BINARY.
    pub length: Option<u32>,
    /// Snowflake type name.
    #[serde(rename = "type")]
    pub type_name: SfTypeName,
    /// Digits after the decimal point (NUMBER) or fractional-second digits (TIME, TIMESTAMP).
    pub scale: Option<u8>,
    /// Total digits, for NUMBER; 0 for TIME and the timestamps.
    pub precision: Option<u8>,
    /// Whether the column may contain NULL.
    pub nullable: bool,
    /// Collation specification for TEXT, if any.
    pub collation: Option<String>,
}

impl ColumnMeta {
    fn base(name: impl Into<String>, type_name: SfTypeName) -> Self {
        Self {
            name: name.into(),
            database: String::new(),
            schema: String::new(),
            table: String::new(),
            byte_length: None,
            length: None,
            type_name,
            scale: None,
            precision: None,
            nullable: true,
            collation: None,
        }
    }

    /// `NUMBER(precision, scale)`.
    pub fn fixed(name: impl Into<String>, precision: u8, scale: u8) -> Self {
        Self {
            precision: Some(precision),
            scale: Some(scale),
            ..Self::base(name, SfTypeName::Fixed)
        }
    }

    /// `FLOAT`.
    pub fn real(name: impl Into<String>) -> Self {
        Self::base(name, SfTypeName::Real)
    }

    /// `VARCHAR(length)`; pass [`MAX_TEXT_LENGTH`] for an unbounded string.
    pub fn text(name: impl Into<String>, length: u32) -> Self {
        Self {
            // Snowflake reports byteLength as 4 bytes per character, capped at 16 MiB.
            byte_length: Some(length.saturating_mul(4).min(MAX_TEXT_LENGTH)),
            length: Some(length),
            ..Self::base(name, SfTypeName::Text)
        }
    }

    /// `BINARY(length)`.
    pub fn binary(name: impl Into<String>, length: u32) -> Self {
        Self {
            byte_length: Some(length),
            length: Some(length),
            ..Self::base(name, SfTypeName::Binary)
        }
    }

    /// `BOOLEAN`.
    pub fn boolean(name: impl Into<String>) -> Self {
        Self::base(name, SfTypeName::Boolean)
    }

    /// `DATE`.
    pub fn date(name: impl Into<String>) -> Self {
        Self::base(name, SfTypeName::Date)
    }

    /// `TIME(scale)`.
    pub fn time(name: impl Into<String>, scale: u8) -> Self {
        Self {
            scale: Some(scale),
            // Snowflake reports precision 0 for TIME and the timestamps.
            precision: Some(0),
            ..Self::base(name, SfTypeName::Time)
        }
    }

    /// One of the three timestamp types, with `scale` fractional-second digits (0–9).
    ///
    /// # Panics
    /// Never; non-timestamp kinds are rejected with a debug assertion only.
    pub fn timestamp(name: impl Into<String>, kind: SfTypeName, scale: u8) -> Self {
        debug_assert!(matches!(
            kind,
            SfTypeName::TimestampLtz | SfTypeName::TimestampNtz | SfTypeName::TimestampTz
        ));
        Self {
            scale: Some(scale),
            precision: Some(0),
            ..Self::base(name, kind)
        }
    }

    /// `VARIANT`, `OBJECT` or `ARRAY`.
    pub fn semi_structured(name: impl Into<String>, kind: SfTypeName) -> Self {
        debug_assert!(matches!(
            kind,
            SfTypeName::Variant | SfTypeName::Object | SfTypeName::Array
        ));
        // Snowflake gives these no length (recorded 2026-12-30, #1367).
        Self::base(name, kind)
    }

    /// Marks the column as never NULL.
    #[must_use]
    pub fn not_null(mut self) -> Self {
        self.nullable = false;
        self
    }

    /// Records the table the column comes from.
    #[must_use]
    pub fn from_table(
        mut self,
        database: impl Into<String>,
        schema: impl Into<String>,
        table: impl Into<String>,
    ) -> Self {
        self.database = database.into();
        self.schema = schema.into();
        self.table = table.into();
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_one_column_shape() {
        insta::assert_json_snapshot!(ColumnMeta::fixed("1", 1, 0).not_null(), @r#"
        {
          "name": "1",
          "database": "",
          "schema": "",
          "table": "",
          "byteLength": null,
          "length": null,
          "type": "fixed",
          "scale": 0,
          "precision": 1,
          "nullable": false,
          "collation": null
        }
        "#);
    }

    #[test]
    fn semi_structured_columns_have_no_length() {
        for kind in [SfTypeName::Variant, SfTypeName::Object, SfTypeName::Array] {
            let column = ColumnMeta::semi_structured("v", kind);
            assert_eq!((column.length, column.byte_length), (None, None));
        }
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn type_names_are_lowercase_internal_names() {
        let names: Vec<String> = [
            SfTypeName::Fixed,
            SfTypeName::Text,
            SfTypeName::TimestampNtz,
            SfTypeName::TimestampTz,
            SfTypeName::Variant,
        ]
        .iter()
        .map(|t| {
            serde_json::to_value(t)
                .unwrap()
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
        assert_eq!(
            names,
            ["fixed", "text", "timestamp_ntz", "timestamp_tz", "variant"]
        );
    }

    #[test]
    fn unbounded_text_reports_sixteen_mebibytes() {
        let c = ColumnMeta::text("NAME", MAX_TEXT_LENGTH);
        assert_eq!(c.length, Some(MAX_TEXT_LENGTH));
        assert_eq!(c.byte_length, Some(MAX_TEXT_LENGTH));
    }

    #[test]
    fn times_report_precision_zero() {
        // Recorded on Snowflake (#109): drivers read 0, not null.
        assert_eq!(ColumnMeta::time("T", 9).precision, Some(0));
        for kind in [
            SfTypeName::TimestampLtz,
            SfTypeName::TimestampNtz,
            SfTypeName::TimestampTz,
        ] {
            let c = ColumnMeta::timestamp("T", kind, 3);
            assert_eq!((c.precision, c.scale), (Some(0), Some(3)));
        }
        assert_eq!(ColumnMeta::date("D").precision, None);
        assert_eq!(ColumnMeta::real("F").precision, None);
    }
}
