//! `CASE`, `COALESCE`, `NVL` (alias `IFNULL`) and `NVL2`, typed as their
//! widest branch.
//!
//! The engine's `CASE` has no length or scale, and its `COALESCE`, `NVL` and
//! `NVL2` keep the first argument's that has one, so `COALESCE(u, s)` over a
//! `VARCHAR(5)` and a `VARCHAR(20)` would report `VARCHAR(5)` and return
//! longer strings. Snowflake gives each the longest length or largest scale
//! of the branches it can return (recorded in #177, [`crate::widths`]).
//!
//! [`Planner`] wraps each call, once its arguments are planned, in the
//! function that gives it that width. The engine plans `CASE` itself, without
//! asking a planner, so the query rewrite (`snowmock_sql`) wraps it in
//! `snowmock_case(…)`, which [`Planner`] replaces in the same way. Planning
//! goes from the inside out, so a nested call sees its arguments' widths.

use std::sync::Arc;

use arrow::datatypes::DataType;
use datafusion::common::{DFSchema, internal_err};
use datafusion::error::Result;
use datafusion::logical_expr::expr::{Case, ScalarFunction};
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawScalarExpr};
use datafusion::logical_expr::{
    ColumnarValue, Expr, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, Volatility, cast,
};

use crate::arith::Fixed;
use crate::iff::{self, Branch};
use crate::widths::{self, Rule, Width};

/// The name of the function the query rewrite wraps each `CASE` in.
const CASE: &str = "snowmock_case";

/// The functions to register in every engine session.
pub(crate) fn functions() -> Vec<ScalarUDF> {
    vec![
        ScalarUDF::from(CaseMarker {
            signature: Signature::any(1, Volatility::Immutable),
        }),
        widths::tag_function(),
    ]
}

/// Types conditionals by their widest branch (see the module docs).
#[derive(Debug)]
pub(crate) struct Planner {
    width: Arc<ScalarUDF>,
}

impl Planner {
    pub(crate) fn new() -> Self {
        Self {
            width: Arc::new(widths::tag_function()),
        }
    }
}

/// The expressions a `CASE` may return: each `THEN`, and the `ELSE` or, when
/// there is none, an untyped `NULL`.
fn case_branches(case: &Case) -> Vec<Expr> {
    case.when_then_expr
        .iter()
        .map(|(_, then)| then.as_ref().clone())
        .chain([case
            .else_expr
            .as_deref()
            .cloned()
            .unwrap_or(Expr::Literal(datafusion::common::ScalarValue::Null, None))])
        .collect()
}

/// The width of the result of a conditional returning one of `branches`.
fn width_of(branches: &[Expr], schema: &DFSchema) -> Result<Option<Width>> {
    let widths = branches
        .iter()
        .map(|b| Width::of_expr(b, schema))
        .collect::<Result<Vec<_>>>()?;
    Ok(widths::widest(&widths, Rule::Conditional))
}

/// The `NUMBER(p,s)` a `CASE` returns when every branch is a number or an
/// untyped `NULL` and at least one is a number: the same rule as for `IFF`
/// (#175). Other branches leave the engine's type.
fn number_type(branches: &[Expr], schema: &DFSchema) -> Result<Option<Fixed>> {
    let mut result: Option<Fixed> = None;
    for b in branches {
        match iff::branch(b, schema)? {
            Branch::Null => {}
            Branch::Number(f) => result = Some(result.map_or(f, |r| iff::common(r, f))),
            _ => return Ok(None),
        }
    }
    Ok(result)
}

/// `case` with its number branches cast to `ty`.
fn cast_branches(case: Case, ty: &DataType) -> Case {
    let to = |e: Box<Expr>| Box::new(cast(*e, ty.clone()));
    Case::new(
        case.expr,
        case.when_then_expr
            .into_iter()
            .map(|(w, t)| (w, to(t)))
            .collect(),
        case.else_expr.map(to),
    )
}

impl ExprPlanner for Planner {
    fn plan_scalar(
        &self,
        expr: RawScalarExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawScalarExpr>> {
        let branches = match (expr.func.name(), expr.args.as_slice()) {
            (CASE, [Expr::Case(case)]) => {
                let branches = case_branches(case);
                let width = width_of(&branches, schema)?;
                let number = number_type(&branches, schema)?;
                let [case] = <[Expr; 1]>::try_from(expr.args)
                    .map_err(|_| datafusion::error::DataFusionError::Internal(CASE.into()))?;
                let case = match (number, case) {
                    (Some((p, s)), Expr::Case(c)) => {
                        let ty = DataType::Decimal128(p, i8::try_from(s).unwrap_or(0));
                        Expr::Case(cast_branches(c, &ty))
                    }
                    (_, case) => case,
                };
                return Ok(PlannerResult::Planned(match width {
                    Some(_) => widths::tag(&self.width, case, width),
                    None => case,
                }));
            }
            ("coalesce" | "nvl", args) => args,
            ("nvl2", [_, rest @ ..]) => rest,
            _ => return Ok(PlannerResult::Original(expr)),
        };
        let width = width_of(branches, schema)?;
        let call = Expr::ScalarFunction(ScalarFunction::new_udf(expr.func, expr.args));
        // Tagged even without a width, which drops any one branch's.
        Ok(PlannerResult::Planned(widths::tag(
            &self.width,
            call,
            width,
        )))
    }
}

/// `snowmock_case(c)`: `c`. [`Planner`] replaces every call; this stands in
/// only if something plans one without it.
#[derive(Debug, PartialEq, Eq, Hash)]
struct CaseMarker {
    signature: Signature,
}

impl ScalarUDFImpl for CaseMarker {
    fn name(&self) -> &'static str {
        CASE
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, arg_types: &[DataType]) -> Result<DataType> {
        let [t] = arg_types else {
            return internal_err!("{CASE} takes one argument");
        };
        Ok(t.clone())
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let Some(value) = args.args.into_iter().next() else {
            return internal_err!("{CASE} takes one argument");
        };
        Ok(value)
    }
}
