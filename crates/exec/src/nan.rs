//! One `NaN` (#794).
//!
//! `inf - inf` and `inf * 0` give a `NaN` with the sign bit set, `'NaN'::FLOAT`
//! one without. Snowflake has one `NaN`, larger than every number. The engine
//! groups, orders and joins by the bits, so it saw two, one of them smaller
//! than every number. [`Rule`] gives what float arithmetic computes the one
//! without the sign.
//!
//! The engine's `ASOF` join takes no `FLOAT` as an equality key (#1300). It
//! gets each as the bits of the one value that Snowflake's comparison sees.
//!
//! The engine's `CASE <x> WHEN` also tells `-0.0` from `0.0`, which its other
//! comparisons don't, so the rule makes them one there. It runs after the types
//! are settled: a string beside a `FLOAT` is one by then.

use crate::typing::TypeOf as _;
use std::sync::Arc;

use arrow::array::{Array, ArrayRef, AsArray};
use arrow::datatypes::{DataType, FieldRef, Float32Type, Float64Type, Int64Type};
use datafusion::common::config::ConfigOptions;
use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::common::{DFSchema, ScalarValue, internal_err};
use datafusion::error::Result;
use datafusion::logical_expr::expr::Case;
use datafusion::logical_expr::expr_rewriter::NamePreserver;
use datafusion::logical_expr::utils::merge_schema;
use datafusion::logical_expr::{
    ColumnarValue, Expr, GroupingSet, JoinConstraint, LogicalPlan, Operator, ReturnFieldArgs,
    ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, Volatility, lit,
};
use datafusion::optimizer::AnalyzerRule;

pub(crate) const NAME: &str = "snowmock_one_nan";

/// `case` with `-0.0` as `0.0` in what a `CASE <x> WHEN` compares.
fn one_zero(mut case: Case, schema: &DFSchema) -> Result<Transformed<Expr>> {
    let mut changed = false;
    if let Some(operand) = case.expr.as_deref_mut() {
        let whens = case
            .when_then_expr
            .iter_mut()
            .map(|(when, _)| when.as_mut());
        for expr in std::iter::once(operand).chain(whens) {
            // Adding a zero leaves every other value, `NaN` too.
            let zero = match expr.type_of(schema)? {
                DataType::Float64 => lit(0.0_f64),
                DataType::Float32 => lit(0.0_f32),
                _ => continue,
            };
            let value = std::mem::take(expr);
            *expr = value + zero;
            changed = true;
        }
    }
    let case = Expr::Case(case);
    Ok(if changed {
        Transformed::yes(case)
    } else {
        Transformed::no(case)
    })
}

#[derive(Debug)]
pub(crate) struct Rule {
    one: Arc<ScalarUDF>,
}

impl Rule {
    pub(crate) fn new() -> Self {
        Self {
            one: Arc::new(function()),
        }
    }

    /// `expr` with each computed `FLOAT` in it wrapped.
    fn wrapped(&self, expr: Expr, schema: &DFSchema) -> Result<Transformed<Expr>> {
        expr.transform_up(|e| {
            if let Expr::Case(case) = e {
                return one_zero(case, schema);
            }
            let computes = match &e {
                Expr::BinaryExpr(b) => matches!(
                    b.op,
                    Operator::Plus
                        | Operator::Minus
                        | Operator::Multiply
                        | Operator::Divide
                        | Operator::Modulo
                ),
                Expr::Negative(_) => true,
                Expr::ScalarFunction(f) => f.func.name() == "snowmock_neg",
                _ => false,
            };
            let float = computes
                && e.type_of(schema)
                    .is_ok_and(|t| matches!(t, DataType::Float32 | DataType::Float64));
            Ok(if float {
                Transformed::yes(self.one.call(vec![e]))
            } else {
                Transformed::no(e)
            })
        })
    }

    /// [`Self::wrapped`], under the name that `expr` had.
    fn named(
        &self,
        expr: Expr,
        schema: &DFSchema,
        names: &NamePreserver,
    ) -> Result<Transformed<Expr>> {
        let name = names.save(&expr);
        let expr = self.wrapped(expr, schema)?;
        Ok(expr.update_data(|e| name.restore(e)))
    }

    fn node(&self, plan: LogicalPlan) -> Result<Transformed<LogicalPlan>> {
        let mut schema = merge_schema(&plan.inputs());
        if let LogicalPlan::TableScan(scan) = &plan {
            schema = DFSchema::try_from_qualified_schema(
                scan.table_name.clone(),
                &scan.source.schema(),
            )?;
        }
        let names = NamePreserver::new(&plan);
        let plan = plan.map_expressions(|expr| {
            // A grouping set takes no name of its own: each key in it keeps its.
            let Expr::GroupingSet(set) = expr else {
                return self.named(expr, &schema, &names);
            };
            let mut changed = false;
            let mut keys = |keys: Vec<Expr>| {
                keys.into_iter()
                    .map(|key| {
                        let key = self.named(key, &schema, &names)?;
                        changed |= key.transformed;
                        Ok(key.data)
                    })
                    .collect::<Result<Vec<_>>>()
            };
            let set = match set {
                GroupingSet::Rollup(list) => GroupingSet::Rollup(keys(list)?),
                GroupingSet::Cube(list) => GroupingSet::Cube(keys(list)?),
                GroupingSet::GroupingSets(lists) => {
                    GroupingSet::GroupingSets(lists.into_iter().map(keys).collect::<Result<_>>()?)
                }
            };
            let expr = Expr::GroupingSet(set);
            Ok(if changed {
                Transformed::yes(expr)
            } else {
                Transformed::no(expr)
            })
        })?;
        let plan = asof_keys(plan)?;
        if plan.transformed {
            plan.map_data(LogicalPlan::recompute_schema)
        } else {
            Ok(plan)
        }
    }
}

impl AnalyzerRule for Rule {
    fn name(&self) -> &'static str {
        NAME
    }

    fn analyze(&self, plan: LogicalPlan, _config: &ConfigOptions) -> Result<LogicalPlan> {
        plan.transform_up_with_subqueries(|node| self.node(node))
            .map(|t| t.data)
    }
}

/// `plan` with each `FLOAT` key of an `ASOF` join as its bits.
fn asof_keys(plan: Transformed<LogicalPlan>) -> Result<Transformed<LogicalPlan>> {
    let mut changed = false;
    let plan = plan.transform_data(|plan| {
        let LogicalPlan::AsOfJoin(mut join) = plan else {
            return Ok(Transformed::no(plan));
        };
        let bits = ScalarUDF::from(FloatBits {
            signature: Signature::exact(vec![DataType::Float64], Volatility::Immutable),
        });
        for (left, right) in &mut join.on {
            if left.type_of(join.left.schema())? != DataType::Float64 {
                continue;
            }
            for key in [left, right] {
                let value = std::mem::take(key);
                *key = bits.call(vec![value]);
            }
            changed = true;
        }
        // The keys of `USING` have to be columns; the output is the same.
        if changed {
            join.join_constraint = JoinConstraint::On;
        }
        Ok(Transformed::new_transformed(
            LogicalPlan::AsOfJoin(join),
            changed,
        ))
    })?;
    Ok(plan)
}

/// The bits of a `FLOAT`, the same for every `NaN` and for both zeros.
#[derive(Debug, PartialEq, Eq, Hash)]
struct FloatBits {
    signature: Signature,
}

impl ScalarUDFImpl for FloatBits {
    fn name(&self) -> &'static str {
        "snowmock_float_bits"
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        Ok(DataType::Int64)
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let [value] = args.args.as_slice() else {
            return internal_err!("snowmock_float_bits takes one value");
        };
        let array = value.to_array(args.number_rows)?;
        let bits = array
            .as_primitive::<Float64Type>()
            .unary::<_, Int64Type>(|v| {
                let v = if v.is_nan() { f64::NAN } else { v + 0.0 };
                i64::from_ne_bytes(v.to_ne_bytes())
            });
        Ok(ColumnarValue::Array(Arc::new(bits)))
    }
}

fn function() -> ScalarUDF {
    let signature = Signature::any(1, Volatility::Immutable);
    ScalarUDF::from(OneNan { signature })
}

/// `value`, a computed `FLOAT`, as [`Rule`] leaves one.
pub(crate) fn one_of(value: Expr) -> Expr {
    function().call(vec![value])
}

/// Gives its argument, a `FLOAT`, with each `NaN` the one without a sign bit.
#[derive(Debug, PartialEq, Eq, Hash)]
struct OneNan {
    signature: Signature,
}

/// `array` with one `NaN`, the array itself if it has no other.
pub(crate) fn one(array: &ArrayRef) -> ArrayRef {
    match array.data_type() {
        DataType::Float64 => {
            let values = array.as_primitive::<Float64Type>();
            let other = |v: &f64| v.is_nan() && v.is_sign_negative();
            if !values.values().iter().any(other) {
                return Arc::clone(array);
            }
            Arc::new(values.unary::<_, Float64Type>(|v| if v.is_nan() { f64::NAN } else { v }))
        }
        DataType::Float32 => {
            let values = array.as_primitive::<Float32Type>();
            let other = |v: &f32| v.is_nan() && v.is_sign_negative();
            if !values.values().iter().any(other) {
                return Arc::clone(array);
            }
            Arc::new(values.unary::<_, Float32Type>(|v| if v.is_nan() { f32::NAN } else { v }))
        }
        _ => Arc::clone(array),
    }
}

impl ScalarUDFImpl for OneNan {
    fn name(&self) -> &'static str {
        NAME
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        if let Some(field) = args.arg_fields.first() {
            Ok(Arc::clone(field))
        } else {
            internal_err!("{NAME} takes one value")
        }
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        Ok(match args.args.into_iter().next() {
            Some(ColumnarValue::Array(array)) => ColumnarValue::Array(one(&array)),
            Some(ColumnarValue::Scalar(value)) => ColumnarValue::Scalar(match value {
                ScalarValue::Float64(Some(v)) if v.is_nan() => ScalarValue::Float64(Some(f64::NAN)),
                ScalarValue::Float32(Some(v)) if v.is_nan() => ScalarValue::Float32(Some(f32::NAN)),
                other => other,
            }),
            None => return internal_err!("{NAME} takes one value"),
        })
    }
}
