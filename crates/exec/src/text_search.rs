//! `POSITION` (also as `CHARINDEX`) and `ASCII`.
//!
//! `POSITION(part, text[, start])` gives the place of the first `part` in `text`
//! at or after `start`, counted in characters from 1, or 0 if there is none
//! (recorded on Snowflake, #384). A `start` below 1 is 1, and from one after the last
//! character even an empty `part` isn't found. The engine's
//! `position` is its `strpos`, which takes the text first and no start.
//!
//! `ASCII` gives the first byte of the text in UTF-8, where the engine gives
//! the first character's code point.

use std::sync::Arc;

use arrow::array::{Int32Array, Int64Array};
use arrow::datatypes::DataType;
use datafusion::common::plan_err;
use datafusion::error::Result;
use datafusion::logical_expr::{
    ColumnarValue, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, Volatility,
};

use crate::args::{self, Integers, Texts, text_type};

pub(crate) fn ascii() -> ScalarUDF {
    ScalarUDF::from(Ascii::new())
}

pub(crate) fn position() -> ScalarUDF {
    ScalarUDF::from(Position::new())
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Position {
    signature: Signature,
    aliases: Vec<String>,
}

impl Position {
    fn new() -> Self {
        Self {
            signature: Signature::user_defined(Volatility::Immutable),
            aliases: vec!["charindex".into()],
        }
    }
}

/// Where `part` starts in `text` at or after its character `start`.
fn find(part: &str, text: &str, start: i64) -> i64 {
    let skipped = usize::try_from(start - 1).unwrap_or(0);
    let from = if skipped == 0 {
        Some(0)
    } else if text.is_ascii() {
        (skipped < text.len()).then_some(skipped)
    } else {
        text.char_indices().map(|(at, _)| at).nth(skipped)
    };
    let found = from.and_then(|from| Some(from + text[from..].find(part)?));
    found.map_or(0, |at| {
        i64::try_from(text[..at].chars().count() + 1).unwrap_or(i64::MAX)
    })
}

impl ScalarUDFImpl for Position {
    fn name(&self) -> &'static str {
        "position"
    }

    fn aliases(&self) -> &[String] {
        &self.aliases
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn coerce_types(&self, types: &[DataType]) -> Result<Vec<DataType>> {
        let ([part, text] | [part, text, _]) = types else {
            return plan_err!("POSITION takes 2 or 3 arguments, not {}", types.len());
        };
        let (Some(part), Some(text)) = (text_type(part), text_type(text)) else {
            return plan_err!("POSITION of {part} in {text}");
        };
        let start = types.get(2).map(|_| DataType::Int64);
        Ok([part, text].into_iter().chain(start).collect())
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        Ok(DataType::Int64)
    }

    fn is_strict(&self) -> bool {
        true
    }

    fn invoke_with_args(&self, call: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let part = Texts::new(&call.args[0])?;
        let text = Texts::new(&call.args[1])?;
        let start = call.args.get(2).map(Integers::new).transpose()?;
        let start = start.unwrap_or(Integers::One(Some(1)));
        args::result(&call.args, call.number_rows, |rows| {
            let found =
                (0..rows).map(|row| Some(find(part.get(row)?, text.get(row)?, start.get(row)?)));
            Ok(Arc::new(found.collect::<Int64Array>()))
        })
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Ascii {
    signature: Signature,
}

impl Ascii {
    fn new() -> Self {
        Self {
            signature: Signature::user_defined(Volatility::Immutable),
        }
    }
}

impl ScalarUDFImpl for Ascii {
    fn name(&self) -> &'static str {
        "ascii"
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn coerce_types(&self, types: &[DataType]) -> Result<Vec<DataType>> {
        let [ty] = types else {
            return plan_err!("ASCII takes 1 argument, not {}", types.len());
        };
        let Some(text) = text_type(ty) else {
            return plan_err!("ASCII of {ty}");
        };
        Ok(vec![text])
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        Ok(DataType::Int32)
    }

    fn is_strict(&self) -> bool {
        true
    }

    fn invoke_with_args(&self, call: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let text = Texts::new(&call.args[0])?;
        args::result(&call.args, call.number_rows, |rows| {
            let first = |text: &str| i32::from(text.bytes().next().unwrap_or(0));
            let bytes = (0..rows).map(|row| text.get(row).map(first));
            Ok(Arc::new(bytes.collect::<Int32Array>()))
        })
    }
}
