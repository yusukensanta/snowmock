//! Snowflake data type names to [`SfType`].
//!
//! Types are matched on their SQL text, so every spelling Snowflake accepts maps
//! to the same canonical type (`INT` and `NUMBER(38,0)`, `STRING` and `VARCHAR`).

use snowmock_core::types::{
    DEFAULT_TIME_SCALE, MAX_BINARY_LENGTH, MAX_NUMBER_PRECISION, MAX_VARCHAR_LENGTH,
};
use snowmock_core::{SfError, SfResult, SfType};

fn invalid(text: &str) -> SfError {
    SfError::new(
        "002040",
        "42601",
        format!("SQL compilation error:\nUnsupported data type '{text}'."),
    )
}

/// Maps a data type as written (`sqlparser`'s `DataType` rendered to text).
///
/// # Errors
/// `SNOWMOCK-0001` for a type snowmock doesn't know.
pub fn sf_type(text: &str) -> SfResult<SfType> {
    let upper = text.trim().to_uppercase();
    // Time zone suffixes: `TIMESTAMP(3) WITH TIME ZONE` and friends.
    let (core, tz) = if let Some(c) = upper.strip_suffix(" WITH LOCAL TIME ZONE") {
        (c.to_string(), Some("LTZ"))
    } else if let Some(c) = upper.strip_suffix(" WITHOUT TIME ZONE") {
        (c.to_string(), Some("NTZ"))
    } else if let Some(c) = upper.strip_suffix(" WITH TIME ZONE") {
        (c.to_string(), Some("TZ"))
    } else {
        (upper.clone(), None)
    };
    let (name, args) = match core.split_once('(') {
        Some((n, rest)) => (n.trim(), rest.trim_end_matches(')')),
        None => (core.trim(), ""),
    };
    let nums: Vec<u32> = if args.is_empty() {
        Vec::new()
    } else {
        args.split(',')
            .map(|a| a.trim().parse::<u32>().map_err(|_| invalid(text)))
            .collect::<SfResult<_>>()?
    };
    let small = |i: usize, default: u8| -> SfResult<u8> {
        nums.get(i)
            .map_or(Ok(default), |n| u8::try_from(*n).map_err(|_| invalid(text)))
    };
    let length = |default: u32| nums.first().copied().unwrap_or(default);
    // Only for these types: the first number of the others can be above 255.
    let ts_scale = || small(0, DEFAULT_TIME_SCALE);
    let ty = match (name, tz) {
        ("INT" | "INTEGER" | "BIGINT" | "SMALLINT" | "TINYINT" | "BYTEINT", None) => {
            SfType::INTEGER
        }
        ("NUMBER" | "DECIMAL" | "DEC" | "NUMERIC", None) => {
            let precision = small(0, MAX_NUMBER_PRECISION)?;
            let scale = small(1, 0)?;
            if precision == 0 || precision > MAX_NUMBER_PRECISION || scale > precision {
                return Err(invalid(text));
            }
            SfType::Number { precision, scale }
        }
        ("FLOAT" | "FLOAT4" | "FLOAT8" | "DOUBLE" | "DOUBLE PRECISION" | "REAL", None) => {
            SfType::Float
        }
        (
            "VARCHAR" | "STRING" | "TEXT" | "CHARACTER VARYING" | "NVARCHAR" | "NVARCHAR2"
            | "CHAR VARYING" | "NCHAR VARYING",
            None,
        ) => SfType::Varchar {
            length: length(MAX_VARCHAR_LENGTH),
        },
        ("CHAR" | "CHARACTER" | "NCHAR", None) => SfType::Varchar { length: length(1) },
        ("BINARY" | "VARBINARY", None) => SfType::Binary {
            length: length(MAX_BINARY_LENGTH),
        },
        ("BOOLEAN" | "BOOL", None) => SfType::Boolean,
        ("DATE", None) => SfType::Date,
        ("TIME", None) => SfType::Time { scale: ts_scale()? },
        // TIMESTAMP follows TIMESTAMP_TYPE_MAPPING, whose default is TIMESTAMP_NTZ.
        ("DATETIME" | "TIMESTAMP" | "TIMESTAMP_NTZ" | "TIMESTAMPNTZ", None)
        | ("TIMESTAMP", Some("NTZ")) => SfType::TimestampNtz { scale: ts_scale()? },
        ("TIMESTAMP_LTZ" | "TIMESTAMPLTZ", None) | ("TIMESTAMP", Some("LTZ")) => {
            SfType::TimestampLtz { scale: ts_scale()? }
        }
        ("TIMESTAMP_TZ" | "TIMESTAMPTZ", None) | ("TIMESTAMP", Some("TZ")) => {
            SfType::TimestampTz { scale: ts_scale()? }
        }
        ("VARIANT", None) => SfType::Variant,
        ("OBJECT", None) => SfType::Object,
        ("ARRAY", None) => SfType::Array,
        _ => return Err(invalid(text)),
    };
    if matches!(ty, SfType::Time { scale } | SfType::TimestampNtz { scale } | SfType::TimestampLtz { scale } | SfType::TimestampTz { scale } if scale > 9)
    {
        return Err(invalid(text));
    }
    Ok(ty)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn spellings_map_to_canonical_types() {
        let cases = [
            ("INT", "NUMBER(38,0)"),
            ("bigint", "NUMBER(38,0)"),
            ("NUMBER", "NUMBER(38,0)"),
            ("NUMBER(10,2)", "NUMBER(10,2)"),
            ("DECIMAL(5)", "NUMBER(5,0)"),
            ("DOUBLE", "FLOAT"),
            ("STRING", "VARCHAR(16777216)"),
            ("VARCHAR(30)", "VARCHAR(30)"),
            ("VARCHAR(256)", "VARCHAR(256)"),
            ("VARCHAR(16777216)", "VARCHAR(16777216)"),
            ("CHAR(1000)", "VARCHAR(1000)"),
            ("CHAR", "VARCHAR(1)"),
            ("BINARY(8388608)", "BINARY(8388608)"),
            ("BINARY", "BINARY(8388608)"),
            ("TIMESTAMP", "TIMESTAMP_NTZ(9)"),
            ("TIMESTAMP(3)", "TIMESTAMP_NTZ(3)"),
            ("TIMESTAMP_LTZ", "TIMESTAMP_LTZ(9)"),
            ("TIMESTAMP(6) WITH TIME ZONE", "TIMESTAMP_TZ(6)"),
            ("TIME", "TIME(9)"),
            ("VARIANT", "VARIANT"),
        ];
        for (input, expected) in cases {
            assert_eq!(sf_type(input).unwrap().to_string(), expected, "{input}");
        }
    }

    #[test]
    fn rejects_invalid_types() {
        assert!(sf_type("NUMBER(39,0)").is_err());
        assert!(sf_type("NUMBER(300)").is_err());
        assert!(sf_type("TIME(300)").is_err());
        assert!(sf_type("TIMESTAMP_LTZ(10)").is_err());
        assert!(sf_type("NUMBER(5,6)").is_err());
        assert!(sf_type("GEOGRAPHY").is_err());
    }
}
