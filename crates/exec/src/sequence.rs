//! `<sequence>.NEXTVAL`, as an engine function.
//!
//! The query rewrite (`snowmock_sql`, `sequence.rs`) turns each reference to a
//! sequence into `snowmock_nextval('<db>', '<schema>', '<name>')`, and the
//! service writes the same call with a table's name, a column's and more, where a row
//! needs the value of an `AUTOINCREMENT` / `IDENTITY` column. A sequence's
//! state is metadata, which the engine doesn't have, so the function asks a
//! [`Sequences`] that the service gave the engine: for every batch of rows it
//! takes as many values as the batch has rows, in one step.
//!
//! What follows from that, and what Snowflake promises:
//! - Every row gets a value of its own, and so does every occurrence of the
//!   reference: each is a call of its own, and a block of values is handed
//!   out once. Snowflake promises that much.
//! - The function is volatile, so the engine neither folds it to a constant
//!   nor merges two calls into one.
//! - Rows that a later step of the plan drops have used their values. The
//!   order in which rows get values, and whether one statement's values are
//!   contiguous, depend on the plan. Snowflake promises neither.

use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use arrow::array::Decimal128Array;
use arrow::datatypes::DataType;
use datafusion::common::internal_err;
use datafusion::error::{DataFusionError, Result};
use datafusion::execution::context::SessionContext;
use datafusion::logical_expr::{
    ColumnarValue, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, TypeSignature,
    Volatility,
};
use snowmock_core::{SfError, SfResult};
use snowmock_sql::NEXTVAL_FUNCTION;

/// The digits of a 64-bit integer, the range of a sequence's values.
const PRECISION: u8 = 19;

/// Where sequences hand out their values.
pub trait Sequences: Send + Sync + std::fmt::Debug {
    /// Takes `count` values: the first one and the step to the next. `name`
    /// is a sequence (database, schema, name) or an `AUTOINCREMENT` /
    /// `IDENTITY` column: the table's three parts, the column and the table's
    /// creation time in microseconds. A sixth part says whose temporary table
    /// it is.
    ///
    /// # Errors
    /// When the sequence or column doesn't exist (any more) or has run out
    /// of values.
    fn take(&self, name: &[String], count: u64) -> SfResult<Handed>;

    /// Puts back what `taken` took, unless others took from the same name
    /// since. A source that can't keeps the values taken.
    ///
    /// # Errors
    /// When the sequence or column can't be written.
    fn give_back(&self, _taken: &Taken) -> SfResult<()> {
        Ok(())
    }
}

/// The values that one [`Sequences::take`] handed out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Handed {
    /// The first value.
    pub first: i64,
    /// The step to the next.
    pub increment: i64,
    /// The stored next value and end of the set-aside block before, which only
    /// the service reads, to give the values back.
    pub before: (Option<i64>, Option<i64>),
    /// The source's number for this take, and for the one from the same name
    /// before it.
    pub turns: (u64, Option<u64>),
}

/// One [`Sequences::take`] of a statement.
#[derive(Debug, Clone)]
pub struct Taken {
    /// The name that was taken from.
    pub name: Vec<String>,
    /// How many values.
    pub count: u64,
    /// What was handed out.
    pub handed: Handed,
}

/// The values that a statement takes, in the order in which it takes them, for
/// one that gives them back when it fails.
#[derive(Debug, Clone, Default)]
pub struct Numbers {
    taken: Arc<Mutex<Vec<Taken>>>,
    kept: Arc<AtomicBool>,
}

impl Numbers {
    /// Says that rows with the values are written: they stay taken, whatever
    /// the statement does next.
    pub fn keep(&self) {
        self.kept.store(true, Ordering::SeqCst);
    }

    /// What can be given back, the newest take first: nothing once rows are
    /// written.
    fn to_give_back(&self) -> Vec<Taken> {
        if self.kept.load(Ordering::SeqCst) {
            return Vec::new();
        }
        let taken = self.taken.lock().unwrap_or_else(PoisonError::into_inner);
        taken.iter().rev().cloned().collect()
    }
}

impl crate::Engine {
    /// Gives back what a statement that failed took into `numbers`.
    ///
    /// # Errors
    /// The first error of the source, after all takes were tried.
    pub fn give_back(&self, numbers: &Numbers) -> SfResult<()> {
        let Some(source) = self.sequences() else {
            return Ok(());
        };
        let mut failed = Ok(());
        for taken in numbers.to_give_back() {
            failed = failed.and(source.give_back(&taken));
        }
        failed
    }
}

impl PartialEq for Numbers {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.taken, &other.taken)
    }
}

impl Eq for Numbers {}

/// Registers the function in a statement's session, if the engine has a
/// `source`. This comes after the session is built, and so after the wrappers
/// that make a function's result NULL when an argument is: this result
/// doesn't follow from its arguments.
pub(crate) fn register(
    ctx: &SessionContext,
    source: Option<Arc<dyn Sequences>>,
    numbers: Option<Numbers>,
) {
    crate::per_row::register(ctx);
    if let Some(source) = source {
        ctx.register_udf(ScalarUDF::from(NextVal {
            source,
            numbers,
            signature: Signature::one_of(
                vec![
                    TypeSignature::Any(3),
                    TypeSignature::Any(4),
                    TypeSignature::Any(5),
                    TypeSignature::Any(6),
                ],
                Volatility::Volatile,
            ),
        }));
    }
}

#[derive(Debug)]
struct NextVal {
    source: Arc<dyn Sequences>,
    numbers: Option<Numbers>,
    signature: Signature,
}

impl PartialEq for NextVal {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.source, &other.source)
    }
}

impl Eq for NextVal {}

impl Hash for NextVal {
    fn hash<H: Hasher>(&self, state: &mut H) {
        NEXTVAL_FUNCTION.hash(state);
    }
}

impl ScalarUDFImpl for NextVal {
    fn name(&self) -> &'static str {
        NEXTVAL_FUNCTION
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        Ok(DataType::Decimal128(PRECISION, 0))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let mut name = Vec::with_capacity(6);
        for arg in &args.args {
            let ColumnarValue::Scalar(part) = arg else {
                return internal_err!("{NEXTVAL_FUNCTION} takes constant names");
            };
            let Some(Some(part)) = part.try_as_str() else {
                return internal_err!("{NEXTVAL_FUNCTION} takes names, not {part}");
            };
            name.push(part.to_string());
        }
        let rows = u64::try_from(args.number_rows).unwrap_or(u64::MAX);
        // Held over the take, so that the list has the takes in their order.
        let mut log = self
            .numbers
            .as_ref()
            .map(|n| n.taken.lock().unwrap_or_else(PoisonError::into_inner));
        let handed = self
            .source
            .take(&name, rows)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let (first, step) = (handed.first, handed.increment);
        if let Some(log) = &mut log {
            log.push(Taken {
                name,
                count: rows,
                handed,
            });
        }
        let values = (0..args.number_rows).map(|row| {
            let row = i128::try_from(row).unwrap_or(i128::MAX);
            i128::from(first) + row * i128::from(step)
        });
        let values = Decimal128Array::from_iter_values(values)
            .with_precision_and_scale(PRECISION, 0)
            .map_err(|e| {
                DataFusionError::External(Box::new(SfError::internal(format!(
                    "{NEXTVAL_FUNCTION}: {e}"
                ))))
            })?;
        Ok(ColumnarValue::Array(Arc::new(values)))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::Mutex;

    use snowmock_core::{SfError, SfResult, SfType, Timestamp, Value};
    use snowmock_storage::PartitionStore;

    use super::Sequences;
    use crate::Engine;

    /// One sequence, `D.S.SEQ`, that starts at 10 and steps by 5.
    #[derive(Debug, Default)]
    struct OneSequence(Mutex<i64>);

    use super::Handed;

    impl Sequences for OneSequence {
        fn take(&self, name: &[String], count: u64) -> SfResult<Handed> {
            if name[2] != "SEQ" {
                return Err(SfError::new("002003", "02000", "no such sequence"));
            }
            let mut taken = self.0.lock().unwrap();
            let first = 10 + *taken * 5;
            *taken += i64::try_from(count).unwrap();
            Ok(Handed {
                first,
                increment: 5,
                before: (None, None),
                turns: (0, None),
            })
        }
    }

    fn numbers(rows: &[Vec<Value>]) -> Vec<Vec<i128>> {
        rows.iter()
            .map(|row| {
                row.iter()
                    .map(|v| match v {
                        Value::Number { unscaled, scale: 0 } => *unscaled,
                        other => panic!("{other:?}"),
                    })
                    .collect()
            })
            .collect()
    }

    #[test]
    fn every_row_and_every_call_gets_its_own_value() {
        let source = std::sync::Arc::new(OneSequence::default());
        let engine = Engine::new(PartitionStore::in_memory()).with_sequences(source.clone());
        let now = Timestamp::from_micros(0);
        let call = "snowmock_nextval('D', 'S', 'SEQ')";

        let one = engine
            .query(&format!("SELECT {call} AS \"A\""), Vec::new(), now)
            .unwrap();
        assert_eq!(numbers(&one.rows), [[10]]);
        assert_eq!(
            one.columns[0].ty,
            SfType::Number {
                precision: 19,
                scale: 0
            }
        );

        let sql = format!(
            "SELECT {call} AS \"A\", {call} AS \"B\" FROM (VALUES (1), (2), (3)) AS \"V\"(\"X\")"
        );
        let rows = numbers(&engine.query(&sql, Vec::new(), now).unwrap().rows);
        let mut all: Vec<i128> = rows.iter().flatten().copied().collect();
        all.sort_unstable();
        assert_eq!(all, [15, 20, 25, 30, 35, 40]);
        assert!(rows.iter().all(|row| row[0] != row[1]));

        // Describing plans the call and takes nothing.
        let described = engine
            .describe(&format!("SELECT {call}"), Vec::new(), now)
            .unwrap();
        assert_eq!(described.len(), 1);
        assert_eq!(*source.0.lock().unwrap(), 7);

        let missing = engine
            .query(
                "SELECT snowmock_nextval('D', 'S', 'OTHER')",
                Vec::new(),
                now,
            )
            .unwrap_err();
        assert_eq!(missing.code, "002003");
    }

    #[test]
    fn an_engine_without_sequences_has_no_such_function() {
        let engine = Engine::new(PartitionStore::in_memory());
        let now = Timestamp::from_micros(0);
        assert!(
            engine
                .query("SELECT snowmock_nextval('D', 'S', 'SEQ')", Vec::new(), now)
                .is_err()
        );
    }
}
