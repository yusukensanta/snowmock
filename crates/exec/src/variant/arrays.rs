//! Functions that take arrays and objects apart and make new ones, with the
//! answers recorded on Snowflake 2026-12-25.
//!
//! Each works on the values of one row ([`Json`]), so a function is one arm of
//! [`answer`]. `undefined` stands for a SQL NULL in an array. Elements are
//! equal, and are ordered, as [`super::compare`] says.
//!
//! An `ARRAY` or `OBJECT` parameter takes a `VARIANT` as `TO_ARRAY` and
//! `TO_OBJECT` do: any value that isn't an array is an array of itself.
//! `ARRAY_CAT`, `ARRAY_COMPACT` and `ARRAY_TO_STRING` fail instead, for a JSON
//! `null` too, unless an argument is a SQL NULL (recorded 2026-12-30).

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use arrow::array::{
    ArrayRef, BinaryArray, BooleanArray, Date32Array, Decimal128Array, Float64Array, StringArray,
    Time64NanosecondArray,
};
use arrow::compute::kernels::cast_utils::parse_decimal;
use arrow::datatypes::{DataType, Decimal128Type, Field, FieldRef, TimeUnit};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::{
    ColumnarValue, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    TypeSignature, Volatility,
};
use snowmock_core::{SfError, SfResult, SfType};

use super::compare::key;
use super::flatten::wrong_type;
use crate::as_text::to_text;

use super::functions::{convertible, is_binary, json_type, out_of_range, values_of_scale};
use super::json::{self, Duplicates, Json, Number};
use super::typed::Typed;
use super::{Kind, failed_cast};
use crate::format_funcs::scale_of;
use crate::instants::{self, ltz_type, ntz_type};
use crate::ltz::overflow;
use crate::sized;
use crate::{literal, number_text, sf_type_of, timestamp_tz};

/// What a function gives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gives {
    Semi(Kind),
    /// `NUMBER(9,0)`: a place or a size.
    Place,
    Boolean,
    Text,
    Float,
    /// `NUMBER(38,0)`.
    Number,
    /// The type that `TYPEOF` calls this.
    Own(&'static str),
}

/// What a parameter takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Takes {
    Array,
    /// An array, or a `VARIANT` that has to hold one. A number, a boolean or
    /// an object is made a `VARIANT`, which doesn't (recorded 2027-01-01,
    /// #1716).
    OnlyArray,
    Object,
    Variant,
    /// As [`Self::Variant`], and a number or a boolean, which is made one
    /// (recorded 2027-01-01, #1300).
    Converted,
    /// A `VARIANT`, or a number or boolean, but not a string or a date.
    Element,
    Any,
    Text,
    Number,
    /// A number of nine digits or 32 bits.
    Place,
    Boolean,
}

use Gives::{
    Boolean as GivesBoolean, Float, Number as GivesNumber, Own, Place, Semi, Text as GivesText,
};
use Takes::{Any, Array, Boolean, Converted, Element, Object, OnlyArray, Text, Variant};

const ARRAY: Gives = Semi(Kind::Array);
const OBJECT: Gives = Semi(Kind::Object);
const VARIANT: Gives = Semi(Kind::Variant);
const NUMBER: Takes = Takes::Number;
const PLACE: Takes = Takes::Place;

/// A function: its name, how many arguments it needs, its parameters (the last
/// one repeats when `repeats`), and its result.
struct Spec {
    name: &'static str,
    least: usize,
    takes: &'static [Takes],
    repeats: bool,
    gives: Gives,
}

const fn spec(name: &'static str, least: usize, takes: &'static [Takes], gives: Gives) -> Spec {
    Spec {
        name,
        least,
        takes,
        repeats: false,
        gives,
    }
}

const fn repeating(name: &'static str, takes: &'static [Takes], gives: Gives) -> Spec {
    Spec {
        name,
        least: takes.len(),
        takes,
        repeats: true,
        gives,
    }
}

const FUNCTIONS: &[Spec] = &[
    spec("array_append", 2, &[Array, Any], ARRAY),
    spec("array_cat", 2, &[OnlyArray, OnlyArray], ARRAY),
    spec("array_compact", 1, &[OnlyArray], ARRAY),
    spec("array_contains", 2, &[Element, Array], GivesBoolean),
    spec("array_distinct", 1, &[Array], ARRAY),
    spec("array_except", 2, &[Array, Array], ARRAY),
    spec("array_flatten", 1, &[Array], ARRAY),
    spec("array_generate_range", 2, &[NUMBER, NUMBER, NUMBER], ARRAY),
    spec("array_insert", 3, &[Array, PLACE, Any], ARRAY),
    spec("array_intersection", 2, &[Array, Array], ARRAY),
    spec("array_max", 1, &[Array], VARIANT),
    spec("array_min", 1, &[Array], VARIANT),
    spec("array_position", 2, &[Element, Array], Place),
    spec("array_prepend", 2, &[Array, Any], ARRAY),
    spec("array_remove", 2, &[Array, Element], ARRAY),
    spec("array_remove_at", 2, &[Array, PLACE], ARRAY),
    spec("array_repeat", 2, &[Any, NUMBER], ARRAY),
    spec("array_reverse", 1, &[Array], ARRAY),
    spec("array_slice", 3, &[Array, PLACE, PLACE], ARRAY),
    spec("array_sort", 1, &[Array, Boolean, Boolean], ARRAY),
    spec("array_to_string", 2, &[OnlyArray, Text], GivesText),
    spec("arrays_overlap", 2, &[Array, Array], GivesBoolean),
    spec("arrays_to_object", 2, &[Array, Array], OBJECT),
    repeating("arrays_zip", &[Array], ARRAY),
    spec("object_insert", 3, &[Object, Text, Any, Boolean], OBJECT),
    repeating("object_delete", &[Object, Any], OBJECT),
    repeating("object_pick", &[Object, Any], OBJECT),
    spec("split", 2, &[Text, Text], ARRAY),
    spec("strtok_to_array", 1, &[Text, Text], ARRAY),
    spec("strtok", 1, &[Text, Text, PLACE], GivesText),
    spec("get_ignore_case", 2, &[Variant, Text], VARIANT),
    spec("check_json", 1, &[Text], GivesText),
    spec("json_extract_path_text", 2, &[Text, Text], GivesText),
    spec("strip_null_value", 1, &[Converted], VARIANT),
    spec("as_array", 1, &[Converted], ARRAY),
    spec("as_object", 1, &[Converted], OBJECT),
    spec("as_boolean", 1, &[Converted], GivesBoolean),
    spec("as_varchar", 1, &[Converted], GivesText),
    spec("as_char", 1, &[Converted], GivesText),
    spec("as_integer", 1, &[Variant], GivesNumber),
    spec("as_date", 1, &[Converted], Own("DATE")),
    spec("as_time", 1, &[Converted], Own("TIME")),
    spec("as_timestamp_ntz", 1, &[Variant], Own("TIMESTAMP_NTZ")),
    spec("as_timestamp_ltz", 1, &[Variant], Own("TIMESTAMP_LTZ")),
    spec("as_timestamp_tz", 1, &[Variant], Own("TIMESTAMP_TZ")),
    spec("as_binary", 1, &[Converted], Own("BINARY")),
    spec("as_double", 1, &[Converted], Float),
    spec("as_real", 1, &[Converted], Float),
];

/// The places of the arguments of `name` that it reads as text.
pub(super) fn text_places(name: &str) -> impl Iterator<Item = usize> {
    let spec = FUNCTIONS.iter().find(|f| f.name == name);
    let takes = spec.map_or(&[][..], |f| f.takes).iter().enumerate();
    takes
        .filter(|(_, takes)| matches!(takes, Text))
        .map(|(place, _)| place)
}

/// Whether `name` is one of the functions.
pub(super) fn is_ours(name: &str) -> bool {
    FUNCTIONS.iter().any(|f| f.name == name)
}

/// The functions to register in every engine session.
pub(super) fn functions() -> impl Iterator<Item = ScalarUDF> {
    FUNCTIONS.iter().enumerate().map(|(place, _)| {
        ScalarUDF::from(Function {
            place,
            signature: Signature::one_of(
                vec![TypeSignature::VariadicAny, TypeSignature::Nullary],
                Volatility::Immutable,
            ),
        })
    })
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Function {
    /// Its place in [`FUNCTIONS`].
    place: usize,
    signature: Signature,
}

fn sf(e: SfError) -> DataFusionError {
    DataFusionError::External(Box::new(e))
}

/// `000938` or `000939`: a call with the wrong number of arguments.
pub(super) fn arity(name: &str, expected: usize, got: usize) -> SfError {
    let (code, what) = if got < expected {
        ("000938", "not enough")
    } else {
        ("000939", "too many")
    };
    SfError::new(
        code,
        "22023",
        format!(
            "SQL compilation error: error line 0 at position 0\n{what} arguments for function [{}], expected {expected}, got {got}",
            name.to_ascii_uppercase()
        ),
    )
}

/// `001007` for a function that reads a `VARIANT` alone. An untyped NULL stays
/// taken: a driver's bound NULL is one too.
fn variant_only(name: &str, args: &ReturnFieldArgs) -> Option<DataFusionError> {
    const ONLY: [&str; 4] = [
        "as_integer",
        "as_timestamp_ntz",
        "as_timestamp_ltz",
        "as_timestamp_tz",
    ];
    let value = args.arg_fields.first()?.data_type();
    if !ONLY.contains(&name) || *value == DataType::Null || Kind::of(value) == Some(Kind::Variant) {
        return None;
    }
    let constant = args.scalar_arguments.first().copied().flatten();
    let parameter = format!("{}(variantValue...)", name.to_ascii_uppercase());
    Some(wrong_type(value, constant, &parameter))
}

/// `001044`: a call with an argument of a type that the function doesn't take.
pub(crate) fn invalid_types(name: &str, args: &ReturnFieldArgs) -> SfError {
    let types: Vec<String> = args
        .arg_fields
        .iter()
        .enumerate()
        .map(|(i, field)| {
            let constant = args.scalar_arguments.get(i).copied().flatten();
            let digits = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
            match (constant, sf_type_of(field.data_type())) {
                (Some(value), Ok(SfType::Varchar { .. })) => SfType::Varchar {
                    length: literal::length(value).map_or(1, digits),
                }
                .to_string(),
                (Some(datafusion::common::ScalarValue::Int64(Some(n))), _) => {
                    format!("NUMBER({},0)", n.unsigned_abs().to_string().len())
                }
                (_, Ok(ty)) => ty.to_string(),
                (_, Err(_)) => field.data_type().to_string(),
            }
        })
        .collect();
    SfError::new(
        "001044",
        "42P13",
        format!(
            "SQL compilation error: error line 0 at position 0\nInvalid argument types for function '{}': ({})",
            name.to_ascii_uppercase(),
            types.join(", ")
        ),
    )
}

impl Takes {
    fn accepts(self, t: &DataType) -> bool {
        let kind = Kind::of(t);
        let variant = kind == Some(Kind::Variant) || *t == DataType::Null;
        let text = matches!(t, DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View);
        match self {
            Self::Array => variant || kind == Some(Kind::Array),
            Self::Object => variant || kind == Some(Kind::Object),
            Self::Variant => variant || kind.is_some(),
            Self::Converted => {
                variant || kind.is_some() || t.is_numeric() || *t == DataType::Boolean
            }
            Self::OnlyArray | Self::Element => {
                (json_type(t) && !text) || crate::uuid_type::is_uuid(t)
            }
            Self::Any => convertible(t),
            Self::Text => variant || (convertible(t) && !is_binary(t) && kind.is_none()),
            Self::Number | Self::Place => {
                variant || t.is_numeric() || (text && !crate::uuid_type::is_uuid(t))
            }
            Self::Boolean => variant || *t == DataType::Boolean,
        }
    }
}

/// `text` as a cast to `NUMBER` reads it.
fn whole_of_text(text: &str) -> Option<i128> {
    let text = number_text::read(text, false).unwrap_or(Cow::Borrowed(text));
    parse_decimal::<Decimal128Type>(text.trim(), 38, 0).ok()
}

/// The whole number in `value`, of a `VARIANT`, of a text or of a number: a place
/// has nine digits, as a `NUMBER` 32 bits, and any other number 64 (recorded 2027-01-01, #1716).
fn number_in(value: Json, is_place: bool, is_variant: bool) -> SfResult<Json> {
    let is_number = !is_variant && matches!(value, Json::Number(Number::Fixed { .. }));
    let fits = |n: i128| {
        if is_place && is_number {
            i32::try_from(n).is_ok()
        } else if is_place {
            n.unsigned_abs() < 1_000_000_000
        } else {
            i64::try_from(n).is_ok()
        }
    };
    let (number, text) = match &value {
        Json::Number(n @ Number::Fixed { unscaled, scale }) => {
            let one = 10i128.checked_pow(u32::from(*scale));
            (one.map(|one| json::rounded(*unscaled, one)), n.text())
        }
        Json::Number(n @ Number::Double(v)) => {
            #[allow(clippy::cast_possible_truncation)] // it stops at the ends
            let whole = v.round() as i128;
            if v.is_nan() || !fits(whole) {
                return Err(out_of_range(*n));
            }
            (Some(whole), String::new())
        }
        Json::Bool(b) if is_variant => (Some(i128::from(*b)), String::new()),
        Json::String(text) if text.is_ascii() => {
            (whole_of_text(text.trim()), text.trim().to_string())
        }
        Json::String(text) => (None, text.clone()),
        _ => (None, String::new()),
    };
    if let Some(unscaled) = number.filter(|n| fits(*n)) {
        return Ok(Json::Number(Number::Fixed { unscaled, scale: 0 }));
    }
    Err(match value {
        Json::Number(n) if is_variant => out_of_range(n),
        value if is_variant => failed_cast(&value, "FIXED"),
        _ if number.is_some_and(|n| i64::try_from(n).is_ok()) => {
            let message = format!("Numeric value '{text}' is out of range");
            SfError::new("100039", "22003", message)
        }
        _ => crate::cast::numeric_not_recognized(&text),
    })
}

/// `value`, of the type `ty`, as an argument that takes this. `None` is NULL.
fn argument(takes: Takes, value: Option<Json>, ty: &DataType) -> SfResult<Option<Json>> {
    Ok(match (takes, value) {
        (_, None) | (Array | Object | NUMBER | PLACE, Some(Json::Null)) => None,
        (Array, Some(v)) if !matches!(v, Json::Array(_)) => Some(Json::Array(vec![v])),
        (Object, Some(v)) if !matches!(v, Json::Object(_)) => {
            return Err(failed_cast(&v, "OBJECT"));
        }
        (Text, Some(v)) => v.varchar().map(Json::String),
        (NUMBER | PLACE, Some(v)) => Some(number_in(v, takes == PLACE, Kind::of(ty).is_some())?),
        (_, v) => v,
    })
}

fn items(value: Option<Json>) -> Option<Vec<Json>> {
    match value {
        Some(Json::Array(items)) => Some(items),
        _ => None,
    }
}

/// The elements of an argument that has to hold an array; `what` names it.
fn only_array(value: Json, what: &str) -> SfResult<Vec<Json>> {
    match value {
        Json::Array(items) => Ok(items),
        _ => Err(SfError::new(
            "100098",
            "22000",
            format!("{what} is not an array"),
        )),
    }
}

fn pairs(value: Option<Json>) -> Option<Vec<(String, Json)>> {
    match value {
        Some(Json::Object(pairs)) => Some(pairs),
        _ => None,
    }
}

fn text(value: Option<Json>) -> Option<String> {
    value.and_then(Json::varchar)
}

/// A whole number, rounded half away from zero.
fn whole(value: Option<Json>) -> Option<i64> {
    match value? {
        Json::Number(Number::Fixed { unscaled, scale }) => {
            let one = 10i128.checked_pow(u32::from(scale))?;
            let rounded = json::rounded(unscaled, one);
            Some(i64::try_from(rounded).unwrap_or(if rounded < 0 { i64::MIN } else { i64::MAX }))
        }
        #[allow(clippy::cast_possible_truncation)] // it stops at the ends
        Json::Number(Number::Double(v)) => Some(v.round() as i64),
        _ => None,
    }
}

fn number(n: usize) -> Json {
    Json::Number(Number::Fixed {
        unscaled: i128::try_from(n).unwrap_or(i128::MAX),
        scale: 0,
    })
}

/// SQL NULL as an element of an array.
fn element(value: Option<Json>) -> Json {
    value.unwrap_or(Json::Undefined)
}

/// The place in `len` elements that `at` names, counted from the end when it
/// is negative.
fn place(at: i64, len: usize) -> i64 {
    let len = i64::try_from(len).unwrap_or(i64::MAX);
    if at < 0 { len.saturating_add(at) } else { at }
}

/// `100103`: a key that an object would have twice.
pub(super) fn duplicate_key(key: &str) -> SfError {
    SfError::new("100103", "22000", format!("Duplicate field key '{key}'"))
}

/// The most elements a function makes out of nothing.
const MOST: u64 = 1 << 24;
/// The most bytes that `ARRAY_REPEAT` makes, which is what a value can have on
/// Snowflake.
const MOST_TEXT: u64 = 128 << 20;

fn too_large(name: &str) -> SfError {
    SfError::not_supported(format!(
        "{} with more than {MOST} elements or 128 MiB",
        name.to_ascii_uppercase()
    ))
}

fn slice(items: Vec<Json>, from: i64, to: i64) -> Vec<Json> {
    let len = items.len();
    let clamp = |at: i64| usize::try_from(place(at, len).max(0)).map_or(len, |at| at.min(len));
    let (from, to) = (clamp(from), clamp(to));
    items.into_iter().take(to).skip(from).collect()
}

fn insert(mut items: Vec<Json>, at: i64, value: Json, name: &str) -> SfResult<Vec<Json>> {
    let at = place(at, items.len());
    if at.unsigned_abs() > MOST {
        return Err(too_large(name));
    }
    let gap = usize::try_from(at.unsigned_abs()).unwrap_or(usize::MAX);
    if at < 0 {
        let mut out = vec![value];
        out.resize(1 + gap, Json::Undefined);
        out.append(&mut items);
        return Ok(out);
    }
    if gap > items.len() {
        items.resize(gap, Json::Undefined);
    }
    items.insert(gap, value);
    Ok(items)
}

/// The numbers from `from` to before `to`.
fn range(from: i64, to: i64, step: i64, name: &str) -> SfResult<Vec<Json>> {
    if step == 0 {
        return Err(SfError::new(
            "100050",
            "22023",
            "Invalid parameter value: ARRAY_GENERATE_RANGE step. Reason: Invalid value 0",
        ));
    }
    let distance = i128::from(to) - i128::from(from);
    if distance.signum() != i128::from(step.signum()) {
        return Ok(Vec::new());
    }
    if distance.unsigned_abs() / u128::from(step.unsigned_abs()) > u128::from(MOST) {
        return Err(too_large(name));
    }
    let mut out = Vec::new();
    let mut at = i128::from(from);
    while (i128::from(to) - at).signum() == i128::from(step.signum()) {
        out.push(Json::Number(Number::Fixed {
            unscaled: at,
            scale: 0,
        }));
        at += i128::from(step);
    }
    Ok(out)
}

/// How often each value is in `items`.
fn counts(items: &[Json]) -> BTreeMap<Vec<u8>, usize> {
    let mut counts = BTreeMap::new();
    for item in items {
        *counts.entry(key(item)).or_insert(0) += 1;
    }
    counts
}

/// Takes one of `item` from `counts`, if there is one.
fn take(counts: &mut BTreeMap<Vec<u8>, usize>, item: &Json) -> bool {
    match counts.get_mut(&key(item)) {
        Some(n) if *n > 0 => {
            *n -= 1;
            true
        }
        _ => false,
    }
}

/// The values that are in both, as often as in the one that has fewer of them.
/// Their order, and their form where equal ones differ (`1` and `1.0::float`),
/// are those of the longer array, of the second when both are as long;
/// `undefined` comes last (recorded 2026-12-30).
fn intersection(first: Vec<Json>, second: Vec<Json>) -> Vec<Json> {
    let (longer, shorter) = if first.len() > second.len() {
        (first, second)
    } else {
        (second, first)
    };
    let mut left = counts(&shorter);
    let (missing, mut both): (Vec<Json>, Vec<Json>) = longer
        .into_iter()
        .filter(|item| take(&mut left, item))
        .partition(|item| *item == Json::Undefined);
    both.extend(missing);
    both
}

/// Each value once, where it came first; `undefined` last.
fn distinct(items: Vec<Json>) -> Vec<Json> {
    let mut seen = BTreeSet::new();
    let (mut out, mut last) = (Vec::new(), None);
    for item in items {
        if item == Json::Undefined {
            last = Some(item);
        } else if seen.insert(key(&item)) {
            out.push(item);
        }
    }
    out.extend(last);
    out
}

fn sorted(mut items: Vec<Json>, ascending: bool, nulls_first: bool) -> Vec<Json> {
    items.sort_by_cached_key(|item| {
        let missing = *item == Json::Undefined;
        (missing != nulls_first, key(item))
    });
    if !ascending {
        let missing = items.iter().filter(|i| **i == Json::Undefined).count();
        let values = if nulls_first {
            &mut items[missing..]
        } else {
            let end = items.len() - missing;
            &mut items[..end]
        };
        values.reverse();
    }
    items
}

/// The least (or greatest) value; SQL NULL doesn't count.
fn extreme(items: Vec<Json>, wanted: Ordering) -> Option<Json> {
    items
        .into_iter()
        .filter(|item| *item != Json::Undefined)
        .reduce(|best, item| {
            if key(&item).cmp(&key(&best)) == wanted {
                item
            } else {
                best
            }
        })
}

/// The text of `items`. An array or object in it is its JSON (recorded
/// 2027-01-01, #1716), SQL NULL is empty, and a JSON `null` has no text.
fn joined(items: Vec<Json>, separator: &str) -> SfResult<String> {
    if items.contains(&Json::Null) {
        return Err(SfError::new(
            "100071",
            "22000",
            "Failed to cast variant value from array to string",
        ));
    }
    let texts = items.into_iter().map(|i| i.varchar().unwrap_or_default());
    Ok(texts.collect::<Vec<_>>().join(separator))
}

/// The parts of `text` between the characters of `delimiters`, none empty.
pub(super) fn tokens(text: &str, delimiters: &str) -> Vec<String> {
    text.split(|c| delimiters.contains(c))
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect()
}

fn strings(parts: impl IntoIterator<Item = String>) -> Json {
    Json::Array(parts.into_iter().map(Json::String).collect())
}

/// The keys that the arguments after the object name: strings, or arrays of
/// them.
fn named(args: impl Iterator<Item = Option<Json>>) -> Vec<String> {
    args.flatten()
        .flat_map(|arg| match arg {
            Json::Array(mut items) => {
                // In an array a `UUID` names no key; alone it does (recorded 2026-12-31).
                items.retain(|item| !matches!(item, Json::Typed(Typed::Uuid(_))));
                items
            }
            other => vec![other],
        })
        .filter_map(Json::varchar)
        .collect()
}

fn object_insert(args: &mut dyn Iterator<Item = Option<Json>>) -> SfResult<Option<Json>> {
    let Some(mut object) = pairs(args.next().flatten()) else {
        return Ok(None);
    };
    let (name, value) = (text(args.next().flatten()), args.next().flatten());
    let update = args.next().flatten() == Some(Json::Bool(true));
    let Some(name) = name else {
        return Ok(Some(Json::Object(object)));
    };
    match (
        object.binary_search_by(|(k, _)| k.as_str().cmp(&name)),
        value,
    ) {
        (Ok(_), Some(_)) if !update => return Err(duplicate_key(&name)),
        (Ok(at), Some(value)) => object[at].1 = value,
        (Ok(at), None) if update => {
            object.remove(at);
        }
        (Err(at), Some(value)) => object.insert(at, (name, value)),
        (_, None) => {}
    }
    Ok(Some(Json::Object(object)))
}

fn zip(columns: Vec<Option<Vec<Json>>>) -> Option<Json> {
    let columns: Vec<Vec<Json>> = columns.into_iter().collect::<Option<_>>()?;
    let rows = columns.iter().map(Vec::len).max().unwrap_or(0);
    let row = |i: usize| {
        Json::object(columns.iter().enumerate().map(|(n, column)| {
            let value = match column.get(i) {
                None | Some(Json::Undefined) => Json::Null,
                Some(value) => value.clone(),
            };
            (format!("${}", n + 1), value)
        }))
    };
    Some(Json::Array((0..rows).map(row).collect()))
}

fn ignore_case(value: Json, name: &str) -> Option<Json> {
    let mut pairs = pairs(Some(value))?;
    let exact = pairs.iter().position(|(k, _)| k == name);
    let folded = name.to_lowercase();
    let at = exact.or_else(|| pairs.iter().position(|(k, _)| k.to_lowercase() == folded))?;
    Some(pairs.swap_remove(at).1)
}

/// What `name` gives for the arguments of one row.
#[allow(clippy::too_many_lines)] // one arm for each function
fn answer(name: &str, args: Vec<Option<Json>>) -> SfResult<Option<Json>> {
    let count = args.len();
    let mut args = args.into_iter();
    // Most functions give NULL for a NULL in their first argument.
    macro_rules! next {
        ($read:expr) => {
            match $read(args.next().flatten()) {
                Some(value) => value,
                None => return Ok(None),
            }
        };
    }
    let array = |items: Vec<Json>| Ok(Some(Json::Array(items)));
    let is = |b: bool| Ok(Some(Json::Bool(b)));
    match name {
        "array_append" => {
            let mut list = next!(items);
            list.push(element(args.next().flatten()));
            array(list)
        }
        "array_prepend" => {
            let mut list = next!(items);
            list.insert(0, element(args.next().flatten()));
            array(list)
        }
        "array_cat" => {
            let Some(values) = args.collect::<Option<Vec<_>>>() else {
                return Ok(None);
            };
            let mut lists = Vec::new();
            for (value, side) in values.into_iter().zip(["Left", "Right"]) {
                lists.extend(only_array(value, &format!("{side} argument of ARRAY_CAT"))?);
            }
            array(lists)
        }
        "array_compact" => {
            let Some(value) = args.next().flatten() else {
                return Ok(None);
            };
            let list = only_array(value, "First argument of ARRAY_COMPACT")?.into_iter();
            array(
                list.filter(|v| !matches!(v, Json::Null | Json::Undefined))
                    .collect(),
            )
        }
        "array_contains" => {
            let value = args.next().flatten();
            let list = next!(items);
            // Asked for NULL, the answer is NULL and not false.
            let wanted = value.as_ref().map_or_else(|| key(&Json::Undefined), key);
            let found = list.iter().any(|item| key(item) == wanted);
            Ok((found || value.is_some()).then_some(Json::Bool(found)))
        }
        "array_position" => {
            let wanted = key(&element(args.next().flatten()));
            let list = next!(items);
            Ok(list.iter().position(|item| key(item) == wanted).map(number))
        }
        "array_distinct" => array(distinct(next!(items))),
        "array_except" => {
            let list = next!(items);
            let mut without = counts(&next!(items));
            array(
                list.into_iter()
                    .filter(|item| !take(&mut without, item))
                    .collect(),
            )
        }
        "array_intersection" => {
            let (first, second) = (next!(items), next!(items));
            array(intersection(first, second))
        }
        "arrays_overlap" => {
            let list = next!(items);
            let other = counts(&next!(items));
            is(list.iter().any(|item| other.contains_key(&key(item))))
        }
        "array_flatten" => {
            let mut out = Vec::new();
            for item in next!(items) {
                match item {
                    Json::Array(inner) => out.extend(inner),
                    Json::Undefined => return Ok(None),
                    _ => {
                        return Err(SfError::new(
                            "100107",
                            "22000",
                            "Not an array: 'Input argument to ARRAY_FLATTEN is not an array of arrays'",
                        ));
                    }
                }
            }
            array(out)
        }
        "array_generate_range" => {
            let (from, to) = (next!(whole), next!(whole));
            let step = if count == 3 { next!(whole) } else { 1 };
            array(range(from, to, step, name)?)
        }
        "array_repeat" => {
            let value = element(args.next().flatten());
            let times = next!(whole).max(0).unsigned_abs();
            let size = u64::try_from(value.stored().len() + 1).unwrap_or(u64::MAX);
            if times > MOST || size.saturating_mul(times) > MOST_TEXT {
                return Err(too_large(name));
            }
            array(vec![value; usize::try_from(times).unwrap_or_default()])
        }
        "array_insert" => {
            let (list, at) = (next!(items), next!(whole));
            array(insert(list, at, element(args.next().flatten()), name)?)
        }
        "array_max" => Ok(extreme(next!(items), Ordering::Greater)),
        "array_min" => Ok(extreme(next!(items), Ordering::Less)),
        "array_remove" => {
            let list = next!(items);
            let without = next!(|v: Option<Json>| v.as_ref().map(key));
            array(list.into_iter().filter(|v| key(v) != without).collect())
        }
        "array_remove_at" => {
            let mut list = next!(items);
            let at = place(next!(whole), list.len());
            if let Some(at) = usize::try_from(at).ok().filter(|at| *at < list.len()) {
                list.remove(at);
            }
            array(list)
        }
        "array_reverse" => array(next!(items).into_iter().rev().collect()),
        "array_slice" => {
            let (list, from) = (next!(items), next!(whole));
            array(slice(list, from, next!(whole)))
        }
        "array_sort" => {
            let list = next!(items);
            let ascending = args.next().flatten() != Some(Json::Bool(false));
            // NULLs come first in a descending order, last in an ascending one.
            let nulls_first = match args.next().flatten() {
                Some(Json::Bool(first)) => first,
                _ => !ascending,
            };
            array(sorted(list, ascending, nulls_first))
        }
        "array_to_string" => {
            let (value, separator) = (args.next().flatten(), next!(text));
            let Some(value) = value else {
                return Ok(None);
            };
            let list = only_array(value, "Left argument of string")?;
            Ok(Some(Json::String(joined(list, &separator)?)))
        }
        "arrays_to_object" => {
            let (keys, list) = (next!(items), next!(items));
            if keys.len() != list.len() {
                return Err(SfError::new(
                    "215001",
                    "22000",
                    "Key array and value array had unequal lengths in ARRAYS_TO_OBJECT",
                ));
            }
            let mut out: Vec<(String, Json)> = Vec::new();
            let mut names = BTreeSet::new();
            for (name, value) in keys.into_iter().zip(list) {
                let value = match value {
                    Json::Undefined => Json::Null,
                    value => value,
                };
                match name {
                    Json::String(name) => {
                        if !names.insert(name.clone()) {
                            return Err(duplicate_key(&name));
                        }
                        out.push((name, value));
                    }
                    Json::Undefined => {}
                    _ => {
                        return Err(SfError::new(
                            "215002",
                            "22000",
                            "Key supplied for ARRAYS_TO_OBJECT does not have string type",
                        ));
                    }
                }
            }
            Ok(Some(Json::object(out)))
        }
        "arrays_zip" => Ok(zip(args.map(items).collect())),
        "object_insert" => object_insert(&mut args),
        "object_delete" | "object_pick" => {
            let object = next!(pairs);
            let names = named(args);
            let keep = name == "object_pick";
            let kept = object
                .into_iter()
                .filter(|(k, _)| names.contains(k) == keep);
            Ok(Some(Json::Object(kept.collect())))
        }
        "split" => {
            let (value, separator) = (next!(text), next!(text));
            Ok(Some(if separator.is_empty() {
                strings([value])
            } else {
                strings(value.split(separator.as_str()).map(str::to_string))
            }))
        }
        "strtok_to_array" | "strtok" => {
            let value = next!(text);
            let delimiters = if count > 1 { next!(text) } else { " ".into() };
            let parts = tokens(&value, &delimiters);
            if name == "strtok_to_array" {
                return Ok(Some(strings(parts)));
            }
            let nth = if count > 2 { next!(whole) } else { 1 };
            let nth = usize::try_from(nth).ok().and_then(|n| n.checked_sub(1));
            Ok(nth.and_then(|n| parts.into_iter().nth(n)).map(Json::String))
        }
        "get_ignore_case" => {
            let value = next!(|v| v);
            Ok(ignore_case(value, &next!(text)))
        }
        "check_json" => Ok(json::parse(&next!(text), Duplicates::Reject)
            .err()
            .map(|e| {
                let reason = e.message.trim_start_matches("Error parsing JSON: ");
                Json::String(reason.to_string())
            })),
        "json_extract_path_text" => {
            let Some(value) = json::parse(&next!(text), Duplicates::Reject)? else {
                return Ok(None);
            };
            let path = super::path::parse_path(&next!(text))?;
            Ok(super::path::walk(value, &path)
                .and_then(Json::varchar)
                .map(Json::String))
        }
        "as_integer" => match args.next().flatten() {
            Some(Json::Number(Number::Fixed { unscaled, scale: 0 }))
                if unscaled.unsigned_abs() >= 10u128.pow(38) =>
            {
                // The digits come in quotes, as a string's.
                Err(failed_cast(&Json::String(unscaled.to_string()), "FIXED"))
            }
            value => {
                Ok(value.filter(|v| matches!(v, Json::Number(Number::Fixed { scale: 0, .. }))))
            }
        },
        "strip_null_value" => Ok(args.next().flatten().filter(|v| *v != Json::Null)),
        _ => Ok(args.next().flatten().filter(|value| match name {
            "as_array" => matches!(value, Json::Array(_)),
            "as_object" => matches!(value, Json::Object(_)),
            "as_boolean" => matches!(value, Json::Bool(_)),
            "as_date" | "as_time" | "as_timestamp_ntz" | "as_timestamp_ltz" | "as_timestamp_tz"
            | "as_binary" => matches!(value, Json::Typed(_)),
            "as_varchar" | "as_char" => matches!(value, Json::String(_)),
            _ => matches!(value, Json::Number(_)),
        })),
    }
}

/// The values of the type `name` among `rows`, as a column of that type. The
/// others are NULL.
fn own(name: &str, rows: Vec<Option<Json>>) -> SfResult<ArrayRef> {
    let rows = rows.into_iter().map(|row| match row {
        Some(Json::Typed(v)) if v.name() == name => Some(v),
        _ => None,
    });
    let nanos = |v: Option<Typed>| match v {
        Some(Typed::Ntz(at, _) | Typed::Ltz(at, ..)) => Some(at),
        _ => None,
    };
    Ok(match name {
        "DATE" => Arc::new(Date32Array::from_iter(rows.map(|v| match v {
            Some(Typed::Date(days)) => Some(days),
            _ => None,
        }))),
        "TIME" => Arc::new(Time64NanosecondArray::from_iter(rows.map(|v| match v {
            Some(Typed::Time(at, _)) => Some(at),
            _ => None,
        }))),
        "TIMESTAMP_NTZ" | "TIMESTAMP_LTZ" => {
            let values = rows.map(|v| Ok(nanos(v)));
            instants::column(name == "TIMESTAMP_LTZ", values, overflow)
                .map_err(|e| SfError::internal(format!("AS_{name}: {e}")))?
        }
        "TIMESTAMP_TZ" => {
            let values = rows.map(|v| match v {
                Some(Typed::Tz(at, offset, _)) => Ok(Some((at, offset))),
                _ => Ok(None),
            });
            instants::zoned_column(values, overflow)
                .map_err(|e| SfError::internal(format!("AS_{name}: {e}")))?
        }
        _ => Arc::new(BinaryArray::from_iter(rows.map(|v| match v {
            Some(Typed::Binary(bytes)) => Some(bytes),
            _ => None,
        }))),
    })
}

impl Gives {
    fn data_type(self) -> DataType {
        match self {
            Semi(kind) => kind.data_type(),
            Place => DataType::Decimal128(9, 0),
            GivesNumber => DataType::Decimal128(38, 0),
            GivesBoolean => DataType::Boolean,
            GivesText => DataType::Utf8,
            Float => DataType::Float64,
            Own(name) => match name {
                "DATE" => DataType::Date32,
                "TIME" => DataType::Time64(TimeUnit::Nanosecond),
                "TIMESTAMP_NTZ" => ntz_type(),
                "TIMESTAMP_LTZ" => ltz_type(),
                "TIMESTAMP_TZ" => timestamp_tz::struct_type(),
                _ => DataType::Binary,
            },
        }
    }

    /// The rows as a column of this type.
    fn column(self, rows: Vec<Option<Json>>) -> SfResult<ArrayRef> {
        Ok(match self {
            Semi(kind) => {
                let mut texts = Vec::with_capacity(rows.len());
                for row in rows {
                    if row.as_ref().is_some_and(|v| v.depth() > json::MAX_DEPTH) {
                        return Err(SfError::not_supported(
                            "a value nested deeper than 1,000 levels",
                        ));
                    }
                    let row = row.filter(|v| *v != Json::Undefined);
                    texts.push(row.map(|v| v.stored()));
                }
                kind.column(StringArray::from(texts))
            }
            Place | GivesNumber => {
                let values = rows.into_iter().map(|row| match row {
                    Some(Json::Number(Number::Fixed { unscaled, .. })) => Some(unscaled),
                    _ => None,
                });
                let values: Decimal128Array = values.collect();
                Arc::new(values.with_data_type(self.data_type()))
            }
            GivesBoolean => Arc::new(BooleanArray::from_iter(rows.into_iter().map(
                |row| match row {
                    Some(Json::Bool(b)) => Some(b),
                    _ => None,
                },
            ))),
            GivesText => Arc::new(StringArray::from_iter(rows.into_iter().map(text))),
            Own(name) => own(name, rows)?,
            Float => Arc::new(Float64Array::from_iter(rows.into_iter().map(
                |row| match row {
                    Some(Json::Number(n)) => Some(n.double()),
                    _ => None,
                },
            ))),
        })
    }
}

impl Function {
    fn spec(&self) -> &'static Spec {
        &FUNCTIONS[self.place]
    }

    fn takes(&self, place: usize) -> Takes {
        let takes = self.spec().takes;
        takes[place.min(takes.len() - 1)]
    }
}

impl ScalarUDFImpl for Function {
    fn name(&self) -> &'static str {
        self.spec().name
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        datafusion::common::internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let spec = self.spec();
        let got = args.arg_fields.len();
        if got < spec.least {
            return Err(sf(arity(spec.name, spec.least, got)));
        }
        if got > spec.takes.len() && !spec.repeats {
            return Err(sf(arity(spec.name, spec.takes.len(), got)));
        }
        if let Some(error) = variant_only(spec.name, &args) {
            return Err(error);
        }
        let fits = args
            .arg_fields
            .iter()
            .enumerate()
            .all(|(i, field)| self.takes(i).accepts(field.data_type()));
        if !fits {
            return Err(sf(invalid_types(spec.name, &args)));
        }
        let field = Field::new(spec.name, spec.gives.data_type(), true);
        Ok(Arc::new(match spec.gives {
            GivesText => sized::longest(field),
            // Recorded 2027-01-01 (#1716).
            Own("BINARY") => sized::longest_binary(field),
            _ => field,
        }))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let rows = args.number_rows;
        let mut columns = args
            .args
            .iter()
            .zip(&args.arg_fields)
            .enumerate()
            .map(|(place, (a, field))| {
                let mut column = a.to_array(rows)?;
                // JSON writes `12.5` for a `12.50`, and a text has each digit
                // of the scale (recorded 2027-01-01, #1716).
                let is_key =
                    place > 0 && matches!(self.spec().name, "object_delete" | "object_pick");
                let is_text = is_key || matches!(self.takes(place), Text);
                if is_text && column.data_type().is_decimal() {
                    column = to_text(&column)?;
                }
                let column = values_of_scale(&column, scale_of(field));
                Ok(column.map_err(sf)?.into_iter())
            })
            .collect::<Result<Vec<_>>>()?;
        // A constant NULL makes the call NULL before a number is read of a text.
        let types = args.arg_fields.iter().map(|field| field.data_type());
        let types: Vec<&DataType> = types.collect();
        let is_null = |(place, arg): (usize, &ColumnarValue)| {
            matches!(arg, ColumnarValue::Scalar(v) if v.is_null())
                && !matches!(self.takes(place), Any | Element)
        };
        let reads = !args.args.iter().enumerate().any(is_null);
        let mut out = Vec::with_capacity(rows);
        for _ in 0..rows {
            let row = columns
                .iter_mut()
                .enumerate()
                .map(|(i, column)| {
                    let value = column.next().flatten();
                    let read = reads || !matches!(self.takes(i), NUMBER | PLACE);
                    argument(self.takes(i), value.filter(|_| read), types[i])
                })
                .collect::<SfResult<Vec<_>>>()
                .map_err(sf)?;
            out.push(answer(self.spec().name, row).map_err(sf)?);
        }
        let column = self.spec().gives.column(out).map_err(sf)?;
        Ok(ColumnarValue::Array(column))
    }
}
