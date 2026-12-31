//! `UUIDV7()`: a `UUID` of version 7 ([RFC 9562](https://www.rfc-editor.org/rfc/rfc9562),
//! section 5.7), a new one for each call and row.
//!
//! The first 48 bits are the milliseconds since 1970 of the statement's start, from the
//! service's clock: on Snowflake, too, all rows of a statement have one time (recorded
//! 2026-12-31). Behind the version and the variant the next 26 bits count, so that the values
//! of a millisecond are in the order they are made in, also with a clock that stands still
//! (section 6.2, method 1). The count starts at a random number whose first bit is 0, which
//! leaves 2^25 values at least; when it is full, the time goes on by a millisecond. The last
//! 48 bits are random.
//!
//! Each written call in an aggregate, a window function or a scalar subquery has its own
//! values there (recorded 2026-12-31), so [`apart`] and [`subqueries_apart`] number them: the
//! engine computes two equal ones once.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use arrow::array::FixedSizeBinaryBuilder;
use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::internal_err;
use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::{
    ColumnarValue, Expr, LogicalPlan, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF,
    ScalarUDFImpl, Signature, Volatility,
};
use snowmock_core::Timestamp;
use uuid::Uuid;

use crate::ltz::map_named;
use crate::{args, uuid_type};

pub(crate) const NAME: &str = "uuidv7";

const COUNT_BITS: u32 = 26;

/// The time and the count of the value that was made last.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Last {
    /// The statement's time, which `millis` can be ahead of.
    asked: u64,
    millis: u64,
    count: u32,
}

impl Last {
    /// The one after `last` at `now`, with `random` for the start of a count.
    fn next(last: Option<Self>, now: u64, random: u32) -> Self {
        let start = random >> (u32::BITS - COUNT_BITS + 1);
        match last {
            Some(last) if last.asked == now => {
                if last.count + 1 < 1 << COUNT_BITS {
                    let count = last.count + 1;
                    return Self { count, ..last };
                }
                Self {
                    asked: now,
                    millis: last.millis + 1,
                    count: start,
                }
            }
            _ => Self {
                asked: now,
                millis: now,
                count: start,
            },
        }
    }

    /// The value, whose last bytes are those of `random`.
    fn bytes(self, random: [u8; 16]) -> [u8; 16] {
        let mut bytes = random;
        bytes[..6].copy_from_slice(&self.millis.to_be_bytes()[2..]);
        // 12 bits of the count behind the version, 14 behind the variant.
        let marked = 0x7000_8000 | (self.count >> 14) << 16 | (self.count & 0x3FFF);
        bytes[6..10].copy_from_slice(&marked.to_be_bytes());
        bytes
    }
}

/// The value that any statement made last.
static LAST: Mutex<Option<Last>> = Mutex::new(None);

/// Appends `rows` values at `now`. They come after those of `own`, the statement's last one,
/// whatever other statements make meanwhile, and after those of `all` if it has the same time.
fn append(
    values: &mut FixedSizeBinaryBuilder,
    rows: usize,
    now: u64,
    own: &mut Option<Last>,
    all: &mut Option<Last>,
) -> Result<()> {
    let mut last = (*own).max(all.filter(|all| all.asked == now));
    for _ in 0..rows {
        let random = Uuid::new_v4().into_bytes();
        let start = u32::from_be_bytes([random[0], random[1], random[2], random[3]]);
        let next = Last::next(last, now, start);
        last = Some(next);
        values.append_value(next.bytes(random))?;
    }
    if rows > 0 {
        (*own, *all) = (last, last);
    }
    Ok(())
}

/// The milliseconds of a version 7 value; `None` for another one.
pub(crate) fn millis(bytes: [u8; 16]) -> Option<i64> {
    let is_7 = bytes[6] >> 4 == 7 && bytes[8] >> 6 == 2;
    let mut time = [0; 8];
    time[2..].copy_from_slice(&bytes[..6]);
    is_7.then(|| i64::from_be_bytes(time))
}

/// The function for a statement that started at `start`.
pub(crate) fn function(start: Timestamp) -> ScalarUDF {
    let millis = u64::try_from(start.as_micros().div_euclid(1000)).unwrap_or(0);
    ScalarUDF::from(UuidV7 {
        name: NAME.into(),
        call: 0,
        millis,
        last: Arc::default(),
        signature: Signature::user_defined(Volatility::Volatile),
    })
}

/// Whether `function` is this one.
pub(crate) fn is_one(function: &ScalarUDF) -> bool {
    function.inner().downcast_ref::<UuidV7>().is_some()
}

#[derive(Debug, Clone)]
struct UuidV7 {
    name: String,
    /// The number of the written call, 0 for one that needs none.
    call: u64,
    millis: u64,
    /// The value that the statement made last.
    last: Arc<Mutex<Option<Last>>>,
    signature: Signature,
}

impl PartialEq for UuidV7 {
    fn eq(&self, other: &Self) -> bool {
        (&self.name, self.call, self.millis) == (&other.name, other.call, other.millis)
    }
}

impl Eq for UuidV7 {}

impl Hash for UuidV7 {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (&self.name, self.call, self.millis).hash(state);
    }
}

fn new_call() -> u64 {
    static CALLS: AtomicU64 = AtomicU64::new(1);
    CALLS.fetch_add(1, Ordering::Relaxed)
}

/// `expr` with the calls that `change` gives for its own.
fn with_calls(expr: Expr, change: &mut dyn FnMut(&UuidV7) -> UuidV7) -> Result<Transformed<Expr>> {
    expr.transform_up(|mut e| {
        if let Expr::ScalarFunction(f) = &mut e
            && let Some(one) = f.func.inner().downcast_ref::<UuidV7>()
        {
            f.func = Arc::new(ScalarUDF::from(change(one)));
            return Ok(Transformed::yes(e));
        }
        Ok(Transformed::no(e))
    })
}

/// Makes the calls in `exprs`, the arguments of an aggregate or a window function, others than
/// those of any other one. They have names of their own too: the engine takes two columns of
/// one name for one.
pub(crate) fn apart(exprs: &mut [Expr]) -> Result<()> {
    for expr in exprs {
        *expr = with_calls(std::mem::take(expr), &mut |one| {
            let call = new_call();
            UuidV7 {
                name: format!("{NAME}_{call}"),
                call,
                ..one.clone()
            }
        })?
        .data;
    }
    Ok(())
}

/// `plan` with the calls in each scalar subquery others than those of any other one. A name
/// stays, as the subquery can read the column by it.
pub(crate) fn subqueries_apart(plan: LogicalPlan) -> Result<LogicalPlan> {
    let plan = plan.transform_up_with_subqueries(|node| {
        map_named(node, |expr| {
            expr.transform_up(|mut e| {
                let Expr::ScalarSubquery(sub) = &mut e else {
                    return Ok(Transformed::no(e));
                };
                // Two that were equal in it still are.
                let mut calls = HashMap::new();
                let inner = Arc::unwrap_or_clone(Arc::clone(&sub.subquery));
                let inner = inner.transform_up_with_subqueries(|node| {
                    map_named(node, |e| {
                        with_calls(e, &mut |one| UuidV7 {
                            call: *calls.entry(one.call).or_insert_with(new_call),
                            ..one.clone()
                        })
                    })
                })?;
                sub.subquery = Arc::new(inner.data);
                Ok(Transformed::new_transformed(e, inner.transformed))
            })
        })
    })?;
    Ok(plan.data)
}

impl ScalarUDFImpl for UuidV7 {
    fn name(&self) -> &str {
        &self.name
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
        if !args.arg_fields.is_empty() {
            let error = args::arity("UUIDV7", 0, args.arg_fields.len());
            return Err(DataFusionError::External(Box::new(error)));
        }
        Ok(Arc::new(Field::new(
            self.name(),
            uuid_type::struct_type(),
            false,
        )))
    }

    fn invoke_with_args(&self, call: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let mut values = FixedSizeBinaryBuilder::with_capacity(call.number_rows, 16);
        let mut own = self.last.lock().unwrap_or_else(PoisonError::into_inner);
        let mut all = LAST.lock().unwrap_or_else(PoisonError::into_inner);
        append(
            &mut values,
            call.number_rows,
            self.millis,
            &mut own,
            &mut all,
        )?;
        Ok(ColumnarValue::Array(uuid_type::column(values.finish())?))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn values_of_one_time_are_in_order() {
        let mut last = Last::next(None, 1_722_076_527_390, u32::MAX);
        assert_eq!(last.count, (1 << (COUNT_BITS - 1)) - 1);
        let mut before = last.bytes([0xFF; 16]);
        for i in 0..100_000_u32 {
            last = Last::next(Some(last), 1_722_076_527_390, i);
            // The random part doesn't decide.
            let value = last.bytes([0; 16]);
            assert!(value > before);
            assert_eq!(millis(value), Some(1_722_076_527_390));
            before = value;
        }
    }

    #[test]
    fn a_statement_is_in_order_beside_others() {
        let mut values = FixedSizeBinaryBuilder::new(16);
        let (mut a, mut b, mut all) = (None, None, None);
        for _ in 0..50 {
            append(&mut values, 2, 5, &mut a, &mut all).unwrap();
            append(&mut values, 2, 6, &mut b, &mut all).unwrap();
        }
        let values = values.finish();
        for own in [[0, 1], [2, 3]] {
            let rows: Vec<&[u8]> = (own[0]..200).step_by(4).map(|i| values.value(i)).collect();
            assert!(rows.is_sorted_by(|x, y| x < y));
            let after = (own[1]..200).step_by(4).map(|i| values.value(i));
            assert!(rows.iter().zip(after).all(|(x, y)| *x < y));
        }
    }

    #[test]
    fn a_full_count_goes_on_with_the_time() {
        let full = Last {
            asked: 5,
            millis: 5,
            count: (1 << COUNT_BITS) - 1,
        };
        assert_eq!(full.bytes([0; 16])[6..10], [0x7F, 0xFF, 0xBF, 0xFF]);
        let next = Last::next(Some(full), 5, 0);
        assert_eq!((next.millis, next.count), (6, 0));
        assert!(next.bytes([0; 16]) > full.bytes([0xFF; 16]));
        assert_eq!(Last::next(Some(next), 5, 9).millis, 6);
        // A clock that is set back is followed.
        assert_eq!(Last::next(Some(next), 3, 0).millis, 3);
    }

    #[test]
    fn only_version_7_has_a_time() {
        let of = |text: &str| millis(Uuid::try_parse(text).unwrap().into_bytes());
        // Recorded 2026-12-30 and 2026-12-31.
        assert_eq!(
            of("0190f3c2-7b1e-7a3c-8f2d-1a2b3c4d5e6f"),
            Some(1_722_076_527_390)
        );
        assert_eq!(of("00000000-0000-7000-8000-000000000000"), Some(0));
        assert_eq!(
            of("ffffffff-ffff-7fff-bfff-ffffffffffff"),
            Some(281_474_976_710_655)
        );
        assert_eq!(of("0190f3c2-7b1e-1a3c-8f2d-1a2b3c4d5e6f"), None);
        assert_eq!(of("0190f3c2-7b1e-7a3c-0f2d-1a2b3c4d5e6f"), None);
        assert_eq!(of("0190f3c2-7b1e-7a3c-cf2d-1a2b3c4d5e6f"), None);
    }
}
