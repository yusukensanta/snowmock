//! `RANDOM`: a signed 64-bit integer as a `NUMBER(19,0)`, where the engine's is a fraction of 1.
//!
//! With a seed the values are the same each time the statement runs, and two
//! calls with one seed agree on every row, unless one is in a branch that not every
//! row takes: a call counts the rows that reach it (recorded on Snowflake, #384). Each
//! reading of a CTE counts apart ([`count_apart`]). A value depends on the seed and on that
//! count, so a statement with a seeded call runs in one thread ([`is_seeded`]). The numbers
//! aren't Snowflake's.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hash, Hasher};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use arrow::array::Decimal128Array;
use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{DFSchema, ScalarValue};
use datafusion::error::Result;
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawScalarExpr};
use datafusion::logical_expr::{
    ColumnarValue, Expr, LogicalPlan, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF,
    ScalarUDFImpl, Signature, Volatility,
};
use snowmock_core::SfError;

use crate::int_args::{constant_integer, constant_value, sf};
use crate::ltz::map_named;
use crate::value_windows::{not_constant, written};

const NAME: &str = "random";
/// What the names of the calls with a seed start with. Each has a number of its own: the
/// engine takes two columns of one name for one.
const SEEDED: &str = "snowmock_seeded_random_";

const TYPE: DataType = DataType::Decimal128(19, 0);

pub(crate) fn function() -> ScalarUDF {
    ScalarUDF::from(Random::new(None))
}

#[derive(Debug)]
struct Random {
    name: String,
    seed: Option<i64>,
    /// The number of the written call, 0 for one that needs none.
    call: u64,
    /// The number in the call's column name, which tells two aggregates apart.
    label: Option<u64>,
    /// How many rows this call has given a value, if it has a seed.
    rows: Arc<AtomicU64>,
    signature: Signature,
}

impl Random {
    fn new(seed: Option<i64>) -> Self {
        static CALLS: AtomicU64 = AtomicU64::new(0);
        let name = match seed {
            Some(_) => format!("{SEEDED}{}", CALLS.fetch_add(1, Ordering::Relaxed)),
            None => NAME.to_string(),
        };
        Self {
            name,
            seed,
            call: 0,
            label: None,
            rows: Arc::default(),
            signature: Signature::nullary(Volatility::Volatile),
        }
    }
}

/// Two calls differ even with one seed, as each counts its own rows.
impl PartialEq for Random {
    fn eq(&self, other: &Self) -> bool {
        (self.seed, self.call) == (other.seed, other.call) && Arc::ptr_eq(&self.rows, &other.rows)
    }
}

impl Eq for Random {}

impl Hash for Random {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (self.seed, self.call).hash(state);
    }
}

/// The number of the written call, if `function` is this one without a seed. Those with one
/// have names of their own.
pub(crate) fn call_of(function: &ScalarUDF) -> Option<u64> {
    let one = function.inner().downcast_ref::<Random>()?;
    one.seed.is_none().then_some(one.call)
}

/// `function` as call number `call`, if it is this one without a seed.
pub(crate) fn numbered(function: &ScalarUDF, call: u64, named: bool) -> Option<ScalarUDF> {
    let one = function.inner().downcast_ref::<Random>()?;
    one.seed.is_none().then(|| {
        ScalarUDF::from(Random {
            call,
            label: named.then_some(call),
            ..Random::new(None)
        })
    })
}

/// The finalizer of `SplitMix64`, which spreads consecutive numbers.
fn mix(n: u64) -> u64 {
    let n = (n ^ (n >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    let n = (n ^ (n >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    n ^ (n >> 31)
}

/// The value of row `at` for a `start`.
fn value(start: u64, at: u64) -> i64 {
    const STEP: u64 = 0x9e37_79b9_7f4a_7c15;
    mix(start.wrapping_add(at.wrapping_add(1).wrapping_mul(STEP))).cast_signed()
}

impl ScalarUDFImpl for Random {
    fn name(&self) -> &str {
        &self.name
    }

    fn schema_name(&self, _: &[Expr]) -> Result<String> {
        Ok(match self.label {
            Some(label) => format!("{NAME}_{label}()"),
            None => format!("{}()", self.name),
        })
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        Ok(TYPE)
    }

    fn return_field_from_args(&self, _: ReturnFieldArgs) -> Result<FieldRef> {
        Ok(Arc::new(Field::new(self.name(), TYPE, false)))
    }

    fn invoke_with_args(&self, call: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let rows = call.number_rows as u64;
        let (start, first) = match self.seed {
            Some(seed) => {
                let first = self.rows.fetch_add(rows, Ordering::Relaxed);
                (mix(seed.cast_unsigned()), first)
            }
            // The keys of a hash map are random.
            None => (RandomState::new().build_hasher().finish(), 0),
        };
        let values = (first..first + rows).map(|at| i128::from(value(start, at)));
        let values = Decimal128Array::from_iter_values(values);
        Ok(ColumnarValue::Array(Arc::new(values.with_data_type(TYPE))))
    }
}

/// Reads the seed, which has to be a constant.
#[derive(Debug)]
pub(crate) struct Planner;

impl ExprPlanner for Planner {
    fn plan_scalar(
        &self,
        expr: RawScalarExpr,
        _: &DFSchema,
    ) -> Result<PlannerResult<RawScalarExpr>> {
        let (NAME, [seed]) = (expr.func.name(), expr.args.as_slice()) else {
            return Ok(PlannerResult::Original(expr));
        };
        if constant_value(seed).is_some_and(|seed| seed.is_null()) {
            return Err(sf(SfError::new(
                "100050",
                "22023",
                "Invalid parameter value: NULL. Reason: seed must not be NULL",
            )));
        }
        let Some(ScalarValue::Int64(Some(seed))) = constant_integer(seed)? else {
            return Err(sf(not_constant("RANDOM", 1, &written(seed))));
        };
        let random = ScalarUDF::from(Random::new(Some(seed)));
        Ok(PlannerResult::Planned(random.call(vec![])))
    }
}

/// `plan`, which is optimized, with a count of rows of its own for each call with a seed. A CTE
/// that is read twice has given its calls to both copies, whose values are the same on
/// Snowflake (recorded, #384).
pub(crate) fn count_apart(plan: LogicalPlan) -> Result<LogicalPlan> {
    if !is_seeded(&plan)? {
        return Ok(plan);
    }
    let plan = plan.transform_up_with_subqueries(|node| {
        map_named(node, |e| {
            e.transform_up(|e| {
                let Expr::ScalarFunction(f) = &e else {
                    return Ok(Transformed::no(e));
                };
                let Some(random) = f.func.inner().downcast_ref::<Random>() else {
                    return Ok(Transformed::no(e));
                };
                let random = ScalarUDF::from(Random {
                    name: random.name.clone(),
                    rows: Arc::default(),
                    ..Random::new(random.seed)
                });
                Ok(Transformed::yes(random.call(vec![])))
            })
        })
    })?;
    Ok(plan.data)
}

/// Whether `plan` has a call with a seed.
pub(crate) fn is_seeded(plan: &LogicalPlan) -> Result<bool> {
    let mut found = false;
    plan.apply_with_subqueries(|node| {
        node.apply_expressions(|expr| {
            found |= expr.exists(|e| {
                Ok(matches!(e, Expr::ScalarFunction(f) if f.func.name().starts_with(SEEDED)))
            })?;
            Ok(TreeNodeRecursion::Continue)
        })?;
        Ok(if found {
            TreeNodeRecursion::Stop
        } else {
            TreeNodeRecursion::Continue
        })
    })?;
    Ok(found)
}
