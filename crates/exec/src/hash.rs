//! `HASH` and `HASH_AGG` (ADR 0018, #1204).
//!
//! Snowflake doesn't publish its algorithm, so the values here are snowmock's
//! own. Which values hash alike follows recordings (2026-12-28):
//!
//! - numbers, booleans, dates, times and timestamps are one number: a date its
//!   days and a time or a timestamp its seconds since 1970, so
//!   `HASH(DATE '1970-01-02') = HASH(1) = HASH(TRUE)`;
//! - strings and binary values are their bytes;
//! - in a `VARIANT`, a number and a string are as outside; a boolean, a `null`,
//!   a date and the like are not;
//! - NULL is a value of its own, and the arguments keep their order.
//!
//! **The values must not change**: users store them. What is hashed is written
//! by [`encode`] and hashed with SHA-256; the tests pin both.

use std::collections::BTreeSet;
use std::sync::Arc;

use arrow::array::{Array, ArrayRef, AsArray, Decimal128Array};
use arrow::datatypes::{DataType, Decimal128Type, Field, FieldRef, Float64Type, TimeUnit};
use datafusion::common::config::ConfigOptions;
use datafusion::common::tree_node::{Transformed, TreeNode as _};
use datafusion::common::{ScalarValue, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::function::{AccumulatorArgs, StateFieldsArgs};
use datafusion::logical_expr::{
    Accumulator, AggregateUDF, AggregateUDFImpl, ColumnarValue, Expr, LogicalPlan, ReturnFieldArgs,
    ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, Volatility, WindowFunctionDefinition,
};
use datafusion::optimizer::analyzer::AnalyzerRule;
use sha2::{Digest, Sha256};
use snowmock_core::SfError;

use crate::instants::{self, Stamp};
use crate::ltz::{input_schema, map_named};
use crate::variant::json::{self, Json, Number};
use crate::variant::typed::Typed;
use crate::variant::{Kind as Semi, columns_for_stars};
use crate::{args, int_args};

/// What a value is written as, before it.
mod tag {
    pub(super) const NULL: u8 = 0;
    pub(super) const NUMBER: u8 = 1;
    pub(super) const NAN: u8 = 2;
    pub(super) const INFINITY: u8 = 3;
    pub(super) const NEGATIVE_INFINITY: u8 = 4;
    pub(super) const BYTES: u8 = 5;
    pub(super) const BOOL: u8 = 6;
    pub(super) const JSON_NULL: u8 = 7;
    pub(super) const UNDEFINED: u8 = 8;
    pub(super) const ARRAY: u8 = 9;
    pub(super) const OBJECT: u8 = 10;
    pub(super) const TYPED: u8 = 11;
}

/// Sets the hashes of a row apart from those that `HASH_AGG` adds up, so that
/// `HASH_AGG` of one row isn't its `HASH`.
const ROW: &[u8] = b"snowmock:hash:1";
const GATHERED: &[u8] = b"snowmock:hash_agg:1";

/// Seconds have this many places.
const SECONDS: i32 = 9;

/// `unscaled / 10^scale`, written one way however many places it has.
fn number(mut unscaled: i128, mut scale: i32, out: &mut Vec<u8>) {
    if unscaled == 0 {
        scale = 0;
    }
    while unscaled != 0 && unscaled % 10 == 0 {
        unscaled /= 10;
        scale -= 1;
    }
    out.push(tag::NUMBER);
    out.extend(unscaled.to_le_bytes());
    out.extend(scale.to_le_bytes());
}

/// A double as the shortest decimal number that reads back as it, so that
/// `0.1::FLOAT` is `0.1`.
fn float(value: f64, out: &mut Vec<u8>) -> Result<()> {
    if value.is_nan() {
        out.push(tag::NAN);
        return Ok(());
    }
    if value.is_infinite() {
        out.push(if value > 0.0 {
            tag::INFINITY
        } else {
            tag::NEGATIVE_INFINITY
        });
        return Ok(());
    }
    let text = format!("{value:e}");
    let unreadable = || DataFusionError::Internal(format!("a double written as {text}"));
    let (mantissa, exponent) = text.split_once('e').ok_or_else(unreadable)?;
    let places = mantissa.split_once('.').map_or(0, |(_, after)| after.len());
    let places = i32::try_from(places).map_err(|_| unreadable())?;
    let digits: i128 = mantissa
        .replace('.', "")
        .parse()
        .map_err(|_| unreadable())?;
    let exponent: i32 = exponent.parse().map_err(|_| unreadable())?;
    number(digits, places - exponent, out);
    Ok(())
}

fn bytes(value: &[u8], out: &mut Vec<u8>) {
    out.push(tag::BYTES);
    counted(value, out);
}

/// `value` after its length, so that it ends where it says.
fn counted(value: &[u8], out: &mut Vec<u8>) {
    out.extend((value.len() as u64).to_le_bytes());
    out.extend(value);
}

/// A value of a `VARIANT`, an `OBJECT` or an `ARRAY`.
fn semi(value: &Json, out: &mut Vec<u8>) -> Result<()> {
    match value {
        Json::Null => out.push(tag::JSON_NULL),
        Json::Undefined => out.push(tag::UNDEFINED),
        Json::Bool(b) => out.extend([tag::BOOL, u8::from(*b)]),
        Json::Number(Number::Fixed { unscaled, scale }) => {
            number(*unscaled, i32::from(*scale), out);
        }
        Json::Number(Number::Double(v)) => float(*v, out)?,
        Json::String(s) => bytes(s.as_bytes(), out),
        // Its form is to be chosen, as the values never change (ADR 0018).
        Json::Typed(Typed::Uuid(_)) => {
            return Err(DataFusionError::External(Box::new(SfError::not_supported(
                "HASH of a UUID",
            ))));
        }
        Json::Typed(_) => {
            // Its stored text, without the scale it was declared with.
            let mut value = value.clone();
            value.drop_scales();
            out.push(tag::TYPED);
            counted(value.stored().as_bytes(), out);
        }
        Json::Array(values) => {
            out.push(tag::ARRAY);
            out.extend((values.len() as u64).to_le_bytes());
            for value in values {
                semi(value, out)?;
            }
        }
        Json::Object(entries) => {
            out.push(tag::OBJECT);
            out.extend((entries.len() as u64).to_le_bytes());
            for (key, value) in entries {
                counted(key.as_bytes(), out);
                semi(value, out)?;
            }
        }
    }
    Ok(())
}

/// Writes row `row` of `array` to `out`.
fn encode(array: &ArrayRef, row: usize, out: &mut Vec<u8>) -> Result<()> {
    let ty = array.data_type();
    if *ty == DataType::Null || array.is_null(row) {
        out.push(tag::NULL);
        return Ok(());
    }
    let one = || array.slice(row, 1);
    if let Some(stamp) = Stamp::of(ty) {
        let nanos = if stamp == Stamp::Tz {
            instants::zoned(&one())?.next().flatten().map(|(at, _)| at)
        } else {
            instants::values(&one())?.next().flatten()
        };
        match nanos {
            Some(nanos) => number(nanos, SECONDS, out),
            None => out.push(tag::NULL),
        }
        return Ok(());
    }
    if Semi::of(ty).is_some() {
        let text = array.as_struct().column(0).as_string::<i32>().value(row);
        return semi(&json::read(text).map_err(int_args::sf)?, out);
    }
    let cast = |to: &DataType| arrow::compute::cast(&one(), to);
    match ty {
        DataType::Boolean => number(i128::from(array.as_boolean().value(row)), 0, out),
        DataType::Decimal128(_, scale) => {
            let value = array.as_primitive::<Decimal128Type>().value(row);
            number(value, i32::from(*scale), out);
        }
        ty if ty.is_integer() => {
            let value = cast(&DataType::Decimal128(38, 0))?;
            number(value.as_primitive::<Decimal128Type>().value(0), 0, out);
        }
        ty if ty.is_floating() => {
            let value = cast(&DataType::Float64)?;
            float(value.as_primitive::<Float64Type>().value(0), out)?;
        }
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => {
            let value = cast(&DataType::Utf8)?;
            bytes(value.as_string::<i32>().value(0).as_bytes(), out);
        }
        DataType::Binary
        | DataType::LargeBinary
        | DataType::BinaryView
        | DataType::FixedSizeBinary(_) => {
            let value = cast(&DataType::Binary)?;
            bytes(value.as_binary::<i32>().value(0), out);
        }
        DataType::Date32 => {
            let days = cast(&DataType::Int32)?;
            let days = days.as_primitive::<arrow::datatypes::Int32Type>().value(0);
            number(i128::from(days), 0, out);
        }
        DataType::Time64(TimeUnit::Nanosecond) | DataType::Timestamp(TimeUnit::Nanosecond, _) => {
            let nanos = cast(&DataType::Int64)?;
            let nanos = nanos.as_primitive::<arrow::datatypes::Int64Type>().value(0);
            number(i128::from(nanos), SECONDS, out);
        }
        other => {
            let what = format!("HASH of a value of the engine's type {other}");
            return Err(int_args::sf(SfError::not_supported(what)));
        }
    }
    Ok(())
}

/// The hash of row `row` of `arrays`, in the domain `domain`: the first 8 bytes
/// of a SHA-256, low byte first.
fn hashed(domain: &[u8], arrays: &[ArrayRef], row: usize) -> Result<i64> {
    let mut written = Vec::new();
    for array in arrays {
        encode(array, row, &mut written)?;
    }
    let mut hasher = Sha256::new();
    hasher.update(domain);
    hasher.update((arrays.len() as u64).to_le_bytes());
    hasher.update(&written);
    let digest = hasher.finalize();
    let mut first = [0; 8];
    first.copy_from_slice(&digest[..8]);
    Ok(i64::from_le_bytes(first))
}

/// Writes out the `*` and `t.*` of a `HASH_AGG`, whose planner is told no
/// columns (`HASH` gets its own from the planner), and makes
/// `HASH_AGG(DISTINCT …)` [`DISTINCT`].
#[derive(Debug)]
pub(crate) struct Stars;

impl AnalyzerRule for Stars {
    #[allow(deprecated)] // The engine still hands a `*` argument on so.
    fn analyze(&self, plan: LogicalPlan, _config: &ConfigOptions) -> Result<LogicalPlan> {
        plan.transform_up_with_subqueries(|node| {
            if !matches!(node, LogicalPlan::Aggregate(_) | LogicalPlan::Window(_)) {
                return Ok(Transformed::no(node));
            }
            let schema = input_schema(&node)?;
            map_named(node, |e| {
                e.transform_up(|mut e| {
                    let star = |a: &Expr| matches!(a, Expr::Wildcard { .. });
                    let mut changed = false;
                    let args = match &mut e {
                        Expr::AggregateFunction(f) if f.func.name() == "hash_agg" => {
                            if std::mem::take(&mut f.params.distinct) {
                                f.func = Arc::new(gathering(true));
                                changed = true;
                            }
                            &mut f.params.args
                        }
                        Expr::WindowFunction(w) if w.fun.name() == "hash_agg" => {
                            if std::mem::take(&mut w.params.distinct) {
                                let distinct = Arc::new(gathering(true));
                                w.fun = WindowFunctionDefinition::AggregateUDF(distinct);
                                changed = true;
                            }
                            &mut w.params.args
                        }
                        _ => return Ok(Transformed::no(e)),
                    };
                    if args.iter().any(star) {
                        *args = columns_for_stars(std::mem::take(args), &schema);
                        changed = true;
                    }
                    Ok(Transformed::new_transformed(e, changed))
                })
            })
        })
        .map(|t| t.data)
    }

    fn name(&self) -> &'static str {
        "snowmock_hash_stars"
    }
}

/// A `NUMBER(19,0)`, which every hash and every sum of them fits.
const TYPE: DataType = DataType::Decimal128(19, 0);

/// `HASH`, to register.
pub(crate) fn function() -> ScalarUDF {
    ScalarUDF::from(Hash {
        signature: Signature::user_defined(Volatility::Immutable),
    })
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Hash {
    signature: Signature,
}

impl ScalarUDFImpl for Hash {
    fn name(&self) -> &'static str {
        "hash"
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn coerce_types(&self, types: &[DataType]) -> Result<Vec<DataType>> {
        Ok(types.to_vec())
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        if args.arg_fields.is_empty() {
            return Err(int_args::sf(args::arity("HASH", 1, 0)));
        }
        Ok(Arc::new(Field::new(self.name(), TYPE, false)))
    }

    fn invoke_with_args(&self, call: ScalarFunctionArgs) -> Result<ColumnarValue> {
        args::result(&call.args, call.number_rows, |rows| {
            let arrays = call
                .args
                .iter()
                .map(|a| a.to_array(rows))
                .collect::<Result<Vec<_>>>()?;
            let hashes = (0..rows)
                .map(|row| hashed(ROW, &arrays, row).map(i128::from))
                .collect::<Result<Vec<_>>>()?;
            let hashes = Decimal128Array::from(hashes).with_precision_and_scale(19, 0)?;
            Ok(Arc::new(hashes))
        })
    }
}

/// The engine name of `HASH_AGG(DISTINCT …)`. It isn't the engine's `DISTINCT`:
/// that would group by the values first, which tells apart some that hash
/// alike (a `TIMESTAMP_TZ` at two offsets).
pub(crate) const DISTINCT: &str = "snowmock_hash_agg_distinct";

/// `HASH_AGG`, to register.
pub(crate) fn aggregate() -> AggregateUDF {
    gathering(false)
}

fn gathering(distinct: bool) -> AggregateUDF {
    AggregateUDF::from(HashAgg {
        distinct,
        signature: Signature::user_defined(Volatility::Immutable),
    })
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct HashAgg {
    /// Whether rows that hash alike count once.
    distinct: bool,
    signature: Signature,
}

impl AggregateUDFImpl for HashAgg {
    fn name(&self) -> &'static str {
        if self.distinct { DISTINCT } else { "hash_agg" }
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn coerce_types(&self, types: &[DataType]) -> Result<Vec<DataType>> {
        Ok(types.to_vec())
    }

    fn return_type(&self, types: &[DataType]) -> Result<DataType> {
        if types.is_empty() {
            return Err(int_args::sf(args::arity("HASH_AGG", 1, 0)));
        }
        Ok(TYPE)
    }

    fn is_nullable(&self) -> bool {
        false
    }

    /// Of no rows it is 0.
    fn default_value(&self, _: &DataType) -> Result<ScalarValue> {
        Ok(ScalarValue::Decimal128(Some(0), 19, 0))
    }

    fn state_fields(&self, args: StateFieldsArgs) -> Result<Vec<FieldRef>> {
        let name = format!("{}[hashes]", args.name);
        Ok(vec![Arc::new(Field::new(name, DataType::Binary, true))])
    }

    fn accumulator(&self, _: AccumulatorArgs) -> Result<Box<dyn Accumulator>> {
        Ok(Box::new(Sum {
            sum: 0,
            distinct: self.distinct.then(BTreeSet::new),
        }))
    }
}

/// The sum of the hashes of the rows, which wraps and takes no order.
#[derive(Debug)]
struct Sum {
    sum: i64,
    /// The hashes seen, where each counts once.
    distinct: Option<BTreeSet<i64>>,
}

impl Sum {
    fn add(&mut self, hash: i64) {
        if self.distinct.as_mut().is_none_or(|seen| seen.insert(hash)) {
            self.sum = self.sum.wrapping_add(hash);
        }
    }
}

impl Accumulator for Sum {
    fn update_batch(&mut self, values: &[ArrayRef]) -> Result<()> {
        for row in 0..values.first().map_or(0, Array::len) {
            self.add(hashed(GATHERED, values, row)?);
        }
        Ok(())
    }

    fn evaluate(&mut self) -> Result<ScalarValue> {
        Ok(ScalarValue::Decimal128(Some(self.sum.into()), 19, 0))
    }

    fn size(&self) -> usize {
        size_of_val(self) + self.distinct.as_ref().map_or(0, BTreeSet::len) * size_of::<i64>()
    }

    /// The sum, or each hash where only distinct ones count.
    fn state(&mut self) -> Result<Vec<ScalarValue>> {
        let hashes = match &self.distinct {
            Some(seen) => seen.iter().flat_map(|h| h.to_le_bytes()).collect(),
            None => self.sum.to_le_bytes().to_vec(),
        };
        Ok(vec![ScalarValue::Binary(Some(hashes))])
    }

    fn merge_batch(&mut self, states: &[ArrayRef]) -> Result<()> {
        let Some(states) = states.first() else {
            return Ok(());
        };
        for state in states.as_binary::<i32>().iter().flatten() {
            let (hashes, _) = state.as_chunks::<8>();
            for hash in hashes {
                self.add(i64::from_le_bytes(*hash));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use snowmock_core::{Timestamp, Value};
    use snowmock_storage::PartitionStore;

    fn one(sql: &str) -> Value {
        let engine = crate::Engine::new(PartitionStore::in_memory());
        let at = Timestamp::from_micros(0);
        let result = engine.query(sql, vec![], at);
        result.unwrap_or_else(|e| panic!("{sql}: {e}")).rows[0][0].clone()
    }

    fn hash(of: &str) -> i128 {
        match one(&format!("select hash({of})")) {
            Value::Number { unscaled, scale: 0 } => unscaled,
            other => panic!("{of}: {other:?}"),
        }
    }

    /// Recorded on Snowflake 2026-12-28.
    #[test]
    fn what_snowflake_hashes_alike_is_alike() {
        for (a, b) in [
            ("10", "10.0"),
            ("10", "cast(10 as double)"),
            ("cast(0.1 as double)", "0.1"),
            ("cast('-0.0' as double)", "0"),
            ("1e20", "100000000000000000000"),
            ("true", "1"),
            ("date '1970-01-02'", "1"),
            ("parse_json('10')", "10"),
            ("parse_json('\"a\"')", "'a'"),
            ("x'61'", "'a'"),
            ("parse_json('[1.0]')", "parse_json('[1]')"),
            ("array_construct(1, 2)", "parse_json('[1,2]')"),
            (
                "parse_json('{\"a\":1,\"b\":2}')",
                "parse_json('{\"b\":2,\"a\":1}')",
            ),
            ("null", "cast(null as varchar)"),
        ] {
            assert_eq!(hash(a), hash(b), "{a} and {b}");
        }
        for (a, b) in [
            ("10", "'10'"),
            ("'a'", "'a '"),
            ("1, 2", "2, 1"),
            ("1, null", "1"),
            ("null, 1", "1, null"),
            ("'ab', 'c'", "'a', 'bc'"),
            ("parse_json('null')", "null"),
            ("parse_json('true')", "true"),
            ("parse_json('[true]')", "parse_json('[1]')"),
            ("array_construct(1)", "1"),
            ("array_construct()", "object_construct()"),
            ("''", "null"),
            ("0", "''"),
        ] {
            assert_ne!(hash(a), hash(b), "{a} and {b}");
        }
    }

    /// These values are stored by users: a change breaks their comparisons.
    #[test]
    fn the_values_never_change() {
        let got: Vec<i128> = [
            "null",
            "1",
            "-1.5",
            "cast(0.1 as double)",
            "cast('NaN' as double)",
            "'a'",
            "x'00ff'",
            "date '2026-01-01'",
            "cast('12:34:56.5' as time)",
            "parse_json('null')",
            "parse_json('{\"a\":[true,\"b\",1e0]}')",
            "1, 'a'",
        ]
        .iter()
        .map(|of| hash(of))
        .collect();
        assert_eq!(got, PINNED);
    }

    const PINNED: [i128; 12] = [
        -972_039_461_495_014_393,
        -5_806_783_875_256_254_102,
        -7_623_812_081_753_900_936,
        -160_667_480_878_373_804,
        6_521_534_360_072_843_341,
        5_409_279_038_185_966_168,
        -3_583_255_578_610_914_603,
        7_000_667_695_037_565_537,
        -6_687_032_826_921_265_445,
        2_849_553_646_783_283_186,
        1_285_091_318_688_330_663,
        -3_022_244_130_894_091_989,
    ];

    /// Recorded on Snowflake 2026-12-28.
    #[test]
    fn the_rows_are_added_up_in_any_order() {
        let of = |rows: &str| one(&format!("select hash_agg(v) from (values {rows}) t(v)"));
        assert_eq!(of("(1), (2)"), of("(2), (1)"));
        assert_ne!(of("(1), (1)"), of("(1)"));
        assert_ne!(of("(1), (1), (1)"), of("(1)"));
        assert_ne!(of("(1), (null)"), of("(1)"));
        assert_ne!(of("(1)"), one("select hash(1)"));
        let zero = Value::Number {
            unscaled: 0,
            scale: 0,
        };
        assert_eq!(one("select hash_agg(1) where false"), zero);
        assert_ne!(one("select hash_agg(null)"), zero);
        assert_eq!(
            one("select hash_agg(distinct v) from (values (1), (1)) t(v)"),
            of("(1)")
        );
    }

    /// Recorded on Snowflake 2026-12-28.
    #[test]
    fn distinct_counts_what_hashes_alike_once() {
        // A double and a fixed number, which the engine would group apart.
        let values = "(select parse_json('1e0') v union all select parse_json('1'))";
        let alone = one(&format!("select hash_agg(distinct v) from {values}"));
        let beside = format!("select hash_agg(distinct v), count(*) from {values}");
        let both = one(&format!("select hash_agg(v) from {values}"));
        assert_eq!(alone, one(&beside));
        assert_ne!(alone, both);
    }

    #[test]
    fn a_star_is_the_columns() {
        let from = "from (select column1 a, column2 b from values (1, 'x')) t";
        let same = Value::Boolean(true);
        for of in [
            "hash(*) = hash(a, b)",
            "hash(t.*, 3) = hash(a, b, 3)",
            "hash_agg(*) = hash_agg(a, b)",
        ] {
            assert_eq!(one(&format!("select {of} {from}")), same, "{of}");
        }
    }
}
