//! `MEDIAN` of a fixed-point number: `NUMBER(p,s)` gives
//! `NUMBER(min(38, p+3), s+3)`, as an aggregate and as a window function
//! (recorded on Snowflake 2026-12-23). The engine's `median` keeps the
//! argument's type, so the middle of two whole numbers was cut to one; here it
//! reads its argument at the result's type. Other types go to it unchanged.

use std::cmp::min;
use std::sync::Arc;

use arrow::array::ArrayRef;
use arrow::compute::cast;
use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::ScalarValue;
use datafusion::error::Result;
use datafusion::functions_aggregate::median::median_udaf;
use datafusion::logical_expr::function::{AccumulatorArgs, StateFieldsArgs};
use datafusion::logical_expr::{Accumulator, AggregateUDF, AggregateUDFImpl, Signature};

use crate::arith::MAX_PRECISION;

/// The engine's `median` with Snowflake's types for fixed-point numbers.
pub(crate) fn function() -> AggregateUDF {
    AggregateUDF::from(Median {
        engine: median_udaf(),
    })
}

/// The type a fixed-point argument is read at, and the result's.
fn wider(t: &DataType) -> Option<DataType> {
    match t {
        DataType::Decimal128(p, s) => {
            let precision = min(MAX_PRECISION, p.saturating_add(3));
            let scale = s
                .saturating_add(3)
                .min(i8::try_from(precision).unwrap_or(i8::MAX));
            Some(DataType::Decimal128(precision, scale))
        }
        _ => None,
    }
}

fn widened(fields: &[FieldRef]) -> Vec<FieldRef> {
    fields
        .iter()
        .map(|f| match wider(f.data_type()) {
            Some(t) => Arc::new(Field::clone(f).with_data_type(t)),
            None => Arc::clone(f),
        })
        .collect()
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Median {
    engine: Arc<AggregateUDF>,
}

impl AggregateUDFImpl for Median {
    fn name(&self) -> &'static str {
        "median"
    }

    fn signature(&self) -> &Signature {
        self.engine.signature()
    }

    fn return_type(&self, arg_types: &[DataType]) -> Result<DataType> {
        match arg_types.first().and_then(wider) {
            Some(t) => Ok(t),
            None => self.engine.return_type(arg_types),
        }
    }

    fn accumulator(&self, args: AccumulatorArgs) -> Result<Box<dyn Accumulator>> {
        let to = args.expr_fields.first().and_then(|f| wider(f.data_type()));
        let Some(to) = to else {
            return self.engine.accumulator(args);
        };
        let expr_fields = widened(args.expr_fields);
        let inner = self.engine.accumulator(AccumulatorArgs {
            expr_fields: &expr_fields,
            ..args
        })?;
        Ok(Box::new(Widened { inner, to }))
    }

    fn state_fields(&self, args: StateFieldsArgs) -> Result<Vec<FieldRef>> {
        let input_fields = widened(args.input_fields);
        self.engine.state_fields(StateFieldsArgs {
            input_fields: &input_fields,
            ..args
        })
    }
}

/// The engine's accumulator, given its values at the result's type.
#[derive(Debug)]
struct Widened {
    inner: Box<dyn Accumulator>,
    to: DataType,
}

impl Widened {
    fn widen(&self, values: &[ArrayRef]) -> Result<Vec<ArrayRef>> {
        values.iter().map(|v| Ok(cast(v, &self.to)?)).collect()
    }
}

impl Accumulator for Widened {
    fn update_batch(&mut self, values: &[ArrayRef]) -> Result<()> {
        let values = self.widen(values)?;
        self.inner.update_batch(&values)
    }

    fn retract_batch(&mut self, values: &[ArrayRef]) -> Result<()> {
        let values = self.widen(values)?;
        self.inner.retract_batch(&values)
    }

    fn supports_retract_batch(&self) -> bool {
        self.inner.supports_retract_batch()
    }

    fn evaluate(&mut self) -> Result<ScalarValue> {
        self.inner.evaluate()
    }

    fn size(&self) -> usize {
        self.inner.size()
    }

    fn state(&mut self) -> Result<Vec<ScalarValue>> {
        self.inner.state()
    }

    fn merge_batch(&mut self, states: &[ArrayRef]) -> Result<()> {
        self.inner.merge_batch(states)
    }
}
