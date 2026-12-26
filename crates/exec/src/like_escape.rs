//! The pattern of a `LIKE` or `ILIKE` with another escape character than the
//! backslash, which the engine can't have: `snowmock-sql` turns it into a call of
//! `snowmock_like_escape(pattern, escape)`, and this writes the pattern with
//! backslashes (#555).
//!
//! Recorded on Snowflake on 2026-12-26: the character before `%`, `_` or itself
//! makes that character plain, before any other it is dropped, and a backslash is
//! plain text. What Snowflake answers for a pattern that ends in it depends on
//! the pattern and the value, so that is refused.

use std::sync::Arc;

use arrow::array::{Array, ArrayRef, AsArray, StringArray};
use arrow::datatypes::DataType;
use datafusion::error::Result;
use datafusion::logical_expr::{
    ColumnarValue, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, Volatility,
};
use snowmock_core::{SfError, SfResult};

use crate::int_args::sf;

pub(crate) fn function() -> ScalarUDF {
    ScalarUDF::from(LikeEscape {
        signature: Signature::any(2, Volatility::Immutable),
    })
}

/// `pattern` with the backslash for its escape character.
fn translate(pattern: &str, escape: char) -> SfResult<String> {
    let mut translated = String::with_capacity(pattern.len());
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        if c != escape {
            if c == '\\' {
                translated.push('\\');
            }
            translated.push(c);
            continue;
        }
        let Some(plain) = chars.next() else {
            return Err(SfError::not_supported(
                "a LIKE pattern that ends in its escape character",
            ));
        };
        if matches!(plain, '%' | '_' | '\\') {
            translated.push('\\');
        }
        translated.push(plain);
    }
    Ok(translated)
}

/// The one character of `text`, the value of `ESCAPE`.
fn character(text: &str) -> SfResult<char> {
    let mut chars = text.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => Ok(c),
        _ => Err(SfError::new(
            "001008",
            "22023",
            format!("SQL compilation error:\ninvalid value ['{text}'] for parameter 'escape'"),
        )),
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct LikeEscape {
    signature: Signature,
}

impl ScalarUDFImpl for LikeEscape {
    fn name(&self) -> &'static str {
        snowmock_sql::LIKE_ESCAPE
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        Ok(DataType::Utf8)
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let rows = args.number_rows;
        let [patterns, escapes] = ColumnarValue::values_to_arrays(&args.args)?
            .try_into()
            .map_err(|_| {
                sf(SfError::internal(
                    "snowmock_like_escape takes two arguments",
                ))
            })?;
        let text = |array: &ArrayRef| arrow::compute::cast(array, &DataType::Utf8);
        let (patterns, escapes) = (text(&patterns)?, text(&escapes)?);
        let (patterns, escapes) = (patterns.as_string::<i32>(), escapes.as_string::<i32>());
        let mut translated = Vec::with_capacity(rows);
        for row in 0..rows {
            // A NULL escape character makes the answer NULL.
            if escapes.is_null(row) {
                translated.push(None);
                continue;
            }
            let escape = character(escapes.value(row)).map_err(sf)?;
            translated.push(if patterns.is_null(row) {
                None
            } else {
                Some(translate(patterns.value(row), escape).map_err(sf)?)
            });
        }
        Ok(ColumnarValue::Array(Arc::new(StringArray::from(
            translated,
        ))))
    }
}
