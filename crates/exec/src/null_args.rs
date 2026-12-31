//! Scalar function results are nullable only when an argument is (#152).
//!
//! The engine's default for a built-in function is a nullable result whatever
//! the arguments, so `abs(a)` over a `NOT NULL` column came out nullable.
//! Snowflake reports a result NOT NULL when every argument is, apart from
//! the functions that can return NULL from non-NULL input. [`wrap_all`] puts
//! a thin wrapper around every registered scalar function that only changes
//! the nullability of the result field, and leaves the [`KEEP`] functions
//! alone: they either work out their own nullability or can produce NULL.

use std::sync::Arc;

use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::Result;
use datafusion::common::ScalarValue;
use datafusion::common::config::ConfigOptions;
use datafusion::error::DataFusionError;
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult};
use datafusion::logical_expr::simplify::{ExprSimplifyResult, SimplifyContext};
use datafusion::logical_expr::sort_properties::{ExprProperties, SortProperties};
use datafusion::logical_expr::{
    ColumnarValue, Documentation, Expr, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF,
    ScalarUDFImpl, Signature,
};
use datafusion::prelude::SessionContext;
use snowmock_core::SfError;

/// Functions (by name prefix) that keep the engine's nullability: they can
/// return NULL for non-NULL input (`NULLIF`, `TRY_*`, regular-expression
/// matches, element lookups) or already treat NULL arguments as values
/// (`NVL`, `COALESCE`, ...).
const KEEP: &[&str] = &[
    "nullif",
    "nvl",
    "ifnull",
    "coalesce",
    "zeroifnull",
    "try_",
    // Of an empty text.
    "to_uuid",
    "arrow_try_cast",
    "regexp_match",
    "regexp_substr",
    "strtok",
    "array_",
    "list_",
    "map_",
    "element_at",
    "get_field",
    "get",
    "iff",
    "decode",
    "collation",
    // A state of no values has no percentile.
    "approx_percentile_estimate",
    "snowmock_",
];

/// `field`, a function's result, as NOT NULL when every argument is.
fn lowered(field: FieldRef, arg_fields: &[FieldRef]) -> FieldRef {
    if !field.is_nullable() || arg_fields.iter().any(|f| f.is_nullable()) {
        return field;
    }
    Arc::new(Field::clone(&field).with_nullable(false))
}

/// Functions that give NULL for a timestamp outside the calendar's range
/// (the engine reads it with `unary_opt`). Their result is NOT NULL over
/// NOT NULL arguments, so NULL there would break the declared field.
const CAN_FAIL_TO_NULL: &[&str] = &["date_bin"];

fn has_null(v: &ColumnarValue) -> bool {
    match v {
        ColumnarValue::Scalar(s) => s.is_null(),
        ColumnarValue::Array(a) => a.null_count() > 0,
    }
}

fn kept(name: &str) -> bool {
    KEEP.iter().any(|k| name.starts_with(k))
}

/// Replaces every scalar function of `ctx` that isn't kept with one whose
/// result is nullable only when an argument is.
pub(crate) fn wrap_all(ctx: &SessionContext) {
    // Only the entries under a function's own name: an alias can point at
    // a function that another one has since replaced (the engine's `today`
    // is its UTC `current_date`).
    let funcs: Vec<Arc<ScalarUDF>> = ctx
        .state()
        .scalar_functions()
        .iter()
        .filter(|(key, f)| key.as_str() == f.name() && !kept(f.name()))
        .map(|(_, f)| f.clone())
        .collect();
    for f in funcs {
        ctx.register_udf(wrap(f));
    }
}

/// `f` with a result that is nullable only when an argument is. For the
/// engine's own functions that a planner calls without the registry.
pub(crate) fn wrap(f: Arc<ScalarUDF>) -> ScalarUDF {
    ScalarUDF::new_from_impl(NullFromArgs::new(f))
}

/// The function that [`wrap`] has wrapped, if `f` is one that it gave.
pub(crate) fn wrapped(f: &ScalarUDF) -> Option<&ScalarUDF> {
    let wrapper = f.inner().downcast_ref::<NullFromArgs>()?;
    Some(&wrapper.inner)
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct NullFromArgs {
    inner: Arc<ScalarUDF>,
    aliases: Vec<String>,
}

impl NullFromArgs {
    fn new(inner: Arc<ScalarUDF>) -> Self {
        let aliases = inner.aliases().to_vec();
        Self { inner, aliases }
    }
}

impl ScalarUDFImpl for NullFromArgs {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn aliases(&self) -> &[String] {
        &self.aliases
    }

    fn signature(&self) -> &Signature {
        self.inner.signature()
    }

    fn return_type(&self, arg_types: &[DataType]) -> Result<DataType> {
        self.inner.return_type(arg_types)
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let field = self.inner.return_field_from_args(ReturnFieldArgs {
            arg_fields: args.arg_fields,
            scalar_arguments: args.scalar_arguments,
        })?;
        Ok(lowered(field, args.arg_fields))
    }

    fn is_strict(&self) -> bool {
        self.inner.is_strict()
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let not_null = !args.return_field.is_nullable();
        let out = self.inner.invoke_with_args(args)?;
        if not_null && CAN_FAIL_TO_NULL.contains(&self.name()) && has_null(&out) {
            return Err(DataFusionError::External(Box::new(SfError::new(
                "SNOWMOCK-0001",
                "0A000",
                format!(
                    "{} can't read a timestamp this far from the epoch",
                    self.name().to_uppercase()
                ),
            ))));
        }
        Ok(out)
    }

    fn should_evaluate_const(&self, args: &[&ScalarValue]) -> bool {
        self.inner.should_evaluate_const(args)
    }

    fn with_updated_config(&self, config: &ConfigOptions) -> Option<ScalarUDF> {
        let inner = self.inner.inner().with_updated_config(config)?;
        Some(ScalarUDF::new_from_impl(Self::new(Arc::new(inner))))
    }

    fn simplify(&self, args: Vec<Expr>, info: &SimplifyContext) -> Result<ExprSimplifyResult> {
        self.inner.simplify(args, info)
    }

    fn short_circuits(&self) -> bool {
        self.inner.short_circuits()
    }

    fn conditional_arguments<'a>(
        &self,
        args: &'a [Expr],
    ) -> Option<(Vec<&'a Expr>, Vec<&'a Expr>)> {
        self.inner.conditional_arguments(args)
    }

    fn output_ordering(&self, inputs: &[ExprProperties]) -> Result<SortProperties> {
        self.inner.output_ordering(inputs)
    }

    fn preserves_lex_ordering(&self, inputs: &[ExprProperties]) -> Result<bool> {
        self.inner.preserves_lex_ordering(inputs)
    }

    fn coerce_types(&self, arg_types: &[DataType]) -> Result<Vec<DataType>> {
        self.inner.coerce_types(arg_types)
    }

    fn documentation(&self) -> Option<&Documentation> {
        self.inner.documentation()
    }
}

/// Plans `EXTRACT`, `AT TIME ZONE`, `POSITION` and `OVERLAY` as the engine
/// does, but with the wrapped functions: its planners call them directly,
/// without the registry.
#[derive(Debug)]
pub(crate) struct Planner {
    date_part: Arc<ScalarUDF>,
    timezone: Arc<ScalarUDF>,
    position: Arc<ScalarUDF>,
    overlay: Arc<ScalarUDF>,
}

impl Planner {
    /// `EXTRACT` plans to `date_part`, the session's `DATE_PART`.
    pub(crate) fn new(date_part: ScalarUDF) -> Self {
        let w = |f| Arc::new(wrap(f));
        Self {
            date_part: w(Arc::new(date_part)),
            timezone: w(datafusion::functions::datetime::timezone()),
            position: w(Arc::new(crate::text_search::position())),
            overlay: w(datafusion::functions::core::overlay()),
        }
    }
}

impl ExprPlanner for Planner {
    fn plan_extract(&self, args: Vec<Expr>) -> Result<PlannerResult<Vec<Expr>>> {
        Ok(PlannerResult::Planned(self.date_part.call(args)))
    }

    fn plan_at_time_zone(&self, args: Vec<Expr>) -> Result<PlannerResult<Vec<Expr>>> {
        Ok(PlannerResult::Planned(self.timezone.call(args)))
    }

    /// `args` are the text and what to find in it.
    fn plan_position(&self, mut args: Vec<Expr>) -> Result<PlannerResult<Vec<Expr>>> {
        args.reverse();
        Ok(PlannerResult::Planned(self.position.call(args)))
    }

    fn plan_overlay(&self, args: Vec<Expr>) -> Result<PlannerResult<Vec<Expr>>> {
        Ok(PlannerResult::Planned(self.overlay.call(args)))
    }
}
