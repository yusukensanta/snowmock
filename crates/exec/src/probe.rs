//! The types of the arguments of calls whose function isn't known yet.
//!
//! Which overload of a function a call means depends on the types of its
//! arguments, which only a plan tells. The service writes such a call as one of
//! [`snowmock_sql::PROBE`] with a number, has the statement planned
//! ([`crate::Engine::argument_types`]) and reads here what the types were. The
//! plan is never run.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::tree_node::TreeNode;
use datafusion::common::{DFSchema, internal_err};
use datafusion::error::Result;
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawScalarExpr};
use datafusion::logical_expr::{
    ColumnarValue, Expr, ExprSchemable, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF,
    ScalarUDFImpl, Signature, Volatility,
};
use snowmock_core::{SfResult, SfType};

use crate::{arith, now, sf_type_of, sized};

/// The types of the arguments of one call; `None` for a NULL without a type.
pub type ArgumentTypes = Vec<Option<SfType>>;

/// The types by the number of the call, one list for each place where the call has
/// other types.
type Found = Arc<Mutex<BTreeMap<usize, Vec<ArgumentTypes>>>>;

/// What a plan is asked for.
#[derive(Debug, Default)]
pub(crate) struct Probes {
    found: Found,
}

impl Probes {
    /// The function and the planner that notes its arguments. `returns` has the
    /// type of the result of each call.
    pub(crate) fn new(returns: Vec<DataType>) -> (Self, ScalarUDF, Arc<dyn ExprPlanner>) {
        let found = Found::default();
        let function = ScalarUDF::from(Probe {
            returns,
            signature: Signature::variadic_any(Volatility::Volatile),
        });
        let planner = Arc::new(Planner(Arc::clone(&found)));
        (Self { found }, function, planner)
    }

    pub(crate) fn found(&self) -> BTreeMap<usize, Vec<ArgumentTypes>> {
        self.found
            .lock()
            .map(|found| found.clone())
            .unwrap_or_default()
    }
}

#[derive(Debug)]
struct Planner(Found);

/// The type of `arg`, with the digits of a number literal and the length and scale
/// that its field has.
fn argument_type(arg: &Expr, schema: &DFSchema) -> Result<SfResult<Option<SfType>>> {
    let (_, field) = arg.to_field(schema)?;
    if field.data_type() == &DataType::Null {
        return Ok(Ok(None));
    }
    if let Some((precision, scale)) = arith::operand(arg, schema).and_then(arith::Operand::fixed) {
        return Ok(Ok(Some(SfType::Number { precision, scale })));
    }
    if let Some(text) = arith::string_literal(arg) {
        let length = u32::try_from(text.chars().count()).unwrap_or(u32::MAX);
        return Ok(Ok(Some(SfType::Varchar { length })));
    }
    Ok(sf_type_of(field.data_type())
        .map(|ty| Some(sized::with_length(now::with_scale(ty, &field), &field))))
}

impl ExprPlanner for Planner {
    fn plan_scalar(
        &self,
        expr: RawScalarExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawScalarExpr>> {
        if expr.func.name() != snowmock_sql::PROBE {
            return Ok(PlannerResult::Original(expr));
        }
        let number = expr.args.first().and_then(arith::string_literal);
        let Some(number) = number.and_then(|n| n.parse().ok()) else {
            return internal_err!("a probe without a number");
        };
        // The type of another call's result isn't known yet: an alias in the same
        // SELECT can stand for one.
        let asks = |arg: &Expr| {
            arg.exists(|e| {
                Ok(matches!(e, Expr::ScalarFunction(f) if f.name() == snowmock_sql::PROBE))
            })
        };
        for arg in &expr.args[1..] {
            if asks(arg)? {
                return Ok(PlannerResult::Original(expr));
            }
        }
        let types = expr.args[1..]
            .iter()
            .map(|arg| argument_type(arg, schema)?.map_err(crate::int_args::sf))
            .collect::<Result<ArgumentTypes>>()?;
        if let Ok(mut found) = self.0.lock() {
            let lists: &mut Vec<_> = found.entry(number).or_default();
            if !lists.contains(&types) {
                lists.push(types);
            }
        }
        Ok(PlannerResult::Original(expr))
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Probe {
    returns: Vec<DataType>,
    signature: Signature,
}

impl ScalarUDFImpl for Probe {
    fn name(&self) -> &'static str {
        snowmock_sql::PROBE
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        internal_err!("{} has a field", self.name())
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let number = args.scalar_arguments.first().copied().flatten();
        let number = number.and_then(|n| n.try_as_str().flatten()?.parse::<usize>().ok());
        let Some(ty) = number.and_then(|n| self.returns.get(n)) else {
            return internal_err!("a probe without a number");
        };
        Ok(Arc::new(Field::new(self.name(), ty.clone(), true)))
    }

    fn invoke_with_args(&self, _: ScalarFunctionArgs) -> Result<ColumnarValue> {
        internal_err!("{} is only planned", self.name())
    }
}
