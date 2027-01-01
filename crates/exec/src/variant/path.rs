//! Reading into a semi-structured value.
//!
//! | Function | Result |
//! | --- | --- |
//! | `get(v, key)` | the attribute `key` of an object or the element `key` of an array, as a `VARIANT`; NULL when there is none |
//! | `get_path(v, 'a.b[0]')` | the same for each step of a path |
//!
//! The query rewrite (`snowmock_sql`) turns `v:a.b`, `v['a']` and `v[0]` into
//! calls of `get`, one for each step.

use std::sync::Arc;

use arrow::array::{Array, ArrayRef, AsArray, StringBuilder};
use arrow::compute::cast;
use arrow::datatypes::{DataType, Decimal128Type, Field, FieldRef};
use datafusion::common::ScalarValue;
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::{
    ColumnarValue, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    TypeSignature, Volatility,
};
use snowmock_core::{SfError, SfResult};

use super::arrays::invalid_types;
use super::functions::{convertible, is_binary, values};
use super::json::{self, Json};
use super::{Kind, text_at};

pub(super) const GET: &str = "get";
pub(super) const GET_PATH: &str = "get_path";

/// The functions of this module.
pub(super) const NAMES: [&str; 2] = [GET, GET_PATH];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Which {
    Get,
    GetPath,
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Function {
    which: Which,
    signature: Signature,
}

fn function(which: Which) -> ScalarUDF {
    ScalarUDF::from(Function {
        which,
        signature: Signature::one_of(
            vec![TypeSignature::VariadicAny, TypeSignature::Nullary],
            Volatility::Immutable,
        ),
    })
}

/// The functions to register in every engine session.
pub(super) fn functions() -> Vec<ScalarUDF> {
    [Which::Get, Which::GetPath]
        .into_iter()
        .map(function)
        .collect()
}

fn sf(e: SfError) -> DataFusionError {
    DataFusionError::External(Box::new(e))
}

fn is_text(t: &DataType) -> bool {
    matches!(t, DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View)
}

/// One step into a value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Key {
    /// An object's attribute.
    Name(String),
    /// An array's element, counted from 0.
    Index(i128),
}

/// The value one step into `value`, if there is one.
fn step(value: Json, key: &Key) -> Option<Json> {
    match (value, key) {
        (Json::Object(mut pairs), Key::Name(name)) => pairs
            .binary_search_by(|(k, _)| k.as_str().cmp(name))
            .ok()
            .map(|at| pairs.swap_remove(at).1),
        (Json::Array(mut items), Key::Index(index)) => usize::try_from(*index)
            .ok()
            .filter(|i| *i < items.len())
            .map(|i| items.swap_remove(i)),
        _ => None,
    }
}

/// The value at the end of `keys`; a place that a SQL NULL holds in an array
/// has none.
pub(super) fn walk(value: Json, keys: &[Key]) -> Option<Json> {
    keys.iter()
        .try_fold(value, step)
        .filter(|v| *v != Json::Undefined)
}

/// A path that is none, as Snowflake says why (recorded 2026-12-25). `at` is
/// how many characters are before the place.
fn bad_path(path: &str, code: &str, reason: &str, at: usize) -> SfError {
    SfError::new(
        code,
        "22023",
        format!("Invalid extraction path '{path}': {reason} at position {at}."),
    )
}

/// A quoted name starting at `chars[at]`, and where it ends. A backslash
/// takes the next character as it is.
fn quoted(chars: &[char], at: usize) -> Option<(String, usize)> {
    let quote = *chars.get(at)?;
    let mut name = String::new();
    let mut i = at + 1;
    while let Some(&c) = chars.get(i) {
        if c == quote {
            return Some((name, i + 1));
        }
        if c == '\\' {
            i += 1;
            name.push(*chars.get(i)?);
        } else {
            name.push(c);
        }
        i += 1;
    }
    None
}

/// The steps of a path such as `a.b[0]`, `a:b`, `['a']["b"]` or `"a".b`.
pub(super) fn parse_path(path: &str) -> SfResult<Vec<Key>> {
    let chars: Vec<char> = path.chars().collect();
    let token = |at| bad_path(path, "001851", "invalid token", at);
    let bracket = || bad_path(path, "001849", "dangling square bracket", chars.len());
    let ends_name = |c: char| matches!(c, '.' | ':' | '[' | ']' | '"' | '\'' | ' ');
    let mut keys = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '[' => {
                let start = i + 1;
                let (key, end) = match chars.get(start) {
                    None => return Err(bracket()),
                    Some('\'' | '"') => {
                        let (name, end) = quoted(&chars, start).ok_or_else(|| token(start))?;
                        (Key::Name(name), end)
                    }
                    Some(_) => {
                        let end = (start..chars.len())
                            .find(|&j| !chars[j].is_alphanumeric())
                            .unwrap_or(chars.len());
                        let digits: String = chars[start..end].iter().collect();
                        let index = digits.parse().map_err(|_| {
                            bad_path(path, "001841", "invalid number", end.max(start + 1))
                        })?;
                        (Key::Index(index), end)
                    }
                };
                match chars.get(end) {
                    Some(']') => {}
                    None => return Err(bracket()),
                    Some(_) => return Err(token(end)),
                }
                keys.push(key);
                i = end + 1;
            }
            c => {
                // A name follows the start of the path or a separator.
                let start = match c {
                    '.' | ':' if !keys.is_empty() => i + 1,
                    '.' | ':' => return Err(token(i)),
                    _ if keys.is_empty() => i,
                    _ => {
                        let next = (i..chars.len()).find(|&j| chars[j] != ' ');
                        return Err(token(next.unwrap_or(chars.len())));
                    }
                };
                if start == chars.len() {
                    return Err(bad_path(path, "001853", "dangling dot", start));
                }
                let (name, end) = if chars[start] == '"' {
                    quoted(&chars, start).ok_or_else(|| token(start))?
                } else {
                    let end = (start..chars.len())
                        .find(|&j| ends_name(chars[j]))
                        .unwrap_or(chars.len());
                    (chars[start..end].iter().collect(), end)
                };
                if name.is_empty() && end == start {
                    let reason = "empty (unquoted) field name";
                    return Err(bad_path(path, "001842", reason, start));
                }
                keys.push(Key::Name(name));
                i = end;
            }
        }
    }
    if keys.is_empty() {
        return Err(bad_name(path));
    }
    Ok(keys)
}

/// Each row's key. A `NUMBER` is an index, rounded. Any other value is a name,
/// the text that it has: a `FLOAT` of 1 finds the attribute `1` of an object
/// and no element of an array, and neither does a `VARIANT` with a 1 (recorded
/// 2027-01-01, #1716).
fn keys(array: &ArrayRef) -> SfResult<Vec<Option<Key>>> {
    let internal = |e| SfError::internal(format!("key: {e}"));
    if is_text(array.data_type()) {
        let text = cast(array, &DataType::Utf8).map_err(internal)?;
        let text = text.as_string::<i32>();
        return Ok((0..text.len())
            .map(|i| text.is_valid(i).then(|| Key::Name(text.value(i).into())))
            .collect());
    }
    if let DataType::Decimal128(_, 0) = array.data_type() {
        let numbers = array.as_primitive::<Decimal128Type>();
        return Ok((0..numbers.len())
            .map(|i| numbers.is_valid(i).then(|| Key::Index(numbers.value(i))))
            .collect());
    }
    if is_index(array.data_type()) {
        let numbers = cast(array, &DataType::Decimal128(38, 0)).map_err(internal)?;
        let numbers = numbers.as_primitive::<Decimal128Type>();
        return Ok(numbers.iter().map(|n| n.map(Key::Index)).collect());
    }
    let names = values(array)?.into_iter();
    Ok(names
        .map(|v| v.and_then(Json::varchar).map(Key::Name))
        .collect())
}

/// Whether a key of this type is an index.
fn is_index(t: &DataType) -> bool {
    t.is_numeric() && !t.is_floating()
}

/// The steps of each row's path, of a `GET_PATH` whose path isn't constant.
/// Any path that is none is `100073` there, also beside a NULL value
/// (recorded 2026-12-30).
fn row_paths(array: &ArrayRef) -> SfResult<Vec<Option<Vec<Key>>>> {
    let text = cast(array, &DataType::Utf8).map_err(|e| SfError::internal(format!("path: {e}")))?;
    let text = text.as_string::<i32>();
    (0..text.len())
        .map(|i| {
            text.is_valid(i)
                .then(|| parse_path(text.value(i)).map_err(|_| bad_name(text.value(i))))
                .transpose()
        })
        .collect()
}

/// `100073`: `path` names nothing.
fn bad_name(path: &str) -> SfError {
    SfError::new(
        "100073",
        "22000",
        format!("Bad compound object's field path name '{path}' in GET_PATH"),
    )
}

/// Snowflake's error for a call with the wrong number of arguments.
fn arity(name: &str, expected: usize, got: usize) -> DataFusionError {
    let (code, what) = if got < expected {
        ("000938", "not enough")
    } else {
        ("000939", "too many")
    };
    sf(SfError::new(
        code,
        "22023",
        format!(
            "SQL compilation error: error line 0 at position 0\n{what} arguments for function [{}], expected {expected}, got {got}",
            name.to_ascii_uppercase()
        ),
    ))
}

impl Function {
    /// Fails a call that the function can't answer, from its arguments.
    fn check(&self, args: &ReturnFieldArgs) -> Result<()> {
        let [value, key] = args.arg_fields else {
            return Err(arity(self.name(), 2, args.arg_fields.len()));
        };
        let null = |t: &DataType| *t == DataType::Null;
        let key = key.data_type();
        let known = match self.which {
            Which::Get => {
                let nested = matches!(Kind::of(key), Some(Kind::Array | Kind::Object));
                convertible(key) && !(nested || is_binary(key) || crate::uuid_type::is_uuid(key))
            }
            Which::GetPath => is_text(key),
        };
        // A number or a boolean is taken for a VARIANT, in which a path leads
        // nowhere. A text or a date isn't (recorded 2027-01-01, #1716).
        let value_type = value.data_type();
        let scalar = value_type.is_numeric() || *value_type == DataType::Boolean;
        if !(Kind::of(value_type).is_some() || scalar || null(value_type)) || !(known || null(key))
        {
            return Err(sf(invalid_types(self.name(), args)));
        }
        // A constant index before the first element.
        if let (Which::Get, Some(index)) = (self.which, args.scalar_arguments[1])
            && is_index(&index.data_type())
            && let Ok(ScalarValue::Decimal128(Some(index), ..)) =
                index.cast_to(&DataType::Decimal128(38, 0))
            && index < 0
        {
            return Err(sf(SfError::new(
                "001852",
                "22023",
                format!(
                    "Invalid extraction path '{index}': array index {index} is off limits; must be between 0 and 2,147,483,647."
                ),
            )));
        }
        Ok(())
    }
}

impl ScalarUDFImpl for Function {
    fn name(&self) -> &'static str {
        match self.which {
            Which::Get => GET,
            Which::GetPath => GET_PATH,
        }
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        datafusion::common::internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        self.check(&args)?;
        Ok(Arc::new(Field::new(
            self.name(),
            Kind::Variant.data_type(),
            true,
        )))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let [value, other] = args.args.as_slice() else {
            return Err(arity(self.name(), 2, args.args.len()));
        };
        let values = value.to_array(args.number_rows)?;
        let n = values.len();
        // A NULL value: every row is NULL, whatever the other argument is.
        let column = Kind::of(values.data_type()).map(|_| values.as_struct());
        let value_at = |i: usize| -> SfResult<Option<Json>> {
            column
                .and_then(|c| text_at(c, i))
                .map(json::read)
                .transpose()
        };
        let keys: Vec<Option<Vec<Key>>> = if self.which == Which::Get {
            keys(&other.to_array(n)?)
                .map_err(sf)?
                .into_iter()
                .map(|k| k.map(|k| vec![k]))
                .collect()
        } else if let ColumnarValue::Scalar(path) = other {
            let path = match path.try_as_str() {
                Some(Some(path)) => Some(parse_path(path).map_err(sf)?),
                _ => None,
            };
            vec![path; n]
        } else {
            row_paths(&other.to_array(n)?).map_err(sf)?
        };
        let mut out = StringBuilder::new();
        for (i, keys) in keys.iter().enumerate() {
            let found = match (value_at(i).map_err(sf)?, keys) {
                (Some(value), Some(keys)) => walk(value, keys),
                _ => None,
            };
            out.append_option(found.map(|v| v.stored()));
        }
        let out = Kind::Variant.column(out.finish());
        Ok(ColumnarValue::Array(out))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn name(n: &str) -> Key {
        Key::Name(n.into())
    }

    #[test]
    fn paths_are_names_and_indexes() {
        assert_eq!(
            parse_path("a.b[0]").unwrap(),
            [name("a"), name("b"), Key::Index(0)]
        );
        assert_eq!(
            parse_path("vehicle[0]:make").unwrap(),
            [name("vehicle"), Key::Index(0), name("make")]
        );
        assert_eq!(
            parse_path("['a'][\"b c\"].\"d.e\"[12]").unwrap(),
            [name("a"), name("b c"), name("d.e"), Key::Index(12)]
        );
        assert_eq!(parse_path("\"A b\".c").unwrap(), [name("A b"), name("c")]);
        assert_eq!(parse_path("['a\\'b']").unwrap(), [name("a'b")]);
        // Recorded 2026-12-25.
        for (path, code, reason) in [
            ("a b", "001851", "invalid token at position 2."),
            (".a", "001851", "invalid token at position 0."),
            ("a[", "001849", "dangling square bracket at position 2."),
            ("a[-1]", "001841", "invalid number at position 3."),
            ("a[x]", "001841", "invalid number at position 3."),
            (
                "a..b",
                "001842",
                "empty (unquoted) field name at position 2.",
            ),
            ("a.", "001853", "dangling dot at position 2."),
        ] {
            let e = parse_path(path).unwrap_err();
            let message = format!("Invalid extraction path '{path}': {reason}");
            assert_eq!((e.code.as_str(), e.message), (code, message));
        }
        assert_eq!(parse_path("").unwrap_err().code, "100073");
        for bad in ["a['b]", "a]", "[1]x"] {
            assert!(parse_path(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn steps_find_attributes_and_elements() {
        let value = || json::read(r#"{"a":{"b":[10,undefined,null]},"n":1}"#).unwrap();
        let at = |path: &str| walk(value(), &parse_path(path).unwrap()).map(|v| v.stored());
        assert_eq!(at("a.b[0]").as_deref(), Some("10"));
        assert_eq!(at("a.b[2]").as_deref(), Some("null"));
        assert_eq!(at("a.b[1]"), None);
        assert_eq!(at("a.b[3]"), None);
        assert_eq!(at("A"), None);
        assert_eq!(at("n.x"), None);
        assert_eq!(at("n[0]"), None);
        assert_eq!(at("a[0]"), None);
        assert_eq!(at("a").as_deref(), Some(r#"{"b":[10,undefined,null]}"#));
    }
}
