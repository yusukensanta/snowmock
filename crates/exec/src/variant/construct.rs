//! Functions that build semi-structured values and ask what one holds.
//!
//! | Function | Result |
//! | --- | --- |
//! | `array_construct(x, …)` | an `ARRAY` of the arguments; a SQL NULL takes a place, printed `undefined` |
//! | `object_construct('k', x, …)` | an `OBJECT`; a pair whose key or value is SQL NULL is left out |
//! | `array_size(a)` | the number of elements; NULL for a `VARIANT` that holds no array |
//! | `object_keys(o)` | the keys of an object, as an `ARRAY` |
//! | `typeof(v)` | the kind of the value: `INTEGER`, `DECIMAL`, `DOUBLE`, `VARCHAR`, `BOOLEAN`, `NULL_VALUE`, `ARRAY`, `OBJECT` |
//! | `is_array(v)`, `is_object(v)`, … | whether the value is of that kind |
//! | `try_parse_json(text)` | `parse_json`, with NULL for text that is not JSON |
//! | `array_agg(x)` | an `ARRAY` of a group's values that are not NULL, in the order `ORDER BY` inside the call gives |

use std::collections::BTreeSet;
use std::sync::Arc;

use arrow::array::{
    Array, ArrayRef, AsArray, BooleanBuilder, Decimal128Array, StringArray, StringBuilder,
};
use arrow::compute::cast;
use arrow::datatypes::{DataType, Field, FieldRef};
use arrow::row::{RowConverter, SortField};
use datafusion::common::ScalarValue;
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::function::{AccumulatorArgs, StateFieldsArgs};
use datafusion::logical_expr::utils::AggregateOrderSensitivity;
use datafusion::logical_expr::{
    Accumulator, AggregateUDF, AggregateUDFImpl, ColumnarValue, ReturnFieldArgs,
    ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, TypeSignature, Volatility,
};
use snowmock_core::{SfError, SfResult};

use super::arrays::{duplicate_key, invalid_types};
use super::compare::key;
use super::functions::{convertible, duplicates, is_binary, values, values_of_scale};
use super::json::{self, Duplicates, Json, Number};
use super::{Kind, failed_cast};
use crate::format_funcs::scale_of;
use crate::instants::Stamp;
use crate::sized;

pub(crate) const ARRAY_AGG: &str = "array_agg";

/// What `is_…` asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Is {
    Array,
    Object,
    Boolean,
    Varchar,
    Integer,
    Decimal,
    Double,
    NullValue,
    /// The kind that `TYPEOF` calls this.
    Typed(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Which {
    ArrayConstruct,
    /// Without the NULLs, SQL's and JSON's.
    ArrayConstructCompact,
    ObjectConstruct,
    /// With a JSON `null` for a value that is SQL NULL.
    ObjectConstructKeepNull,
    ArraySize,
    ObjectKeys,
    TypeOf,
    Is(Is, &'static str),
    TryParseJson,
}

const ALL: [Which; 24] = [
    Which::ArrayConstruct,
    Which::ArrayConstructCompact,
    Which::ObjectConstruct,
    Which::ObjectConstructKeepNull,
    Which::ArraySize,
    Which::ObjectKeys,
    Which::TypeOf,
    Which::TryParseJson,
    Which::Is(Is::Array, "is_array"),
    Which::Is(Is::Object, "is_object"),
    Which::Is(Is::Boolean, "is_boolean"),
    Which::Is(Is::Varchar, "is_varchar"),
    Which::Is(Is::Varchar, "is_char"),
    Which::Is(Is::Integer, "is_integer"),
    Which::Is(Is::Decimal, "is_decimal"),
    Which::Is(Is::Double, "is_double"),
    Which::Is(Is::NullValue, "is_null_value"),
    Which::Is(Is::Typed("DATE"), "is_date"),
    Which::Is(Is::Typed("DATE"), "is_date_value"),
    Which::Is(Is::Typed("TIME"), "is_time"),
    Which::Is(Is::Typed("TIMESTAMP_NTZ"), "is_timestamp_ntz"),
    Which::Is(Is::Typed("TIMESTAMP_LTZ"), "is_timestamp_ltz"),
    Which::Is(Is::Typed("TIMESTAMP_TZ"), "is_timestamp_tz"),
    Which::Is(Is::Typed("BINARY"), "is_binary"),
];

/// `IS_REAL` is `IS_DOUBLE`.
const IS_REAL: Which = Which::Is(Is::Double, "is_real");

const fn name_of(which: Which) -> &'static str {
    match which {
        Which::ArrayConstruct => "array_construct",
        Which::ArrayConstructCompact => "array_construct_compact",
        Which::ObjectConstruct => "object_construct",
        Which::ObjectConstructKeepNull => "object_construct_keep_null",
        Which::ArraySize => "array_size",
        Which::ObjectKeys => "object_keys",
        Which::TypeOf => "typeof",
        Which::Is(_, name) => name,
        Which::TryParseJson => "try_parse_json",
    }
}

/// Whether `name` is one of this module's scalar functions.
pub(super) fn is_ours(name: &str) -> bool {
    ALL.iter().chain([&IS_REAL]).any(|w| name_of(*w) == name)
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Function {
    which: Which,
    signature: Signature,
}

/// The scalar functions to register in every engine session.
pub(super) fn functions() -> Vec<ScalarUDF> {
    ALL.into_iter()
        .chain([IS_REAL])
        .map(|which| {
            ScalarUDF::from(Function {
                which,
                signature: Signature::one_of(
                    vec![TypeSignature::VariadicAny, TypeSignature::Nullary],
                    Volatility::Immutable,
                ),
            })
        })
        .collect()
}

fn sf(e: SfError) -> DataFusionError {
    DataFusionError::External(Box::new(e))
}

fn is_text(t: &DataType) -> bool {
    matches!(t, DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View)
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

/// The kind of `value`, as `TYPEOF` names it.
fn type_name(value: &Json) -> &'static str {
    match value {
        Json::Null | Json::Undefined => "NULL_VALUE",
        Json::Bool(_) => "BOOLEAN",
        Json::Number(Number::Fixed { scale: 0, .. }) => "INTEGER",
        Json::Number(Number::Fixed { .. }) => "DECIMAL",
        Json::Number(Number::Double(_)) => "DOUBLE",
        Json::String(_) => "VARCHAR",
        Json::Typed(v) => v.name(),
        Json::Array(_) => "ARRAY",
        Json::Object(_) => "OBJECT",
    }
}

fn is(what: Is, value: &Json) -> bool {
    match what {
        Is::Array => matches!(value, Json::Array(_)),
        Is::Object => matches!(value, Json::Object(_)),
        Is::Boolean => matches!(value, Json::Bool(_)),
        Is::Varchar => matches!(value, Json::String(_)),
        Is::Integer => matches!(value, Json::Number(Number::Fixed { scale: 0, .. })),
        // An integer is a decimal, and any number is a double.
        Is::Decimal => matches!(value, Json::Number(Number::Fixed { .. })),
        Is::Double => matches!(value, Json::Number(_)),
        Is::NullValue => matches!(value, Json::Null),
        Is::Typed(name) => matches!(value, Json::Typed(v) if v.name() == name),
    }
}

/// Each row's value of a semi-structured column (`None`: NULL).
fn semi(array: &ArrayRef) -> SfResult<Vec<Option<Json>>> {
    values(array)
}

/// A column of `kind` from each row's value.
fn column(kind: Kind, rows: impl IntoIterator<Item = Option<Json>>) -> ArrayRef {
    let mut out = StringBuilder::new();
    for row in rows {
        out.append_option(row.map(|v| v.stored()));
    }
    kind.column(out.finish())
}

fn too_deep() -> SfError {
    SfError::not_supported("a value nested deeper than 1,000 levels")
}

fn array_construct(
    args: &[ArrayRef],
    scales: &[u8],
    rows: usize,
    compact: bool,
) -> SfResult<ArrayRef> {
    let columns = args
        .iter()
        .zip(scales)
        .map(|(a, &scale)| values_of_scale(a, scale))
        .collect::<SfResult<Vec<_>>>()?;
    let mut built = Vec::with_capacity(rows);
    for i in 0..rows {
        let items: Vec<Json> = columns
            .iter()
            .map(|c| c[i].clone().unwrap_or(Json::Undefined))
            // `_COMPACT` leaves out SQL NULL and keeps JSON `null`.
            .filter(|v| !compact || !matches!(v, Json::Undefined))
            .collect();
        let value = Json::Array(items);
        if value.depth() > json::MAX_DEPTH {
            return Err(too_deep());
        }
        built.push(Some(value));
    }
    Ok(column(Kind::Array, built))
}

fn object_construct(
    args: &[ArrayRef],
    scales: &[u8],
    rows: usize,
    keep_null: bool,
) -> SfResult<ArrayRef> {
    let mut pairs = Vec::new();
    for (pair, scales) in args.chunks(2).zip(scales.chunks(2)) {
        let ([key, value], [_, scale]) = (pair, scales) else {
            return Err(SfError::internal("OBJECT_CONSTRUCT with an odd argument"));
        };
        let key = cast(key, &DataType::Utf8).map_err(|e| SfError::internal(format!("key: {e}")))?;
        pairs.push((key, values_of_scale(value, *scale)?));
    }
    let mut built = Vec::with_capacity(rows);
    for i in 0..rows {
        let mut object: Vec<(String, Json)> = Vec::new();
        for (key, value) in &pairs {
            let key = key.as_string::<i32>();
            // A pair with a NULL key or a NULL value is left out.
            let value = match &value[i] {
                None if keep_null => Json::Null,
                None => continue,
                Some(value) => value.clone(),
            };
            if key.is_null(i) {
                continue;
            }
            match object.binary_search_by(|(k, _)| k.as_str().cmp(key.value(i))) {
                Ok(_) => return Err(duplicate_key(key.value(i))),
                Err(at) => object.insert(at, (key.value(i).to_string(), value)),
            }
        }
        let value = Json::Object(object);
        if value.depth() > json::MAX_DEPTH {
            return Err(too_deep());
        }
        built.push(Some(value));
    }
    Ok(column(Kind::Object, built))
}

fn try_parse_json(array: &ArrayRef, mode: Duplicates) -> SfResult<ArrayRef> {
    if *array.data_type() == DataType::Null {
        return Ok(Kind::Variant.column(StringArray::new_null(array.len())));
    }
    // A value that isn't a string is read as its text, as `PARSE_JSON` reads it.
    Ok(column(
        Kind::Variant,
        values(array)?.into_iter().map(|v| {
            let text = v.and_then(Json::varchar)?;
            json::parse(&text, mode).ok().flatten()
        }),
    ))
}

impl Function {
    /// Fails a call that the function can't answer, from its arguments' types.
    fn check(&self, args: &ReturnFieldArgs) -> Result<()> {
        let types: Vec<&DataType> = args.arg_fields.iter().map(|f| f.data_type()).collect();
        let types = types.as_slice();
        let name = name_of(self.which);
        let refused = |what: String| Err(sf(SfError::not_supported(what)));
        let upper = name.to_ascii_uppercase();
        match self.which {
            Which::ArrayConstruct | Which::ArrayConstructCompact => {
                if let Some(t) = types.iter().find(|t| !convertible(t)) {
                    return refused(format!("{upper} of a value of the engine type {t}"));
                }
            }
            Which::ObjectConstruct | Which::ObjectConstructKeepNull => {
                if types.len() % 2 == 1 {
                    return Err(sf(SfError::new(
                        "000909",
                        "22023",
                        format!(
                            "SQL compilation error: error line 0 at position 0\ninvalid number of arguments for [{name}], expected {}, got {}",
                            types.len() + 1,
                            types.len()
                        ),
                    )));
                }
                for pair in types.chunks(2) {
                    if !is_text(pair[0]) && *pair[0] != DataType::Null {
                        let got = crate::sf_type_of(pair[0])
                            .map_or_else(|_| pair[0].to_string(), |t| t.to_string());
                        return Err(sf(SfError::new(
                            "002270",
                            "22000",
                            format!(
                                "SQL compilation error:\nFunction {upper} does not support {got} argument type for keys"
                            ),
                        )));
                    }
                    if !convertible(pair[1]) {
                        return refused(format!(
                            "{upper} of a value of the engine type {}",
                            pair[1]
                        ));
                    }
                }
            }
            _ => {
                let most = if self.which == Which::TryParseJson {
                    2
                } else {
                    1
                };
                let Some(first) = types.first().filter(|_| types.len() <= most) else {
                    return Err(arity(name, 1, types.len()));
                };
                let kind = Kind::of(first);
                let null = **first == DataType::Null;
                let known = match self.which {
                    // What `PARSE_JSON` takes: any other value is read as its text.
                    Which::TryParseJson => {
                        if !convertible(first)
                            || is_binary(first)
                            || matches!(kind, Some(Kind::Object | Kind::Array))
                        {
                            return Err(sf(invalid_types(name, args)));
                        }
                        true
                    }
                    // A number or a boolean is a `VARIANT` that holds no array
                    // (recorded 2027-01-01, #1716).
                    Which::ArraySize => {
                        null || kind.is_some() || first.is_numeric() || **first == DataType::Boolean
                    }
                    Which::ObjectKeys => null || matches!(kind, Some(Kind::Object | Kind::Variant)),
                    // What a `VARIANT` of the value would answer. A value that is a
                    // string, a date, a time, a timestamp or bytes isn't one
                    // without a cast (recorded 2027-01-01, #1716).
                    _ => {
                        if is_text(first)
                            || is_binary(first)
                            || Stamp::of(first).is_some()
                            || matches!(first, DataType::Date32 | DataType::Time64(_))
                        {
                            return Err(sf(invalid_types(name, args)));
                        }
                        convertible(first)
                    }
                };
                if !known {
                    return Err(sf(match self.which {
                        Which::TypeOf | Which::Is(..) => SfError::not_supported(format!(
                            "{upper} of a value of the engine type {first}"
                        )),
                        _ => invalid_types(name, args),
                    }));
                }
                if types.len() == 2 {
                    duplicates(args.scalar_arguments.get(1).copied().flatten())?;
                }
            }
        }
        Ok(())
    }
}

impl ScalarUDFImpl for Function {
    fn name(&self) -> &'static str {
        name_of(self.which)
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        datafusion::common::internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        self.check(&args)?;
        let (ty, nullable) = match self.which {
            Which::ObjectConstruct | Which::ObjectConstructKeepNull => {
                (Kind::Object.data_type(), true)
            }
            Which::ArrayConstruct | Which::ArrayConstructCompact | Which::ObjectKeys => {
                (Kind::Array.data_type(), true)
            }
            Which::TryParseJson => (Kind::Variant.data_type(), true),
            Which::ArraySize => (DataType::Decimal128(9, 0), true),
            Which::TypeOf => (DataType::Utf8, true),
            Which::Is(..) => (DataType::Boolean, true),
        };
        let field = Field::new(self.name(), ty, nullable);
        Ok(Arc::new(match self.which {
            Which::TypeOf => sized::longest(field),
            _ => field,
        }))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let rows = args.number_rows;
        let arrays = args
            .args
            .iter()
            .map(|a| a.to_array(rows))
            .collect::<Result<Vec<_>>>()?;
        let scales: Vec<u8> = args.arg_fields.iter().map(|f| scale_of(f)).collect();
        let first = || {
            arrays
                .first()
                .ok_or_else(|| arity(self.name(), 1, 0))
                .and_then(|a| semi(a).map_err(sf))
        };
        let out: ArrayRef = match self.which {
            Which::ArrayConstruct | Which::ArrayConstructCompact => {
                let compact = self.which == Which::ArrayConstructCompact;
                array_construct(&arrays, &scales, rows, compact).map_err(sf)?
            }
            Which::ObjectConstruct | Which::ObjectConstructKeepNull => {
                let keep_null = self.which == Which::ObjectConstructKeepNull;
                object_construct(&arrays, &scales, rows, keep_null).map_err(sf)?
            }
            Which::TryParseJson => {
                let Some(text) = arrays.first() else {
                    return Err(arity(self.name(), 1, 0));
                };
                let mode = match args.args.get(1) {
                    Some(ColumnarValue::Scalar(mode)) => duplicates(Some(mode))?,
                    _ => Duplicates::Reject,
                };
                try_parse_json(text, mode).map_err(sf)?
            }
            Which::ArraySize => {
                let sizes: Decimal128Array = first()?
                    .into_iter()
                    .map(|value| match value {
                        Some(Json::Array(items)) => i128::try_from(items.len()).ok(),
                        _ => None,
                    })
                    .collect();
                Arc::new(sizes.with_data_type(DataType::Decimal128(9, 0)))
            }
            Which::ObjectKeys => {
                let mut built = Vec::new();
                for value in first()? {
                    built.push(match value {
                        Some(Json::Object(pairs)) => Some(Json::Array(
                            pairs.into_iter().map(|(k, _)| Json::String(k)).collect(),
                        )),
                        None | Some(Json::Null) => None,
                        Some(other) => return Err(sf(failed_cast(&other, "OBJECT"))),
                    });
                }
                column(Kind::Array, built)
            }
            Which::TypeOf => {
                let mut out = StringBuilder::new();
                for value in first()? {
                    out.append_option(value.as_ref().map(type_name));
                }
                Arc::new(out.finish())
            }
            Which::Is(what, _) => {
                let mut out = BooleanBuilder::new();
                for value in first()? {
                    out.append_option(value.as_ref().map(|v| is(what, v)));
                }
                Arc::new(out.finish())
            }
        };
        Ok(ColumnarValue::Array(out))
    }
}

/// `ARRAY_AGG`, in place of the engine's, which makes a list.
#[derive(Debug, PartialEq, Eq, Hash)]
struct ArrayAgg {
    signature: Signature,
    /// Counts equal values once, whatever the call says.
    distinct: bool,
    /// Whether it is NULL for an outer row without a match, as in a correlated scalar
    /// subquery.
    alone: bool,
}

/// `function`, if it is an `ARRAY_AGG`, as a correlated scalar subquery has it.
pub(super) fn array_agg_alone(function: &AggregateUDF) -> Option<AggregateUDF> {
    let array_agg = function.inner().downcast_ref::<ArrayAgg>()?;
    Some(AggregateUDF::from(ArrayAgg {
        signature: array_agg.signature.clone(),
        distinct: array_agg.distinct,
        alone: true,
    }))
}

/// The aggregate to register in every engine session.
pub(super) fn array_agg() -> AggregateUDF {
    AggregateUDF::from(ArrayAgg {
        signature: Signature::any(1, Volatility::Immutable),
        distinct: false,
        alone: false,
    })
}

/// `ARRAY_AGG(DISTINCT …)` for a call that the engine mustn't see as `DISTINCT`.
pub(crate) fn array_agg_distinct() -> AggregateUDF {
    AggregateUDF::from(ArrayAgg {
        signature: Signature::any(1, Volatility::Immutable),
        distinct: true,
        alone: false,
    })
}

impl AggregateUDFImpl for ArrayAgg {
    fn name(&self) -> &'static str {
        ARRAY_AGG
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, arg_types: &[DataType]) -> Result<DataType> {
        match arg_types.first() {
            Some(t) if convertible(t) => Ok(Kind::Array.data_type()),
            other => Err(sf(SfError::not_supported(format!(
                "ARRAY_AGG of a value of the engine type {}",
                other.map_or_else(|| "?".to_string(), ToString::to_string)
            )))),
        }
    }

    fn accumulator(&self, args: AccumulatorArgs) -> Result<Box<dyn Accumulator>> {
        // The keys of `ORDER BY` in a form whose bytes order like the keys.
        let fields = args
            .order_bys
            .iter()
            .map(|key| {
                Ok(SortField::new_with_options(
                    key.expr.data_type(args.schema)?,
                    key.options,
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        let keys = if fields.is_empty() {
            None
        } else {
            Some(RowConverter::new(fields)?)
        };
        Ok(Box::new(Collected {
            items: Vec::new(),
            keys,
            distinct: args.is_distinct || self.distinct,
            scale: args.expr_fields.first().map_or(9, |f| scale_of(f)),
        }))
    }

    /// The value over no rows, which an outer row without a match has beside a
    /// `LATERAL`.
    fn default_value(&self, data_type: &DataType) -> Result<ScalarValue> {
        if self.alone {
            return ScalarValue::try_from(data_type);
        }
        Collected {
            items: Vec::new(),
            keys: None,
            distinct: false,
            scale: 9,
        }
        .evaluate()
    }

    fn state_fields(&self, _args: StateFieldsArgs) -> Result<Vec<FieldRef>> {
        Ok(vec![Arc::new(Field::new("items", DataType::Utf8, true))])
    }

    /// The accumulator orders its values itself: the engine can sort a
    /// group's input for one order only, and not across the parts of a
    /// group that are collected apart.
    fn order_sensitivity(&self) -> AggregateOrderSensitivity {
        AggregateOrderSensitivity::Beneficial
    }

    fn with_beneficial_ordering(
        self: Arc<Self>,
        _beneficial_ordering: bool,
    ) -> Result<Option<Arc<dyn AggregateUDFImpl>>> {
        Ok(Some(self))
    }
}

/// A group's values so far, each with its `ORDER BY` key if there is one.
#[derive(Debug)]
struct Collected {
    items: Vec<(Vec<u8>, Json)>,
    keys: Option<RowConverter>,
    /// Whether equal values count once.
    distinct: bool,
    /// The scale of the type of the values.
    scale: u8,
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok())
        .collect()
}

impl Collected {
    /// The values in order: by key, and as they came where keys are equal
    /// or there are none.
    fn ordered(&self) -> Vec<Json> {
        let mut items: Vec<&(Vec<u8>, Json)> = self.items.iter().collect();
        if self.keys.is_some() {
            items.sort_by(|a, b| a.0.cmp(&b.0));
        }
        let mut seen = BTreeSet::new();
        items
            .into_iter()
            .map(|(_, item)| item)
            .filter(|item| !self.distinct || seen.insert(key(item)))
            .cloned()
            .collect()
    }
}

impl Accumulator for Collected {
    fn update_batch(&mut self, values_in: &[ArrayRef]) -> Result<()> {
        let Some((column, order)) = values_in.split_first() else {
            return Ok(());
        };
        let rows = match &self.keys {
            Some(converter) => Some(converter.convert_columns(order)?),
            None => None,
        };
        let items = values_of_scale(column, self.scale).map_err(sf)?;
        for (i, item) in items.into_iter().enumerate() {
            // A SQL NULL is left out; JSON null stays.
            if let Some(item) = item {
                let key = rows
                    .as_ref()
                    .map_or_else(Vec::new, |r| r.row(i).as_ref().to_vec());
                self.items.push((key, item));
            }
        }
        Ok(())
    }

    fn evaluate(&mut self) -> Result<ScalarValue> {
        let value = Json::Array(self.ordered());
        if value.depth() > json::MAX_DEPTH {
            return Err(sf(too_deep()));
        }
        let column = Kind::Array.column(StringArray::from(vec![Some(value.stored())]));
        ScalarValue::try_from_array(&column, 0)
    }

    fn size(&self) -> usize {
        size_of_val(self)
            + self
                .items
                .iter()
                .map(|(key, _)| key.len() + size_of::<Json>())
                .sum::<usize>()
    }

    /// The values and their keys, one on each line: the key in hex, a
    /// space, the value's stored text (which has no line break in it).
    fn state(&mut self) -> Result<Vec<ScalarValue>> {
        let mut text = String::new();
        for (key, item) in &self.items {
            text.push_str(&hex(key));
            text.push(' ');
            text.push_str(&item.stored());
            text.push('\n');
        }
        Ok(vec![ScalarValue::Utf8(Some(text))])
    }

    fn merge_batch(&mut self, states: &[ArrayRef]) -> Result<()> {
        let Some(state) = states.first() else {
            return Ok(());
        };
        let broken = || {
            sf(SfError::internal(
                "ARRAY_AGG state is not as it was written",
            ))
        };
        for text in state.as_string::<i32>().iter().flatten() {
            for line in text.lines() {
                let (key, item) = line.split_once(' ').ok_or_else(broken)?;
                self.items.push((
                    unhex(key).ok_or_else(broken)?,
                    json::read(item).map_err(sf)?,
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn kinds_have_snowflake_s_names() {
        let name = |text: &str| type_name(&json::parse(text, Duplicates::Reject).unwrap().unwrap());
        assert_eq!(name("-17"), "INTEGER");
        assert_eq!(name("123.12"), "DECIMAL");
        assert_eq!(name("1.912e2"), "DOUBLE");
        assert_eq!(name("\"x\""), "VARCHAR");
        assert_eq!(name("true"), "BOOLEAN");
        assert_eq!(name("null"), "NULL_VALUE");
        assert_eq!(name("[]"), "ARRAY");
        assert_eq!(name("{}"), "OBJECT");
    }

    #[test]
    fn a_group_s_parts_merge_and_order_by_their_keys() {
        use arrow::array::Int64Array;
        use arrow::compute::SortOptions;
        // Reading the values twice gives them twice: a window does.
        let twice = |c: &Collected| (c.ordered(), c.ordered());
        let converter = || {
            RowConverter::new(vec![SortField::new_with_options(
                DataType::Int64,
                SortOptions {
                    descending: true,
                    nulls_first: false,
                },
            )])
            .unwrap()
        };
        let part = |items: Vec<Option<&str>>, keys: Vec<Option<i64>>| {
            let mut c = Collected {
                items: Vec::new(),
                keys: Some(converter()),
                distinct: false,
                scale: 9,
            };
            c.update_batch(&[
                Arc::new(StringArray::from(items)) as ArrayRef,
                Arc::new(Int64Array::from(keys)),
            ])
            .unwrap();
            c
        };
        let mut a = part(
            vec![Some("x"), None, Some("y")],
            vec![Some(1), Some(9), Some(3)],
        );
        let mut b = part(vec![Some("w"), Some("n")], vec![Some(2), None]);
        let state = a.state().unwrap();
        b.merge_batch(&[state[0].to_array().unwrap()]).unwrap();
        assert_eq!(Json::Array(b.ordered()).stored(), r#"["y","w","x","n"]"#);
        let (first, second) = twice(&b);
        assert_eq!(first, second);
        // Without keys the values stay as they came.
        let mut plain = Collected {
            items: Vec::new(),
            keys: None,
            distinct: false,
            scale: 9,
        };
        plain
            .update_batch(&[Arc::new(StringArray::from(vec![Some("b"), Some("a")])) as ArrayRef])
            .unwrap();
        assert_eq!(Json::Array(plain.ordered()).stored(), r#"["b","a"]"#);
        assert_eq!(unhex(&hex(&[0, 255, 16])).unwrap(), [0, 255, 16]);
        assert!(unhex("zz").is_none());
    }
}
