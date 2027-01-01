//! `CASE`, `COALESCE`, `NVL` (alias `IFNULL`) and `NVL2`, typed as their
//! widest branch. A number result is the `NUMBER(p,s)` of the branches
//! ([`iff::common`], #258), and `COALESCE` and `NVL` are nullable by their last
//! argument, `NVL2` by either branch (recorded on Snowflake, #258).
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

use crate::instants::is_ntz_or_ltz;
use crate::typing::TypeOf as _;
use std::sync::Arc;

use crate::coerce;
use crate::comparisons;
use crate::{mixed_bytes, mixed_texts};
use arrow::array::{AsArray, Float64Array};
use arrow::datatypes::{DataType, Field, FieldRef, Float64Type};
use datafusion::common::{DFSchema, ScalarValue, internal_err};
use datafusion::error::Result;
use datafusion::logical_expr::expr::{Case, ScalarFunction};
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawScalarExpr};
use datafusion::logical_expr::{
    ColumnarValue, Expr, ExprSchemable, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF,
    ScalarUDFImpl, Signature, Volatility, cast, lit,
};

use crate::arith::{Fixed, Operand, operand};
use crate::bitwise;
use crate::boolean_numbers;
use crate::date_compare;
use crate::format_funcs;
use crate::iff::{self, Branch};
use crate::lazy;
use crate::literal_digits;
use crate::ltz;
use crate::number_funcs::is_null_literal;
use crate::widths::{self, Rule, Width};

/// The name of the function the query rewrite wraps each `CASE` in.
pub(crate) const CASE: &str = "snowmock_case";

/// [`CASE`], for a planner that makes a `CASE` of its own.
pub(crate) fn marker() -> ScalarUDF {
    ScalarUDF::from(CaseMarker {
        signature: Signature::variadic_any(Volatility::Immutable),
    })
}

/// The most `WHEN`s of a `CASE` that is planned as nested ones, each of which is typed
/// on its own.
const MOST_NESTED: usize = 32;

/// The functions to register in every engine session.
pub(crate) fn functions() -> Vec<ScalarUDF> {
    vec![
        ScalarUDF::from(CaseMarker {
            signature: Signature::variadic_any(Volatility::Immutable),
        }),
        widths::tag_function(),
        ScalarUDF::from(Nullable {
            signature: Signature::any(2, Volatility::Immutable),
        }),
        nullif_boolean(),
    ]
}

fn nullif_boolean() -> ScalarUDF {
    ScalarUDF::from(NullIfBoolean {
        signature: Signature::any(2, Volatility::Immutable),
    })
}

/// Types conditionals by their widest branch (see the module docs).
#[derive(Debug)]
pub(crate) struct Planner {
    width: Arc<ScalarUDF>,
    nullable: Arc<ScalarUDF>,
    nullif_boolean: Arc<ScalarUDF>,
    time_zone: String,
}

impl Planner {
    pub(crate) fn new(time_zone: &str) -> Self {
        Self {
            time_zone: time_zone.to_string(),
            width: Arc::new(widths::tag_function()),
            nullif_boolean: Arc::new(nullif_boolean()),
            nullable: Arc::new(ScalarUDF::from(Nullable {
                signature: Signature::any(2, Volatility::Immutable),
            })),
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

/// `FLOAT` when `branches` are numbers, some of them fixed-point and some
/// floating-point (recorded on Snowflake 2026-12-23).
fn float_type(branches: &[Expr], schema: &DFSchema) -> Result<Option<DataType>> {
    let types = branches
        .iter()
        .map(|b| b.type_of(schema))
        .collect::<Result<Vec<_>>>()?;
    Ok(coerce::float_meets_number(&types).then_some(DataType::Float64))
}

/// `case` with its number branches cast to `ty`.
fn cast_branches(case: Case, ty: &DataType, schema: &DFSchema) -> Result<Case> {
    let to = |e: Box<Expr>| bitwise::common_cast(*e, ty.clone(), schema).map(Box::new);
    Ok(Case::new(
        case.expr,
        case.when_then_expr
            .into_iter()
            .map(|(w, t)| Ok((w, to(t)?)))
            .collect::<Result<_>>()?,
        case.else_expr.map(to).transpose()?,
    ))
}

impl Planner {
    /// A `CASE` of texts, numbers and booleans, typed two results at a time from the
    /// right, as the `CASE`s nested in each other's `ELSE` are (recorded on Snowflake
    /// 2026-12-30, #1373).
    fn nest_from_right(
        &self,
        case: Case,
        marker: Arc<ScalarUDF>,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawScalarExpr>> {
        let mut pairs = case.when_then_expr;
        let first = pairs.remove(0);
        let rest = Expr::Case(Case::new(None, pairs, case.else_expr));
        let rest = self.planned(Arc::clone(&marker), rest, schema)?;
        let pair = Expr::Case(Case::new(None, vec![first], Some(Box::new(rest))));
        Ok(PlannerResult::Planned(self.planned(marker, pair, schema)?))
    }

    /// Plans `case`, a `CASE` that `marker` stood around. `decode` is what `DECODE` marks
    /// its own with.
    fn case(
        &self,
        case: &Case,
        decode: &[Expr],
        marker: Arc<ScalarUDF>,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawScalarExpr>> {
        let mut case = case.clone();
        // `DECODE` marks its `CASE`, with TRUE when its conditions are pairs that
        // are still to be read alike.
        let written = decode.is_empty() && case.expr.is_none();
        if matches!(decode, [Expr::Literal(ScalarValue::Boolean(Some(true)), _)]) {
            let conditions = case.when_then_expr.iter_mut();
            boolean_numbers::alike(conditions.map(|(when, _)| when.as_mut()), schema)?;
        }
        let whens = case.when_then_expr.len();
        let mut thens: Vec<&mut Expr> = case
            .when_then_expr
            .iter_mut()
            .map(|(_, then)| then.as_mut())
            .chain(case.else_expr.as_deref_mut())
            .collect();
        comparisons::dated_numbers(thens.iter().map(|t| &**t), schema)?;
        let three = mixed_texts::three_ways(&thens, schema)?;
        if three && written && (2..=MOST_NESTED).contains(&whens) {
            return self.nest_from_right(case, marker, schema);
        }
        if !three {
            mixed_texts::convert(&mut thens, schema, &self.width, &self.time_zone)?;
        }
        let branches = case_branches(&case);
        let width = width_of(&branches, schema)?;
        let number = number_type(&branches, schema)?;
        let case = Expr::Case(case);
        let ty = match number {
            Some((p, s)) => Some(DataType::Decimal128(p, i8::try_from(s).unwrap_or(0))),
            None => float_type(&branches, schema)?,
        };
        let case = match (ty, case) {
            (Some(ty), Expr::Case(c)) => Expr::Case(cast_branches(c, &ty, schema)?),
            // The scale is known, so each branch can have the type of the result.
            (None, Expr::Case(mut case)) => {
                let thens = case.when_then_expr.iter_mut();
                let mut thens: Vec<&mut Expr> = thens
                    .map(|(_, then)| then.as_mut())
                    .chain(case.else_expr.as_deref_mut())
                    .collect();
                ltz::meet(&mut thens, schema, &self.time_zone)?;
                Expr::Case(case)
            }
            (_, case) => case,
        };
        let case = match case {
            Expr::Case(c) => Expr::Case(lazy::hide_conditions(c, schema)?),
            case => case,
        };
        Ok(PlannerResult::Planned(match width {
            Some(_) => format_funcs::tag(&self.width, case, width),
            None => case,
        }))
    }

    /// `case` as [`Self::plan_scalar`] plans it.
    fn planned(&self, marker: Arc<ScalarUDF>, case: Expr, schema: &DFSchema) -> Result<Expr> {
        let call = RawScalarExpr {
            func: marker,
            args: vec![case],
        };
        match self.plan_scalar(call, schema)? {
            PlannerResult::Planned(planned) => Ok(planned),
            PlannerResult::Original(_) => internal_err!("a CASE that isn't planned"),
        }
    }

    /// Plans `GREATEST`, `LEAST` and `NULLIF`, which are compared and returned
    /// as `FLOAT`s when one of them is one.
    fn compared(
        &self,
        expr: RawScalarExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawScalarExpr>> {
        comparisons::dated_numbers(&expr.args, schema)?;
        let mut expr = expr;
        // With a written `NULL`, `GREATEST` and `LEAST` read no text as
        // something else (recorded 2026-12-27).
        let unread = expr.func.name() != "nullif"
            && expr.args.iter().any(is_null_literal)
            && mixed_texts::reads_texts(&expr.args, schema)?;
        // `NULLIF` returns its first argument, a text or a number too.
        if expr.func.name() == "nullif" {
            let planned = match mixed_texts::nullif_text(&expr.args, schema, &self.time_zone)? {
                Some(planned) => Some(planned),
                None => mixed_texts::nullif_boolean(&expr.args, schema, &self.nullif_boolean)?,
            };
            if let Some(planned) = planned {
                return Ok(PlannerResult::Planned(planned));
            }
            if let Some(planned) = nullif_float(&expr.args, schema)? {
                return Ok(PlannerResult::Planned(planned));
            }
        }
        if expr.func.name() != "nullif" {
            let mut all: Vec<&mut Expr> = expr.args.iter_mut().collect();
            mixed_texts::convert(&mut all, schema, &self.width, &self.time_zone)?;
        }
        if let Some(ty) = float_type(&expr.args, schema)? {
            for a in &mut expr.args {
                *a = cast(a.clone(), ty.clone());
            }
        } else if let Some((p, s)) = number_type(&expr.args, schema)? {
            if expr.func.name() != "nullif" {
                literal_digits::counted(&mut expr.args, schema)?;
            } else if literal_digits::has_known_digits(&expr.args, schema)?
                && iff::branch(&expr.args[0], schema)? != Branch::Null
            {
                // `NULLIF` compares, and returns, the type of `IFF` (recorded 2026-12-31, #1550).
                let ty = DataType::Decimal128(p, i8::try_from(s).unwrap_or(0));
                for a in &mut expr.args {
                    *a = bitwise::common_cast(a.clone(), ty.clone(), schema)?;
                }
            }
        }
        // A time or timestamp has the scale of the widest argument,
        // `NULLIF` that of its first (recorded 2026-12-26, #840).
        let mut temporal = false;
        for a in &expr.args {
            let ty = a.type_of(schema)?;
            temporal |= matches!(ty, DataType::Time64(_)) || is_ntz_or_ltz(&ty);
        }
        if temporal {
            let counted = if expr.func.name() == "nullif" {
                1
            } else {
                expr.args.len()
            };
            let width = width_of(&expr.args[..counted.min(expr.args.len())], schema)?;
            let is_nullif = expr.func.name() == "nullif";
            let call = if is_nullif {
                self.null_if(expr, schema)?
            } else {
                ltz::to_one_type(
                    &mut expr.args.iter_mut().collect::<Vec<_>>(),
                    schema,
                    &self.time_zone,
                )?;
                Expr::ScalarFunction(ScalarFunction::new_udf(expr.func, expr.args))
            };
            // The first argument of `NULLIF` can be a string or a
            // `NULL`, whose length is no scale.
            if matches!(
                width,
                Some(Width::Time(_) | Width::Ltz(_) | Width::Ntz(_) | Width::Mixed(_))
            ) {
                let call = if unread { never(call) } else { call };
                return Ok(PlannerResult::Planned(format_funcs::tag(
                    &self.width,
                    call,
                    width,
                )));
            }
            return Ok(PlannerResult::Planned(if unread {
                never(call)
            } else {
                call
            }));
        }
        if unread {
            let call = ScalarFunction::new_udf(expr.func, expr.args);
            return Ok(PlannerResult::Planned(never(Expr::ScalarFunction(call))));
        }
        Ok(PlannerResult::Original(expr))
    }
}

impl Planner {
    /// `NULLIF` of which one argument is a time or a timestamp, with what it compares
    /// of one type.
    fn null_if(&self, expr: RawScalarExpr, schema: &DFSchema) -> Result<Expr> {
        let RawScalarExpr { func, mut args } = expr;
        if let [first, second] = args.as_mut_slice() {
            date_compare::nullif(first, second, schema, &self.time_zone)?;
            // A text first is compared, and given back, by `mixed_texts::nullif_text`.
            if !ltz::is_text(&first.type_of(schema)?) {
                ltz::hold_texts(&mut [first, second], schema, &self.time_zone)?;
            }
        }
        let call = Expr::ScalarFunction(ScalarFunction::new_udf(func, args));
        Ok(ltz::nullif(call, schema)?.data)
    }
}

/// A `NULL` of the type of `call`, which isn't computed. It has no length, so
/// this is only for calls whose result is no text.
fn never(call: Expr) -> Expr {
    Expr::Case(Case::new(
        None,
        vec![(Box::new(lit(false)), Box::new(call))],
        None,
    ))
}

impl ExprPlanner for Planner {
    fn plan_scalar(
        &self,
        expr: RawScalarExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawScalarExpr>> {
        let skip = match (expr.func.name(), expr.args.as_slice()) {
            (CASE, [Expr::Case(case), decode @ ..]) => {
                return self.case(case, decode, Arc::clone(&expr.func), schema);
            }
            ("coalesce" | "nvl", [_, ..]) => 0,
            ("nvl2", [_, _, ..]) => 1,
            ("greatest" | "least" | "nullif", _) => return self.compared(expr, schema),
            _ => return Ok(PlannerResult::Original(expr)),
        };
        let mut args = expr.args;
        mixed_bytes::same_kind(&args[skip..], schema)?;
        comparisons::dated_numbers(&args[skip..], schema)?;
        if expr.func.name() == "coalesce" && mixed_texts::pairwise(&args, schema)? {
            let rest = args.split_off(1);
            let rest = RawScalarExpr {
                func: Arc::clone(&expr.func),
                args: rest,
            };
            match self.plan_scalar(rest, schema)? {
                PlannerResult::Planned(rest) => args.push(rest),
                PlannerResult::Original(rest) => args.extend(rest.args),
            }
        }
        let mut returned: Vec<&mut Expr> = args[skip..].iter_mut().collect();
        mixed_texts::convert(&mut returned, schema, &self.width, &self.time_zone)?;
        let width = width_of(&args[skip..], schema)?;
        // `COALESCE` and `NVL` are nullable by their last argument, `NVL2` by
        // either branch (#258).
        let nullable = if skip == 0 {
            args.last().map_or(Ok(true), |a| a.nullable(schema))?
        } else {
            let mut any = false;
            for a in &args[skip..] {
                any |= a.nullable(schema)?;
            }
            any
        };
        let ty = match number_type(&args[skip..], schema)? {
            Some((p, s)) => Some(DataType::Decimal128(p, i8::try_from(s).unwrap_or(0))),
            None => float_type(&args[skip..], schema)?,
        };
        if let Some(ty) = ty {
            for a in &mut args[skip..] {
                *a = bitwise::common_cast(a.clone(), ty.clone(), schema)?;
            }
        }
        ltz::to_one_type(
            &mut args[skip..].iter_mut().collect::<Vec<_>>(),
            schema,
            &self.time_zone,
        )?;
        let call = Expr::ScalarFunction(ScalarFunction::new_udf(expr.func, args));
        let call = self.nullable.call(vec![call, lit(nullable)]);
        // Tagged even without a width, which drops any one branch's. The tag
        // is outermost, where a conditional around this one looks for it.
        Ok(PlannerResult::Planned(format_funcs::tag(
            &self.width,
            call,
            width,
        )))
    }
}

/// `snowmock_nullable(x, flag)`: `x`, reported nullable or not as `flag` says.
#[derive(Debug, PartialEq, Eq, Hash)]
struct Nullable {
    signature: Signature,
}

impl ScalarUDFImpl for Nullable {
    fn name(&self) -> &'static str {
        "snowmock_nullable"
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let Some(input) = args.arg_fields.first() else {
            return internal_err!("snowmock_nullable takes two arguments");
        };
        let nullable = match args.scalar_arguments.get(1).copied().flatten() {
            Some(ScalarValue::Boolean(Some(b))) => *b,
            _ => return internal_err!("snowmock_nullable takes a constant flag"),
        };
        Ok(Arc::new(
            Field::new(self.name(), input.data_type().clone(), nullable)
                .with_metadata(input.metadata().clone()),
        ))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let Some(value) = args.args.into_iter().next() else {
            return internal_err!("snowmock_nullable takes two arguments");
        };
        Ok(value)
    }
}

/// `snowmock_nullif_boolean(n, b)`: the number `n`, NULL where `n` as a boolean is
/// `b`.
#[derive(Debug, PartialEq, Eq, Hash)]
struct NullIfBoolean {
    signature: Signature,
}

impl ScalarUDFImpl for NullIfBoolean {
    fn name(&self) -> &'static str {
        "snowmock_nullif_boolean"
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, arg_types: &[DataType]) -> Result<DataType> {
        let Some(number) = arg_types.first() else {
            return internal_err!("snowmock_nullif_boolean takes two arguments");
        };
        Ok(number.clone())
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let rows = args.number_rows;
        let [number, boolean] = args.args.as_slice() else {
            return internal_err!("snowmock_nullif_boolean takes two arguments");
        };
        let number = number.to_array(rows)?;
        let as_float = arrow::compute::cast(&number, &DataType::Float64)?;
        let zero = Float64Array::new_scalar(0.0);
        let truth = arrow::compute::kernels::cmp::neq(&as_float, &zero)?;
        let boolean = boolean.to_array(rows)?;
        let equal = arrow::compute::kernels::cmp::eq(&truth, &boolean.as_boolean())?;
        Ok(ColumnarValue::Array(arrow::compute::nullif(
            &number, &equal,
        )?))
    }
}

/// `NULLIF` of a fixed-point number and a `FLOAT`: the two are compared as `FLOAT`s,
/// and the first is returned as it is, with its type and all its digits (recorded
/// on Snowflake 2026-12-31, #1581). `None` for other arguments.
fn nullif_float(args: &[Expr], schema: &DFSchema) -> Result<Option<Expr>> {
    let [first, second] = args else {
        return Ok(None);
    };
    let ty = first.type_of(schema)?;
    if !ty.is_numeric() || ty.is_floating() || !second.type_of(schema)?.is_floating() {
        return Ok(None);
    }
    // A whole number has its own digits, not those of the engine's integer.
    let first = match operand(first, schema) {
        Some(Operand::Number((p, 0))) if matches!(first, Expr::Literal(..)) => {
            cast(first.clone(), DataType::Decimal128(p, 0))
        }
        _ => first.clone(),
    };
    let call = ScalarUDF::from(NullIfFloat {
        signature: Signature::any(2, Volatility::Immutable),
    });
    Ok(Some(call.call(vec![first, second.clone()])))
}

/// The `NULLIF` of [`nullif_float`], which takes each argument once. It has the
/// engine's name, by which other passes know a `NULLIF` (`widths`, `literal_digits`).
#[derive(Debug, PartialEq, Eq, Hash)]
struct NullIfFloat {
    signature: Signature,
}

impl ScalarUDFImpl for NullIfFloat {
    fn name(&self) -> &'static str {
        "nullif"
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, arg_types: &[DataType]) -> Result<DataType> {
        let Some(number) = arg_types.first() else {
            return internal_err!("NULLIF takes two arguments");
        };
        Ok(number.clone())
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let rows = args.number_rows;
        let [number, float] = args.args.as_slice() else {
            return internal_err!("NULLIF takes two arguments");
        };
        let number = number.to_array(rows)?;
        let as_float = arrow::compute::cast(&number, &DataType::Float64)?;
        // Adding zero turns -0.0, which the comparison tells apart, into 0.0.
        let float = float.to_array(rows)?;
        let float = arrow::compute::cast(&float, &DataType::Float64)?;
        let float: Float64Array = float.as_primitive::<Float64Type>().unary(|v| v + 0.0);
        let equal = arrow::compute::kernels::cmp::eq(&as_float, &float)?;
        Ok(ColumnarValue::Array(arrow::compute::nullif(
            &number, &equal,
        )?))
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
