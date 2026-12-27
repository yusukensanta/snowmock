//! Snowflake data type names to [`SfType`].
//!
//! Types are matched on their SQL text, so every spelling Snowflake accepts maps
//! to the same canonical type (`INT` and `NUMBER(38,0)`, `STRING` and `VARCHAR`).

use std::ops::ControlFlow;

use crate::walk::{Visit, visit_expressions};
use snowmock_core::types::{
    DEFAULT_TIME_SCALE, LONGEST_BINARY, LONGEST_VARCHAR, MAX_BINARY_LENGTH, MAX_NUMBER_PRECISION,
    MAX_VARCHAR_LENGTH,
};
use snowmock_core::{SfError, SfResult, SfType};
use sqlparser::ast::Expr;

fn invalid(text: &str) -> SfError {
    SfError::new(
        "002040",
        "42601",
        format!("SQL compilation error:\nUnsupported data type '{text}'."),
    )
}

/// `length` if it is between 1 and `longest`; otherwise the error `code`, which
/// calls it `what` (recorded 2026-12-26). The place in the statement isn't known.
fn bounded(length: u64, longest: u32, code: &str, what: &str) -> SfResult<u32> {
    match u32::try_from(length) {
        Ok(n) if (1..=longest).contains(&n) => Ok(n),
        _ => Err(SfError::new(
            code,
            "42601",
            format!(
                "SQL compilation error: error line 0 at position 0\nInvalid {what} length: {}. \
                 Must be between 1 and {}.",
                grouped(length),
                grouped(longest.into())
            ),
        )),
    }
}

fn characters(length: u64) -> SfResult<u32> {
    bounded(length, LONGEST_VARCHAR, "001810", "character")
}

fn binary(length: u64) -> SfResult<u32> {
    bounded(length, LONGEST_BINARY, "001816", "binary")
}

/// `n` with commas between the thousands.
fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// Fails if a cast in `tree` is to a string or binary type of a length that
/// there isn't, or to a `UUID`: the engine holds one as 16 bytes, which are to
/// be a timestamp (ADR 0016), and makes one of a `BINARY`, which Snowflake
/// doesn't (recorded 2026-12-27).
///
/// # Errors
/// `001810` for a string and `001816` for bytes; `SNOWMOCK-0001` for a `UUID`.
pub(crate) fn check_casts(tree: &impl Visit) -> SfResult<()> {
    use sqlparser::ast::{DataType, TypedString};

    let checked = visit_expressions(tree, |expr| match expr {
        Expr::Cast {
            data_type: DataType::Uuid,
            ..
        }
        | Expr::TypedString(TypedString {
            data_type: DataType::Uuid,
            ..
        }) => ControlFlow::Break(SfError::not_supported("the type UUID")),
        Expr::Cast { data_type, .. } => match sf_type(&data_type.to_string()) {
            Err(e) if matches!(&*e.code, "001810" | "001816") => ControlFlow::Break(e),
            _ => ControlFlow::Continue(()),
        },
        _ => ControlFlow::Continue(()),
    });
    match checked {
        ControlFlow::Break(e) => Err(e),
        ControlFlow::Continue(()) => Ok(()),
    }
}

/// Maps a data type as written (`sqlparser`'s `DataType` rendered to text).
///
/// # Errors
/// `002040` for a type snowmock doesn't know, and those of [`check_casts`] for
/// a length that there isn't.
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
    let nums: Vec<u64> = if args.is_empty() {
        Vec::new()
    } else {
        args.split(',')
            .map(|a| a.trim().parse::<u64>().map_err(|_| invalid(text)))
            .collect::<SfResult<_>>()?
    };
    let small = |i: usize, default: u8| -> SfResult<u8> {
        nums.get(i)
            .map_or(Ok(default), |n| u8::try_from(*n).map_err(|_| invalid(text)))
    };
    let length = |default: u32| nums.first().map_or(Ok(default), |n| characters(*n));
    let bytes = |default: u32| nums.first().map_or(Ok(default), |n| binary(*n));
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
            length: length(MAX_VARCHAR_LENGTH)?,
        },
        ("CHAR" | "CHARACTER" | "NCHAR", None) => SfType::Varchar { length: length(1)? },
        ("BINARY" | "VARBINARY", None) => SfType::Binary {
            length: bytes(MAX_BINARY_LENGTH)?,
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
            ("VARCHAR(134217728)", "VARCHAR(134217728)"),
            ("BINARY(67108864)", "BINARY(67108864)"),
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

    /// Recorded 2026-12-26 (query 01c951ad-c805-af85-0006-11ba000f0376).
    #[test]
    fn a_length_has_limits() {
        for (text, code, message) in [
            (
                "VARCHAR(134217729)",
                "001810",
                "Invalid character length: 134,217,729. Must be between 1 and 134,217,728.",
            ),
            (
                "CHAR(4294967296)",
                "001810",
                "Invalid character length: 4,294,967,296. Must be between 1 and 134,217,728.",
            ),
            (
                "VARCHAR(0)",
                "001810",
                "Invalid character length: 0. Must be between 1 and 134,217,728.",
            ),
            (
                "BINARY(67108865)",
                "001816",
                "Invalid binary length: 67,108,865. Must be between 1 and 67,108,864.",
            ),
            (
                "BINARY(0)",
                "001816",
                "Invalid binary length: 0. Must be between 1 and 67,108,864.",
            ),
        ] {
            let e = sf_type(text).unwrap_err();
            assert_eq!((&*e.code, &*e.sqlstate), (code, "42601"), "{text}");
            assert!(e.message.ends_with(message), "{}", e.message);
            for sql in [
                format!("select (select 'a'::{text}) from t"),
                format!("set z = 'a'::{text}"),
                format!("set (a, b) = (1, upper('q'::{text}))"),
                format!("set z = (select 'a'::{text})"),
                format!("copy into @s/y from (select x::{text} from t)"),
                format!("copy into @s/y from (select x from t) partition by (x::{text})"),
                format!("insert into t values ('a'::{text})"),
                format!("alter table t add column a {text}"),
            ] {
                let e = crate::compile(&sql).map(drop).unwrap_err();
                assert_eq!(e.code, code, "{sql}: {}", e.message);
            }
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
