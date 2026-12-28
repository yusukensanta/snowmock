//! `SPACE`, `INSERT`, `SOUNDEX`, `SOUNDEX_P123` and `INITCAP`, and the number of `CHR`'s arguments. Recorded on Snowflake 2026-12-26 (#260):
//!
//! - `SPACE(n)` is `LPAD('', n, ' ')`, whose errors it has.
//! - `INSERT(s, position, length, new)` is `LEFT(s, position - 1) || new ||
//!   SUBSTR(s, position + length)`: the sums are what is rounded, so 1.5 and 1.5
//!   take one character away, and a sum below 0 counts from the end. It takes
//!   binary values too, both or none.
//! - `SOUNDEX` keeps the first character as it is, whatever it is, and adds the
//!   digits of the three next consonants. Two of one digit count once unless a
//!   vowel or `y` is between them; every other character is passed over.
//! - `SOUNDEX_P123` differs in one way: it forgets the digit of the first
//!   character, so the next consonant of that digit stays (2026-12-28, #1204).
//! - `INITCAP` starts a word after one of [`DELIMITERS`] only, or after one of
//!   the characters of its second argument, which has to be a constant.

use crate::typing::{IsBytes as _, TypeOf as _};
use std::sync::Arc;

use arrow::datatypes::DataType;
use datafusion::common::{DFSchema, internal_err, plan_err};
use datafusion::error::Result;
use datafusion::logical_expr::ColumnarValue;
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawScalarExpr};
use datafusion::logical_expr::{
    Expr, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, Volatility, lit,
};

use snowmock_core::SfError;

use crate::encodings::{Args, Out, Value, too_long};
use crate::int_args::{self, MAX_STRING};
use crate::mixed_bytes::{self, invalid_arguments, type_name, type_names};
use crate::variant::Kind;
use crate::week::{arity_error, sf};

const SPACE: &str = "space";
const INSERT: &str = "insert";
const SOUNDEX: &str = "soundex";
const SOUNDEX_P123: &str = "soundex_p123";
const INITCAP: &str = "initcap";

/// What ends a word for `INITCAP` without delimiters of its own. An apostrophe,
/// `=`, a backquote, a digit and other spaces than these don't.
const DELIMITERS: &str = " \t\n\r!?@\"^#$&~_,.:;+-*%/|\\[](){}<>";

/// The functions to register in every engine session.
pub(crate) fn functions() -> [ScalarUDF; 5] {
    [SPACE, INSERT, SOUNDEX, SOUNDEX_P123, INITCAP].map(|name| {
        ScalarUDF::from(TextFunction {
            name,
            signature: Signature::user_defined(Volatility::Immutable),
        })
    })
}

/// Checks the arguments of these functions when a call is planned, and plans
/// `SPACE` as an `LPAD`.
#[derive(Debug)]
pub(crate) struct Planner {
    lpad: Arc<ScalarUDF>,
    int_args: int_args::Planner,
}

impl Planner {
    pub(crate) fn new() -> Self {
        Self {
            lpad: Arc::new(crate::null_args::wrap(Arc::new(crate::byte_funcs::lpad()))),
            int_args: int_args::Planner::new(),
        }
    }

    /// `LPAD('', count, ' ')`.
    fn space(&self, count: Expr, schema: &DFSchema) -> Result<PlannerResult<RawScalarExpr>> {
        let ty = count.type_of(schema)?;
        if !(ty.is_numeric() || ty.is_string() || ty.is_null()) {
            let ty = type_name(&count, schema)?;
            let types = format!("VARCHAR(1), {ty}, VARCHAR(1)");
            return Err(invalid_arguments("LPAD", &types));
        }
        let call = RawScalarExpr {
            func: self.lpad.clone(),
            args: vec![lit(""), count, lit(" ")],
        };
        Ok(match self.int_args.plan_scalar(call, schema)? {
            PlannerResult::Original(call) => PlannerResult::Planned(call.func.call(call.args)),
            planned @ PlannerResult::Planned(_) => planned,
        })
    }
}

impl ExprPlanner for Planner {
    fn plan_scalar(
        &self,
        mut expr: RawScalarExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawScalarExpr>> {
        let (name, expected) = match expr.func.name() {
            // `CHAR` too. The engine has that function itself.
            name @ (SPACE | SOUNDEX | SOUNDEX_P123 | "chr") => (name.to_ascii_uppercase(), 1),
            name @ INSERT => (name.to_ascii_uppercase(), 4),
            INITCAP => {
                check_initcap(&expr.args, schema)?;
                return Ok(PlannerResult::Original(expr));
            }
            _ => return Ok(PlannerResult::Original(expr)),
        };
        if expr.args.len() != expected {
            return Err(arity_error(&name, expected, expr.args.len()));
        }
        match name.as_str() {
            "SPACE" => return self.space(expr.args.remove(0), schema),
            "SOUNDEX" | "SOUNDEX_P123" if is_nested(&expr.args[0], schema)? => {
                return Err(invalid_arguments(&name, &type_names(&expr.args, schema)?));
            }
            "SOUNDEX" | "SOUNDEX_P123" if expr.args[0].type_of(schema)?.is_bytes() => {
                return Err(invalid_arguments(&name, &type_names(&expr.args, schema)?));
            }
            "INSERT" => {
                let [value, position, length, new] = expr.args.as_slice() else {
                    return internal_err!("INSERT takes four arguments");
                };
                let (of, with) = (value.type_of(schema)?, new.type_of(schema)?);
                if of.is_bytes() != with.is_bytes() && !of.is_null() && !with.is_null() {
                    let types = type_names([value, new, value], schema)?;
                    return Err(invalid_arguments("||", &types));
                }
                for place in [position, length] {
                    let ty = place.type_of(schema)?;
                    if !(ty.is_numeric() || ty.is_string() || ty.is_null()) {
                        let types = type_names([value, place], schema)?;
                        return Err(invalid_arguments("SUBSTR", &types));
                    }
                }
                if is_nested(value, schema)? {
                    let types = type_names([value, position, length], schema)?;
                    return Err(invalid_arguments("SUBSTR", &types));
                }
                let (before, after) = self.int_args.around(position, length, schema)?;
                expr.args = vec![value.clone(), before, after, new.clone()];
            }
            _ => {}
        }
        Ok(PlannerResult::Original(expr))
    }
}

/// `INITCAP` takes a text and, if it likes, a constant with the delimiters.
fn check_initcap(args: &[Expr], schema: &DFSchema) -> Result<()> {
    let (text, delimiters) = match args {
        [text] => (text, None),
        [text, delimiters] => (text, Some(delimiters)),
        [] => return Err(arity_error("INITCAP", 1, 0)),
        _ => return Err(arity_error("INITCAP", 2, args.len())),
    };
    if is_nested(text, schema)? {
        return Err(invalid_arguments("INITCAP", &type_names(args, schema)?));
    }
    match delimiters {
        Some(e) if int_args::constant_value(e).is_none() => Err(sf(SfError::new(
            "001015",
            "22023",
            format!(
                "SQL compilation error:\nargument 1 to function INITCAP needs to be constant, \
                 found '{}'",
                mixed_bytes::written(e)
            ),
        ))),
        _ => Ok(()),
    }
}

/// `text` in lower case, but for the first character and each one after a
/// delimiter, which are in upper case.
fn initcap(text: &str, delimiters: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut starts = true;
    for c in text.chars() {
        if starts {
            out.extend(c.to_uppercase());
        } else {
            out.extend(c.to_lowercase());
        }
        starts = delimiters.contains(c);
    }
    out
}

/// Whether `expr` is an `OBJECT` or an `ARRAY`.
fn is_nested(expr: &Expr, schema: &DFSchema) -> Result<bool> {
    let kind = Kind::of(&expr.type_of(schema)?);
    Ok(matches!(kind, Some(Kind::Object | Kind::Array)))
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct TextFunction {
    name: &'static str,
    signature: Signature,
}

impl ScalarUDFImpl for TextFunction {
    fn name(&self) -> &str {
        self.name
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn coerce_types(&self, types: &[DataType]) -> Result<Vec<DataType>> {
        let is_text = |ty: &DataType| ty.is_string() || ty.is_null();
        if self.name == INITCAP {
            // The text can be a number, a date or a time, which the engine casts
            // as `::VARCHAR` writes it; the delimiters are a text.
            let text = types.first().and_then(crate::args::text_type);
            if text.is_none() || !types.iter().skip(1).all(is_text) {
                return plan_err!("INITCAP of {types:?}");
            }
            return Ok(vec![DataType::Utf8; types.len()]);
        }
        let value = if self.name == INSERT && types.iter().any(DataType::is_bytes) {
            DataType::Binary
        } else {
            DataType::Utf8
        };
        Ok((0..types.len())
            .map(|i| match i {
                1 | 2 => DataType::Int64,
                _ => value.clone(),
            })
            .collect())
    }

    fn return_type(&self, types: &[DataType]) -> Result<DataType> {
        Ok(match types.first() {
            Some(ty) if ty.is_bytes() => DataType::Binary,
            _ => DataType::Utf8,
        })
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let ty = args.return_field.data_type().clone();
        let args = Args::new(&args)?;
        let mut out = Out::new(&ty)?;
        for row in 0..args.rows {
            if args.any_null(row) {
                out.push_null();
                continue;
            }
            // `INITCAP`'s second argument is a text.
            let (before, after) = if self.name == INITCAP {
                (None, None)
            } else {
                (args.number(1, row), args.number(2, row))
            };
            let value = match (self.name, args.text(0, row), before, after) {
                (INITCAP, Some(text), ..) => {
                    let delimiters = args.text(1, row).unwrap_or(DELIMITERS);
                    Value::Text(initcap(text, delimiters))
                }
                (SOUNDEX, Some(text), ..) => Value::Text(soundex(text, true)),
                (SOUNDEX_P123, Some(text), ..) => Value::Text(soundex(text, false)),
                (INSERT, Some(text), Some(before), Some(after)) => {
                    let length = if text.is_ascii() {
                        text.len()
                    } else {
                        text.chars().count()
                    };
                    let place = |i: usize| {
                        if length == text.len() {
                            i
                        } else {
                            text.char_indices().nth(i).map_or(text.len(), |(at, _)| at)
                        }
                    };
                    let (before, after) = kept(length, before, after);
                    let new = args.text(3, row).unwrap_or_default();
                    let out = [&text[..place(before)], new, &text[place(after)..]].concat();
                    let longest = MAX_STRING as usize;
                    if out.len() > longest && out.chars().count() > longest {
                        return Err(too_long(&out, "CONCAT"));
                    }
                    Value::Text(out)
                }
                (INSERT, None, Some(before), Some(after)) => {
                    let bytes = args.bytes(0, row).unwrap_or_default();
                    let (before, after) = kept(bytes.len(), before, after);
                    let new = args.bytes(3, row).unwrap_or_default();
                    let out = [&bytes[..before], new, &bytes[after..]].concat();
                    if out.len() > snowmock_sql::CAST_BINARY_LENGTH as usize {
                        let start = snowmock_core::civil::hex_text(&out[..200]);
                        return Err(sf(SfError::new(
                            "100145",
                            "22000",
                            format!(
                                "Binary value '{start}...' is too long and would be truncated in \
                                 'CONCAT'"
                            ),
                        )));
                    }
                    Value::Bytes(out)
                }
                _ => return internal_err!("{} of values of other types", self.name),
            };
            out.push(value)?;
        }
        args.finish(out.finish())
    }
}

/// Of a value `length` long, how much `LEFT(value, before)` keeps, and where
/// `SUBSTR(value, after)` starts, from 0.
fn kept(length: usize, before: i64, after: i64) -> (usize, usize) {
    let size = |n: i64| usize::try_from(n).unwrap_or(0);
    let start = match after {
        0.. => size(after.saturating_sub(1)),
        // From the end; one before the start is past the end.
        _ => length
            .checked_sub(usize::try_from(after.unsigned_abs()).unwrap_or(usize::MAX))
            .unwrap_or(length),
    };
    (size(before).min(length), start.min(length))
}

/// What a character is to `SOUNDEX`.
enum Sound {
    Digit(char),
    Vowel,
    None,
}

fn sound(c: char) -> Sound {
    Sound::Digit(match c.to_ascii_lowercase() {
        'b' | 'f' | 'p' | 'v' => '1',
        'c' | 'g' | 'j' | 'k' | 'q' | 's' | 'x' | 'z' => '2',
        'd' | 't' => '3',
        'l' => '4',
        'm' | 'n' => '5',
        'r' => '6',
        'a' | 'e' | 'i' | 'o' | 'u' | 'y' => return Sound::Vowel,
        _ => return Sound::None,
    })
}

/// `SOUNDEX`, or without `first_counts` `SOUNDEX_P123`, which forgets the
/// digit of the first character: `Pfister` is `P236` and `P123`.
fn soundex(text: &str, first_counts: bool) -> String {
    let mut characters = text.chars();
    let first = characters.next();
    let mut last = match first.map(sound) {
        Some(Sound::Digit(digit)) if first_counts => Some(digit),
        _ => None,
    };
    let mut out: String = first.into_iter().collect();
    let mut length = out.chars().count();
    for c in characters {
        if length == 4 {
            break;
        }
        match sound(c) {
            Sound::Digit(digit) => {
                if last != Some(digit) {
                    out.push(digit);
                    length += 1;
                }
                last = Some(digit);
            }
            Sound::Vowel => last = None,
            Sound::None => {}
        }
    }
    out.extend(std::iter::repeat_n('0', 4 - length));
    out
}

#[cfg(test)]
mod tests {
    use super::soundex;

    /// Recorded on Snowflake 2026-12-28.
    #[test]
    fn the_second_letter_stays_in_p123() {
        for (text, plain, p123) in [
            ("Pfister", "P236", "P123"),
            ("Lloyd", "L300", "L430"),
            ("BFPV", "B000", "B100"),
            ("Bhb", "B000", "B100"),
            ("Ashcraft", "A261", "A261"),
            ("a-b b", "a100", "a100"),
        ] {
            assert_eq!(soundex(text, true), plain, "{text}");
            assert_eq!(soundex(text, false), p123, "{text}");
        }
        for (text, p123) in [("Scott", "S230"), ("123abc", "1120"), ("", "0000")] {
            assert_eq!(soundex(text, false), p123, "{text}");
        }
    }
}
