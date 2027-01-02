//! `POSITION` (also as `CHARINDEX`), `ASCII` and `TRANSLATE`.
//!
//! `POSITION(part, text[, start])` gives the place of the first `part` in `text`
//! at or after `start`, counted in characters from 1, or 0 if there is none
//! (recorded on Snowflake, #384). A `start` below 1 is 1, and from one after the last
//! character even an empty `part` isn't found. The engine's
//! `position` is its `strpos`, which takes the text first and no start.
//!
//! `ASCII` gives the first byte of the text in UTF-8, where the engine gives
//! the first character's code point.
//!
//! `TRANSLATE(text, from, to)` writes the characters of `from` as those of `to`, and
//! leaves out the ones that `to` is too short for. Of a character that is twice in
//! `from` the last one counts, and a `to` with more characters than `from` fails with
//! `100078` (recorded 2027-01-02, #1716). The engine's takes the first one, ignores the
//! rest of `to`, and counts an accent with its letter.

use std::collections::HashMap;
use std::sync::Arc;

use arrow::array::{AsArray, Int32Array, Int64Array, StringArray};
use arrow::datatypes::DataType;
use datafusion::common::{ScalarValue, plan_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::{
    ColumnarValue, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, Volatility,
};
use snowmock_core::SfError;

use crate::args::{self, Integers, Texts, text_type};
use crate::typing::IsBytes as _;

pub(crate) fn ascii() -> ScalarUDF {
    ScalarUDF::from(Ascii::new())
}

pub(crate) fn position() -> ScalarUDF {
    ScalarUDF::from(Position::new())
}

pub(crate) fn translate() -> ScalarUDF {
    ScalarUDF::from(Translate {
        signature: Signature::user_defined(Volatility::Immutable),
    })
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Translate {
    signature: Signature,
}

/// What a character is written as, `None` for nothing.
type Alphabet = HashMap<char, Option<char>>;

fn alphabet(from: &str, to: &str) -> Result<Alphabet> {
    let mut to = to.chars();
    let pairs = from.chars().map(|c| (c, to.next())).collect();
    if to.next().is_some() {
        let message = "String '(target alphabet)' is too long and would be truncated";
        let error = SfError::new("100078", "22000", message);
        return Err(DataFusionError::External(Box::new(error)));
    }
    Ok(pairs)
}

impl ScalarUDFImpl for Translate {
    fn name(&self) -> &'static str {
        "translate"
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn coerce_types(&self, types: &[DataType]) -> Result<Vec<DataType>> {
        if types.len() != 3 {
            return plan_err!("TRANSLATE takes 3 arguments, not {}", types.len());
        }
        let text = |ty| text_type(ty).map_or_else(|| plan_err!("TRANSLATE of {ty}"), Ok);
        types.iter().map(text).collect()
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        Ok(DataType::Utf8)
    }

    fn is_strict(&self) -> bool {
        true
    }

    fn invoke_with_args(&self, call: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let text = Texts::new(&call.args[0])?;
        let from = Texts::new(&call.args[1])?;
        let to = Texts::new(&call.args[2])?;
        args::result(&call.args, call.number_rows, |rows| {
            // The alphabets are mostly the same in each row.
            let mut last: Option<(&str, &str, Alphabet)> = None;
            let mut out = Vec::with_capacity(rows);
            for row in 0..rows {
                let (Some(text), Some(from), Some(to)) =
                    (text.get(row), from.get(row), to.get(row))
                else {
                    out.push(None);
                    continue;
                };
                let (.., pairs) = match &mut last {
                    Some(last) if last.0 == from && last.1 == to => last,
                    last => last.insert((from, to, alphabet(from, to)?)),
                };
                let written = |c: char| pairs.get(&c).copied().unwrap_or(Some(c));
                out.push(Some(text.chars().filter_map(written).collect::<String>()));
            }
            Ok(Arc::new(StringArray::from(out)))
        })
    }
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

/// A binary value as a text with a character for each byte, in which [`find`] counts
/// bytes (recorded 2027-01-02, #1716). Another value as it is.
fn searchable(value: &ColumnarValue) -> Result<ColumnarValue> {
    if !value.data_type().is_bytes() {
        return Ok(value.clone());
    }
    let array = value.to_array(1)?;
    let array = arrow::compute::cast(&array, &DataType::Binary)?;
    let text = |bytes: &[u8]| bytes.iter().map(|b| char::from(*b)).collect::<String>();
    let values = array.as_binary::<i32>().iter();
    let texts: StringArray = values.map(|v| v.map(text)).collect();
    Ok(match value {
        ColumnarValue::Scalar(_) => ColumnarValue::Scalar(ScalarValue::try_from_array(&texts, 0)?),
        ColumnarValue::Array(_) => ColumnarValue::Array(Arc::new(texts)),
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
        let bytes = |ty: &DataType| ty.is_bytes() || ty.is_null();
        let searched = if bytes(part) && bytes(text) && !(part.is_null() && text.is_null()) {
            (Some(DataType::Binary), Some(DataType::Binary))
        } else {
            (text_type(part), text_type(text))
        };
        let (Some(part), Some(text)) = searched else {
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
        let part = Texts::new(&searchable(&call.args[0])?)?;
        let text = Texts::new(&searchable(&call.args[1])?)?;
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
