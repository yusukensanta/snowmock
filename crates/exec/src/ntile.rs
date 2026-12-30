//! `NTILE` of any constant number.
//!
//! The engine's takes only its own integers, and every number here is a
//! `DECIMAL`. Snowflake takes a text or a number of any type and rounds it half
//! away from zero, and fails for less than one bucket with `100050`, also for
//! `NULL` (recorded 2026-12-30, #291).

use std::sync::Arc;

use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::ScalarValue;
use datafusion::error::{DataFusionError, Result};
use datafusion::functions_window::ntile::ntile_udwf;
use datafusion::logical_expr::function::{
    ExpressionArgs, PartitionEvaluatorArgs, WindowUDFFieldArgs,
};
use datafusion::logical_expr::{
    LimitEffect, PartitionEvaluator, Signature, Volatility, WindowUDF, WindowUDFImpl,
};
use datafusion::physical_expr::PhysicalExpr;
use datafusion::physical_expr::expressions::{Literal, lit};
use snowmock_core::{SfError, SfType};

use crate::variant::Kind;
use crate::{int_args, mixed_bytes, now, sf_type_of, sized};

/// `NTILE` as this module reads its argument, in place of the engine's.
pub(crate) fn function() -> WindowUDF {
    WindowUDF::from(Ntile {
        inner: ntile_udwf(),
        signature: Signature::any(1, Volatility::Immutable),
    })
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Ntile {
    inner: Arc<WindowUDF>,
    signature: Signature,
}

/// The number of buckets that the constant `value` asks for.
fn buckets(value: &ScalarValue) -> Result<i64> {
    let count = if value.is_null() {
        0
    } else {
        match int_args::rounded(value)? {
            ScalarValue::Int64(Some(n)) => n,
            _ => 0,
        }
    };
    if count < 1 {
        let message =
            format!("Invalid parameter value: {count}. Reason: NTILE argument must be at least 1");
        let error = SfError::new("100050", "22023", message);
        return Err(DataFusionError::External(Box::new(error)));
    }
    Ok(count)
}

/// The type of `n` as Snowflake names it, if no number is read from it. A
/// `VARIANT` is left to the engine.
fn refused(n: &Field) -> Option<String> {
    let ty = n.data_type();
    if let Some(kind) = Kind::of(ty) {
        return matches!(kind, Kind::Array | Kind::Object).then(|| kind.sf_type().to_string());
    }
    let ty = sf_type_of(ty).ok()?;
    let ty = sized::with_length(now::with_scale(ty, n), n);
    (!matches!(
        ty,
        SfType::Number { .. } | SfType::Float | SfType::Varchar { .. }
    ))
    .then(|| ty.to_string())
}

impl WindowUDFImpl for Ntile {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn expressions(&self, args: ExpressionArgs) -> Vec<Arc<dyn PhysicalExpr>> {
        self.inner.inner().expressions(args)
    }

    fn partition_evaluator(
        &self,
        args: PartitionEvaluatorArgs,
    ) -> Result<Box<dyn PartitionEvaluator>> {
        // The engine refuses an argument that is no constant. It takes one past
        // 64 signed bits, as it did before (Snowflake: `100038`).
        let constant = args
            .input_exprs()
            .first()
            .and_then(|e| e.downcast_ref::<Literal>())
            .filter(|c| !matches!(c.value(), ScalarValue::UInt64(Some(n)) if i64::try_from(*n).is_err()));
        let Some(constant) = constant else {
            return self.inner.inner().partition_evaluator(args);
        };
        let count = [lit(buckets(constant.value())?)];
        let field = [Arc::new(Field::new("", DataType::Int64, false)) as FieldRef];
        let args = PartitionEvaluatorArgs::new(&count, &field, false, false);
        self.inner.inner().partition_evaluator(args)
    }

    fn field(&self, args: WindowUDFFieldArgs) -> Result<FieldRef> {
        // Snowflake refuses these when it compiles the statement, also over no
        // rows.
        if let [n] = args.input_fields()
            && let Some(name) = refused(n)
        {
            return Err(mixed_bytes::invalid_arguments("NTILE", &name));
        }
        self.inner.inner().field(args)
    }

    fn limit_effect(&self, args: &[Arc<dyn PhysicalExpr>]) -> LimitEffect {
        self.inner.inner().limit_effect(args)
    }
}
