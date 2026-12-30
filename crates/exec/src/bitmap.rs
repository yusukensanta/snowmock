//! `BITMAP_CONSTRUCT_AGG`, `BITMAP_OR_AGG`, `BITMAP_AND_AGG` and `BITMAP_COUNT`
//! (#1204). The other bitmap functions are in `bitmap_ops.rs`.
//!
//! A bitmap is a `BINARY` of positions 0 to 32767. Its layout, recorded on
//! Snowflake 2026-12-28, depends on how many positions are set:
//!
//! - up to 4: 10 bytes, the count in two bytes (high first), then the
//!   positions, each in two bytes (low first), then zeros;
//! - up to 480: `08 00`, eight zeros, then the positions in ascending order;
//! - more: `10 00`, eight zeros, then a bit for each position, the first the
//!   highest of its byte (4106 bytes).

use std::collections::BTreeSet;
use std::sync::Arc;

use arrow::array::{ArrayRef, AsArray, Decimal128Array};
use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::{ScalarValue, plan_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::function::{AccumulatorArgs, StateFieldsArgs};
use datafusion::logical_expr::{
    Accumulator, AggregateUDF, AggregateUDFImpl, ColumnarValue, ReturnFieldArgs,
    ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, Volatility,
};
use snowmock_core::SfError;

use crate::args;
use crate::bitwise::{is_number, wholes};
use crate::typing::IsBytes as _;
use crate::variant::Kind as Semi;

/// The positions that a bitmap has.
const BITS: u16 = 32_768;
/// The most positions that are listed after the count.
const COUNTED: usize = 4;
/// The most positions that are listed at all.
const LISTED: usize = 480;
/// The bytes before the positions of a longer list and before the bits.
const HEADER: usize = 10;
const LIST: u8 = 0x08;
const DENSE: u8 = 0x10;

pub(crate) fn failed(code: &str, state: &str, message: String) -> DataFusionError {
    DataFusionError::External(Box::new(SfError::new(code, state, message)))
}

/// The bytes of the bitmap of `positions`.
pub(crate) fn written(positions: &BTreeSet<u16>) -> Vec<u8> {
    let listed = positions.iter().flat_map(|p| p.to_le_bytes());
    let mut bytes = vec![0; HEADER];
    match positions.len() {
        0..=COUNTED => {
            #[allow(clippy::cast_possible_truncation)] // At most 4.
            let count = positions.len() as u8;
            bytes[1] = count;
            for (byte, value) in bytes[2..].iter_mut().zip(listed) {
                *byte = value;
            }
        }
        n if n <= LISTED => {
            bytes[0] = LIST;
            bytes.extend(listed);
        }
        _ => {
            bytes[0] = DENSE;
            bytes.resize(HEADER + usize::from(BITS / 8), 0);
            for p in positions {
                bytes[HEADER + usize::from(p / 8)] |= 0x80 >> (p % 8);
            }
        }
    }
    bytes
}

/// The positions of the bitmap `bytes`, or `100355`.
pub(crate) fn read(bytes: &[u8]) -> Result<Vec<u16>> {
    let invalid = || {
        let message = "Invalid bitmap given as argument. Ensure that the bitmap was generated \
                       by BITMAP_CONSTRUCT_AGG or BITMAP_OR_AGG and was not modified \
                       afterwards.";
        failed("100355", "42P19", message.into())
    };
    let (header, rest) = bytes.split_at_checked(HEADER).ok_or_else(invalid)?;
    let pairs = |bytes: &[u8]| -> Vec<u16> {
        let (pairs, _) = bytes.as_chunks::<2>();
        pairs.iter().map(|p| u16::from_le_bytes(*p)).collect()
    };
    let positions = match header[0] {
        // The count and the first positions are in the header.
        0 if rest.is_empty() && usize::from(header[1]) <= COUNTED => {
            let mut positions = pairs(&header[2..]);
            positions.truncate(usize::from(header[1]));
            positions
        }
        LIST if rest.len() % 2 == 0 => pairs(rest),
        DENSE if rest.len() == usize::from(BITS / 8) => (0..BITS)
            .filter(|p| rest[usize::from(p / 8)] & (0x80 >> (p % 8)) != 0)
            .collect(),
        _ => return Err(invalid()),
    };
    if positions.iter().any(|p| *p >= BITS) {
        return Err(invalid());
    }
    Ok(positions)
}

/// The position `value`, which is a whole number.
pub(crate) fn position(value: i128) -> Result<u16> {
    if value >= i128::from(BITS) {
        let message = format!("Numeric value '{value}' is out of range");
        return Err(failed("100039", "22003", message));
    }
    u16::try_from(value).map_err(|_| {
        let message = format!(
            "Invalid bit position {value}. Needs to be greater or equal to 0 and lower than \
             bitmap size."
        );
        failed("100356", "42P19", message)
    })
}

/// The bytes of each row of `array` that isn't NULL.
pub(crate) fn bitmaps(array: &ArrayRef) -> Result<Vec<Option<Vec<u8>>>> {
    let array = arrow::compute::cast(array, &DataType::Binary)?;
    let values = array.as_binary::<i32>().iter();
    Ok(values.map(|v| v.map(<[u8]>::to_vec)).collect())
}

/// Fails for another number of arguments than one.
fn one(name: &str, types: &[DataType]) -> Result<DataType> {
    match types {
        [ty] => Ok(ty.clone()),
        _ => Err(crate::int_args::sf(args::arity(name, 1, types.len()))),
    }
}

fn wrong_type(name: &str, ty: &DataType) -> DataFusionError {
    let ty = crate::sf_type_of(ty).map_or_else(|_| ty.to_string(), |t| t.to_string());
    let message = format!(
        "SQL compilation error: error line 0 at position 0\nInvalid argument types for \
         function '{name}': ({ty})"
    );
    failed("001044", "42P13", message)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Gather {
    Positions,
    Bitmaps,
    /// The positions that every bitmap has.
    Common,
}

/// The aggregates, to register.
pub(crate) fn aggregates() -> impl Iterator<Item = AggregateUDF> {
    [Gather::Positions, Gather::Bitmaps, Gather::Common]
        .map(|gather| {
            AggregateUDF::from(Aggregate {
                gather,
                signature: Signature::user_defined(Volatility::Immutable),
            })
        })
        .into_iter()
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Aggregate {
    gather: Gather,
    signature: Signature,
}

impl Aggregate {
    fn upper(&self) -> &'static str {
        match self.gather {
            Gather::Positions => "BITMAP_CONSTRUCT_AGG",
            Gather::Bitmaps => "BITMAP_OR_AGG",
            Gather::Common => "BITMAP_AND_AGG",
        }
    }
}

impl AggregateUDFImpl for Aggregate {
    fn name(&self) -> &str {
        match self.gather {
            Gather::Positions => "bitmap_construct_agg",
            Gather::Bitmaps => "bitmap_or_agg",
            Gather::Common => "bitmap_and_agg",
        }
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn coerce_types(&self, types: &[DataType]) -> Result<Vec<DataType>> {
        Ok(types.to_vec())
    }

    fn return_type(&self, types: &[DataType]) -> Result<DataType> {
        let ty = one(self.upper(), types)?;
        let fits = match self.gather {
            Gather::Positions => is_number(&ty),
            Gather::Bitmaps | Gather::Common => ty.is_bytes() || ty == DataType::Null,
        };
        // This error has the statement planned again, with the `VARIANT` read
        // as a number (`variant::plan_again`).
        if self.gather == Gather::Positions && Semi::of(&ty) == Some(Semi::Variant) {
            return plan_err!("{} reads {ty:?}", self.upper());
        }
        if !fits {
            return Err(wrong_type(self.upper(), &ty));
        }
        Ok(DataType::Binary)
    }

    /// Positions of no rows are an empty bitmap; bitmaps of none are NULL.
    fn is_nullable(&self) -> bool {
        self.gather != Gather::Positions
    }

    fn default_value(&self, _: &DataType) -> Result<ScalarValue> {
        Ok(ScalarValue::Binary(match self.gather {
            Gather::Positions => Some(written(&BTreeSet::new())),
            Gather::Bitmaps | Gather::Common => None,
        }))
    }

    fn state_fields(&self, args: StateFieldsArgs) -> Result<Vec<FieldRef>> {
        let name = format!("{}[bitmap]", args.name);
        Ok(vec![Arc::new(Field::new(name, DataType::Binary, true))])
    }

    fn accumulator(&self, _: AccumulatorArgs) -> Result<Box<dyn Accumulator>> {
        Ok(Box::new(Positions {
            gather: self.gather,
            set: BTreeSet::new(),
            any: false,
        }))
    }
}

#[derive(Debug)]
struct Positions {
    gather: Gather,
    set: BTreeSet<u16>,
    /// Whether a bitmap has been read.
    any: bool,
}

impl Positions {
    fn add(&mut self, array: &ArrayRef) -> Result<()> {
        for bytes in bitmaps(array)?.into_iter().flatten() {
            let positions = read(&bytes)?;
            if self.gather == Gather::Common && self.any {
                let positions: BTreeSet<u16> = positions.into_iter().collect();
                self.set.retain(|p| positions.contains(p));
            } else {
                self.set.extend(positions);
            }
            self.any = true;
        }
        Ok(())
    }
}

impl Accumulator for Positions {
    fn update_batch(&mut self, values: &[ArrayRef]) -> Result<()> {
        let Some(first) = values.first() else {
            return Ok(());
        };
        if self.gather != Gather::Positions {
            return self.add(first);
        }
        for value in wholes(first)?.into_iter().flatten() {
            self.set.insert(position(value)?);
        }
        Ok(())
    }

    fn evaluate(&mut self) -> Result<ScalarValue> {
        // Its own state is read back by `merge_batch`, so no bitmaps is NULL.
        let kept = self.gather == Gather::Positions || self.any;
        Ok(ScalarValue::Binary(kept.then(|| written(&self.set))))
    }

    fn size(&self) -> usize {
        size_of_val(self) + self.set.len() * size_of::<u16>()
    }

    fn state(&mut self) -> Result<Vec<ScalarValue>> {
        Ok(vec![self.evaluate()?])
    }

    fn merge_batch(&mut self, states: &[ArrayRef]) -> Result<()> {
        states.first().map_or(Ok(()), |state| self.add(state))
    }
}

/// `BITMAP_COUNT`, to register.
pub(crate) fn count() -> ScalarUDF {
    ScalarUDF::from(Count {
        signature: Signature::user_defined(Volatility::Immutable),
    })
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Count {
    signature: Signature,
}

impl ScalarUDFImpl for Count {
    fn name(&self) -> &'static str {
        "bitmap_count"
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn coerce_types(&self, types: &[DataType]) -> Result<Vec<DataType>> {
        Ok(types.to_vec())
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        datafusion::common::internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let types: Vec<_> = args
            .arg_fields
            .iter()
            .map(|f| f.data_type().clone())
            .collect();
        let ty = one("BITMAP_COUNT", &types)?;
        if !(ty.is_bytes() || ty == DataType::Null) {
            return Err(wrong_type("BITMAP_COUNT", &ty));
        }
        // The count of NULL is 0.
        let ty = DataType::Decimal128(9, 0);
        Ok(Arc::new(Field::new(self.name(), ty, false)))
    }

    fn invoke_with_args(&self, call: ScalarFunctionArgs) -> Result<ColumnarValue> {
        args::result(&call.args, call.number_rows, |rows| {
            let counts: Vec<i128> = bitmaps(&call.args[0].to_array(rows)?)?
                .into_iter()
                .map(|bytes| match bytes {
                    None => Ok(0),
                    Some(bytes) => {
                        let positions: BTreeSet<_> = read(&bytes)?.into_iter().collect();
                        Ok(i128::try_from(positions.len()).unwrap_or(i128::MAX))
                    }
                })
                .collect::<Result<_>>()?;
            let counts = Decimal128Array::from(counts).with_precision_and_scale(9, 0)?;
            Ok(Arc::new(counts))
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::fmt::Write as _;

    use snowmock_core::{Timestamp, Value};
    use snowmock_storage::PartitionStore;

    use super::*;

    fn query(sql: &str) -> Result<Vec<Vec<Value>>, String> {
        let engine = crate::Engine::new(PartitionStore::in_memory());
        let at = Timestamp::from_micros(0);
        let result = engine.query(sql, vec![], at);
        result.map(|r| r.rows).map_err(|e| e.to_string())
    }

    fn hex(positions: impl IntoIterator<Item = u16>) -> String {
        written(&positions.into_iter().collect())
            .iter()
            .fold(String::new(), |mut hex, byte| {
                let _ = write!(hex, "{byte:02X}");
                hex
            })
    }

    /// Recorded on Snowflake 2026-12-28.
    #[test]
    fn the_layout_follows_the_count() {
        assert_eq!(hex([]), "00000000000000000000");
        assert_eq!(hex([1]), "00010100000000000000");
        assert_eq!(hex([1, 4, 7, 10]), "00040100040007000A00");
        assert_eq!(hex([32767]), "0001FF7F000000000000");
        assert_eq!(
            hex([1, 4, 7, 10, 13]),
            "080000000000000000000100040007000A000D00"
        );
        assert_eq!(written(&(0..480).collect()).len(), 970);
        let dense = written(&(0..481).map(|i| i * 3 + 1).collect());
        assert_eq!(dense.len(), 4106);
        assert_eq!(
            dense[..13],
            [0x10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x49, 0x24, 0x92]
        );
    }

    #[test]
    fn a_bitmap_is_read_back() {
        for count in [0, 1, 4, 5, 480, 481, 32768] {
            let set: BTreeSet<u16> = (0..count).collect();
            let read = read(&written(&set)).unwrap();
            assert_eq!(read, set.into_iter().collect::<Vec<_>>(), "{count}");
        }
    }

    /// Recorded on Snowflake 2026-12-28.
    #[test]
    fn a_variant_is_read_as_a_number() {
        let sql = "select bitmap_count(bitmap_construct_agg(parse_json(v))) \
                   from (values ('3'), ('null'), ('4')) t(v)";
        let two = Value::Number {
            unscaled: 2,
            scale: 0,
        };
        assert_eq!(query(sql), Ok(vec![vec![two]]));
    }

    /// Recorded on Snowflake 2026-12-28.
    #[test]
    fn positions_are_gathered_and_counted() {
        let number = |unscaled| Value::Number { unscaled, scale: 0 };
        let sql = "select bitmap_count(bitmap_construct_agg(v)), bitmap_count(null) \
                   from (values (1.5), (2), (null), (-0.4)) t(v)";
        assert_eq!(query(sql), Ok(vec![vec![number(2), number(0)]]));
        let sql = "select bitmap_count(bitmap_or_agg(b)) from (\
                   select g, bitmap_construct_agg(v) as b \
                   from (values (1, 1), (1, 2), (2, 2), (2, 3)) t(g, v) group by g)";
        assert_eq!(query(sql), Ok(vec![vec![number(3)]]));
        let sql = "select bitmap_count(bitmap_construct_agg(v)), bitmap_or_agg(cast(null as bytea)) \
                   from (values (1)) t(v) where false";
        assert_eq!(query(sql), Ok(vec![vec![number(0), Value::Null]]));
        for (sql, code) in [
            ("select bitmap_construct_agg(32768)", "100039"),
            ("select bitmap_construct_agg(-1)", "100356"),
            ("select bitmap_construct_agg('a')", "100038"),
            ("select bitmap_construct_agg(true)", "001044"),
            ("select bitmap_or_agg(1)", "001044"),
            ("select bitmap_count('0001')", "001044"),
            ("select bitmap_count(x'0001')", "100355"),
            ("select bitmap_or_agg(x'FF')", "100355"),
        ] {
            let error = query(sql).unwrap_err();
            assert!(error.contains(code), "{sql}: {error}");
        }
    }
}
