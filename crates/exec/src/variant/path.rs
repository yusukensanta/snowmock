//! Reading into a semi-structured value, and comparing one with a scalar.
//!
//! | Function | Result |
//! | --- | --- |
//! | `get(v, key)` | the attribute `key` of an object or the element `key` of an array, as a `VARIANT`; NULL when there is none |
//! | `get_path(v, 'a.b[0]')` | the same for each step of a constant path |
//! | `snowmock_variant_compare(v, x)` | -1, 0 or 1: how the value inside `v` compares with the scalar `x` ([`super::rewrite`]) |
//!
//! The query rewrite (`snowmock_sql`) turns `v:a.b`, `v['a']` and `v[0]` into
//! calls of `get`, one for each step.

use std::cmp::Ordering;
use std::sync::Arc;

use arrow::array::{Array, ArrayRef, AsArray, Int8Builder, StringBuilder};
use arrow::compute::cast;
use arrow::datatypes::{DataType, Decimal128Type, Field, FieldRef, Float64Type, Int64Type};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::{
    ColumnarValue, Expr, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    TypeSignature, Volatility,
};
use snowmock_core::{SfError, SfResult, Value};

use super::json::{self, Json, Number};
use super::{Kind, failed_cast, text_at};

pub(super) const GET: &str = "get";
pub(super) const GET_PATH: &str = "get_path";
pub(super) const COMPARE: &str = "snowmock_variant_compare";

/// The functions of this module.
pub(super) const NAMES: [&str; 3] = [GET, GET_PATH, COMPARE];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Which {
    Get,
    GetPath,
    Compare,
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
    [Which::Get, Which::GetPath, Which::Compare]
        .into_iter()
        .map(function)
        .collect()
}

/// A call of `snowmock_variant_compare` over a `VARIANT` and a scalar.
pub(super) fn compare_call(variant: Expr, scalar: Expr) -> Expr {
    Arc::new(function(Which::Compare)).call(vec![variant, scalar])
}

fn sf(e: SfError) -> DataFusionError {
    DataFusionError::External(Box::new(e))
}

fn is_text(t: &DataType) -> bool {
    matches!(t, DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View)
}

/// Whether a value of this type is a whole number.
fn is_index(t: &DataType) -> bool {
    t.is_integer() || matches!(t, DataType::Decimal128(_, 0))
}

fn is_number(t: &DataType) -> bool {
    t.is_integer()
        || matches!(
            t,
            DataType::Decimal128(..) | DataType::Float32 | DataType::Float64
        )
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

fn bad_path(path: &str) -> SfError {
    SfError::not_supported(format!("the path '{path}' in GET_PATH"))
}

/// A quoted name starting at `chars[at]`, and where it ends.
fn quoted(chars: &[char], at: usize) -> Option<(String, usize)> {
    let quote = *chars.get(at)?;
    let mut name = String::new();
    let mut i = at + 1;
    while let Some(&c) = chars.get(i) {
        if c == quote {
            return Some((name, i + 1));
        }
        // Escapes inside a quoted name are not settled: refuse them.
        if c == '\\' {
            return None;
        }
        name.push(c);
        i += 1;
    }
    None
}

/// The steps of a path such as `a.b[0]`, `a:b`, `['a']["b"]` or `"a".b`.
pub(super) fn parse_path(path: &str) -> SfResult<Vec<Key>> {
    let chars: Vec<char> = path.chars().collect();
    let mut keys = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '[' => {
                let (key, end) = if matches!(chars.get(i + 1), Some('\'' | '"')) {
                    let (name, end) = quoted(&chars, i + 1).ok_or_else(|| bad_path(path))?;
                    (Key::Name(name), end)
                } else {
                    let end = (i + 1..chars.len())
                        .find(|&j| !chars[j].is_ascii_digit())
                        .unwrap_or(chars.len());
                    let digits: String = chars[i + 1..end].iter().collect();
                    (Key::Index(digits.parse().map_err(|_| bad_path(path))?), end)
                };
                if chars.get(end) != Some(&']') {
                    return Err(bad_path(path));
                }
                keys.push(key);
                i = end + 1;
            }
            c => {
                // A name follows the start of the path or a separator.
                let start = match c {
                    '.' | ':' if !keys.is_empty() => i + 1,
                    _ if keys.is_empty() => i,
                    _ => return Err(bad_path(path)),
                };
                let (name, end) = if chars.get(start) == Some(&'"') {
                    quoted(&chars, start).ok_or_else(|| bad_path(path))?
                } else {
                    let end = (start..chars.len())
                        .find(|&j| matches!(chars[j], '.' | ':' | '[' | ']' | '"' | '\'' | ' '))
                        .unwrap_or(chars.len());
                    (chars[start..end].iter().collect(), end)
                };
                if name.is_empty() {
                    return Err(bad_path(path));
                }
                keys.push(Key::Name(name));
                i = end;
            }
        }
    }
    if keys.is_empty() {
        return Err(bad_path(path));
    }
    Ok(keys)
}

/// Each row's key from a column of strings or whole numbers.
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
    if *array.data_type() == DataType::Null {
        return Ok(vec![None; array.len()]);
    }
    let numbers = cast(array, &DataType::Int64).map_err(internal)?;
    let numbers = numbers.as_primitive::<Int64Type>();
    Ok((0..numbers.len())
        .map(|i| {
            numbers
                .is_valid(i)
                .then(|| Key::Index(numbers.value(i).into()))
        })
        .collect())
}

/// A number on either side of a comparison.
#[derive(Debug, Clone, Copy)]
enum Num {
    Fixed(i128, u8),
    Double(f64),
}

impl Num {
    fn double(self) -> f64 {
        match self {
            // Only an approximation is needed where this is used.
            #[allow(clippy::cast_precision_loss)]
            Self::Fixed(unscaled, scale) => unscaled as f64 / 10f64.powi(i32::from(scale)),
            Self::Double(v) => v,
        }
    }

    fn compare(self, other: Self) -> SfResult<Ordering> {
        if let (Self::Fixed(a, sa), Self::Fixed(b, sb)) = (self, other) {
            // Exact, with both at the larger scale.
            let scale = sa.max(sb);
            let at = |v: i128, s: u8| 10i128.checked_pow(u32::from(scale - s))?.checked_mul(v);
            if let (Some(a), Some(b)) = (at(a, sa), at(b, sb)) {
                return Ok(a.cmp(&b));
            }
        }
        self.double()
            .partial_cmp(&other.double())
            .ok_or_else(|| SfError::not_supported("comparing a VARIANT with a FLOAT that is NaN"))
    }
}

/// The scalar side of a comparison, row by row.
enum Scalars {
    Numbers(Vec<Option<Num>>),
    Texts(Vec<Option<String>>),
    Booleans(Vec<Option<bool>>),
}

fn scalars(array: &ArrayRef) -> SfResult<Scalars> {
    let internal = |e| SfError::internal(format!("scalar: {e}"));
    let n = array.len();
    Ok(match array.data_type() {
        DataType::Null => Scalars::Texts(vec![None; n]),
        DataType::Boolean => Scalars::Booleans(array.as_boolean().iter().collect()),
        DataType::Decimal128(_, scale) => {
            let scale = u8::try_from(*scale)
                .map_err(|_| SfError::internal("a NUMBER with a negative scale"))?;
            Scalars::Numbers(
                array
                    .as_primitive::<Decimal128Type>()
                    .iter()
                    .map(|v| v.map(|v| Num::Fixed(v, scale)))
                    .collect(),
            )
        }
        DataType::Float32 | DataType::Float64 => {
            let doubles = cast(array, &DataType::Float64).map_err(internal)?;
            Scalars::Numbers(
                doubles
                    .as_primitive::<Float64Type>()
                    .iter()
                    .map(|v| v.map(Num::Double))
                    .collect(),
            )
        }
        t if t.is_integer() => {
            let whole = cast(array, &DataType::Decimal128(38, 0)).map_err(internal)?;
            Scalars::Numbers(
                whole
                    .as_primitive::<Decimal128Type>()
                    .iter()
                    .map(|v| v.map(|v| Num::Fixed(v, 0)))
                    .collect(),
            )
        }
        t if is_text(t) => {
            let text = cast(array, &DataType::Utf8).map_err(internal)?;
            Scalars::Texts(
                text.as_string::<i32>()
                    .iter()
                    .map(|v| v.map(str::to_string))
                    .collect(),
            )
        }
        other => {
            return Err(SfError::not_supported(format!(
                "comparing a VARIANT with a value of the engine type {other}"
            )));
        }
    })
}

/// The number inside `value`, as a cast to a number reads it.
fn number(value: Json) -> SfResult<Num> {
    match value {
        Json::Number(Number::Fixed { unscaled, scale }) => Ok(Num::Fixed(unscaled, scale)),
        Json::Number(Number::Double(v)) => Ok(Num::Double(v)),
        Json::String(text) => match Value::numeric_literal(text.trim()) {
            Some(Value::Number { unscaled, scale }) => Ok(Num::Fixed(unscaled, scale)),
            Some(Value::Float(v)) => Ok(Num::Double(v)),
            _ => Err(crate::cast::numeric_not_recognized(&text)),
        },
        Json::Bool(_) => Err(SfError::not_supported(
            "comparing a VARIANT that holds a boolean with a number",
        )),
        other => Err(failed_cast(&other, "FIXED")),
    }
}

/// The text of `value`, as a cast to `VARCHAR` gives it.
fn text(value: Json) -> String {
    match value {
        Json::String(s) => s,
        other => other.compact(),
    }
}

/// How the value of row `i` compares with the scalar of that row.
fn compare(value: Json, scalars: &Scalars, i: usize) -> SfResult<Option<Ordering>> {
    if value == Json::Null {
        return Ok(None);
    }
    match scalars {
        Scalars::Numbers(numbers) => numbers[i]
            .map(|other| number(value)?.compare(other))
            .transpose(),
        Scalars::Texts(texts) => Ok(texts[i]
            .as_deref()
            .map(|other| text(value).as_str().cmp(other))),
        Scalars::Booleans(booleans) => booleans[i]
            .map(|other| match value {
                Json::Bool(b) => Ok(b.cmp(&other)),
                Json::Array(_) | Json::Object(_) => Err(failed_cast(&value, "BOOLEAN")),
                _ => Err(SfError::not_supported(
                    "comparing a VARIANT that holds a string or a number with a boolean",
                )),
            })
            .transpose(),
    }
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
    /// Fails a call that the function can't answer, from its arguments' types.
    fn check(&self, types: &[&DataType]) -> Result<()> {
        let [value, other] = types else {
            return Err(arity(self.name(), 2, types.len()));
        };
        let kind = Kind::of(value);
        let null = |t: &DataType| *t == DataType::Null;
        let known = match self.which {
            Which::Get => {
                let name = is_text(other) && kind != Some(Kind::Array);
                let index = is_index(other) && kind != Some(Kind::Object);
                (kind.is_some() || null(value)) && (name || index || null(other))
            }
            Which::GetPath => (kind.is_some() || null(value)) && (is_text(other) || null(other)),
            Which::Compare => {
                kind == Some(Kind::Variant)
                    && (is_number(other)
                        || is_text(other)
                        || null(other)
                        || **other == DataType::Boolean)
            }
        };
        if known {
            Ok(())
        } else {
            let what = match self.which {
                Which::Compare => "comparing".to_string(),
                _ => self.name().to_ascii_uppercase(),
            };
            Err(sf(SfError::not_supported(format!(
                "{what} a value of the engine type {value} with one of the type {other}"
            ))))
        }
    }
}

impl ScalarUDFImpl for Function {
    fn name(&self) -> &'static str {
        match self.which {
            Which::Get => GET,
            Which::GetPath => GET_PATH,
            Which::Compare => COMPARE,
        }
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        datafusion::common::internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let types: Vec<&DataType> = args.arg_fields.iter().map(|f| f.data_type()).collect();
        self.check(&types)?;
        let ty = match self.which {
            Which::Get | Which::GetPath => Kind::Variant.data_type(),
            Which::Compare => DataType::Int8,
        };
        Ok(Arc::new(Field::new(self.name(), ty, true)))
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
        let out: ArrayRef = match self.which {
            Which::Get | Which::GetPath => {
                let keys: Vec<Option<Vec<Key>>> = if self.which == Which::Get {
                    keys(&other.to_array(n)?)
                        .map_err(sf)?
                        .into_iter()
                        .map(|k| k.map(|k| vec![k]))
                        .collect()
                } else {
                    let ColumnarValue::Scalar(path) = other else {
                        return Err(sf(SfError::not_supported(
                            "GET_PATH with a path that is not a constant",
                        )));
                    };
                    let path = match path.try_as_str() {
                        Some(Some(path)) => Some(parse_path(path).map_err(sf)?),
                        _ => None,
                    };
                    vec![path; n]
                };
                let mut out = StringBuilder::new();
                for (i, keys) in keys.iter().enumerate() {
                    let found = match (value_at(i).map_err(sf)?, keys) {
                        (Some(value), Some(keys)) => walk(value, keys),
                        _ => None,
                    };
                    out.append_option(found.map(|v| v.stored()));
                }
                Kind::Variant.column(out.finish())
            }
            Which::Compare => {
                let scalars = scalars(&other.to_array(n)?).map_err(sf)?;
                let mut out = Int8Builder::with_capacity(n);
                for i in 0..n {
                    let order = match value_at(i).map_err(sf)? {
                        Some(value) => compare(value, &scalars, i).map_err(sf)?,
                        None => None,
                    };
                    out.append_option(order.map(|o| o as i8));
                }
                Arc::new(out.finish())
            }
        };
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
        for bad in [
            "",
            ".a",
            "a.",
            "a..b",
            "a[",
            "a[x]",
            "a[-1]",
            "a['b]",
            "a b",
            "a]",
            "[1]x",
            "a['b\\'c']",
        ] {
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

    #[test]
    fn numbers_compare_by_value() {
        let cmp = |a: Num, b: Num| a.compare(b).unwrap();
        assert_eq!(cmp(Num::Fixed(15, 1), Num::Fixed(150, 2)), Ordering::Equal);
        assert_eq!(cmp(Num::Fixed(15, 1), Num::Fixed(1, 0)), Ordering::Greater);
        assert_eq!(cmp(Num::Fixed(1, 0), Num::Double(1.0)), Ordering::Equal);
        assert_eq!(cmp(Num::Double(0.5), Num::Fixed(1, 0)), Ordering::Less);
        // Too many digits to align: compared as doubles.
        assert_eq!(
            cmp(Num::Fixed(i128::MAX, 0), Num::Fixed(1, 38)),
            Ordering::Greater
        );
        assert!(Num::Double(f64::NAN).compare(Num::Fixed(1, 0)).is_err());
    }
}
