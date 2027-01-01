//! `IFF(condition, a, b)`, planned as `CASE WHEN condition THEN a ELSE b END`.
//!
//! Snowflake's `IFF` is a short form of that `CASE`: a NULL condition takes
//! `b`, and only the branch taken is evaluated, so `IFF(x = 0, NULL, y / x)`
//! never divides by zero. An engine function would evaluate both branches,
//! so `iff` is registered only so the planner finds it, and [`Planner`]
//! replaces each call with a `CASE` while the query is planned.
//!
//! The result type, recorded on Snowflake (#150), is the branches' common
//! type:
//!
//! - two numbers: `NUMBER(p,s)` with the larger scale and the larger number of
//!   digits before the point, at most 38 digits in all (`IFF(c, 1, 1.5)` is
//!   `NUMBER(2,1)`, an `INT` and a `NUMBER(10,2)` give `NUMBER(38,2)`);
//! - two strings: `VARCHAR` of the longer length; a string and `NULL` give
//!   `VARCHAR(134217728)`, two `NULL`s `VARCHAR(0)`;
//! - two binary values: `BINARY` of the longer length;
//! - otherwise a `NULL` branch takes the other's type.
//!
//! Each number branch is cast to the result type, and a string or binary
//! result is wrapped in a sized cast ([`crate::sized`]) that carries its
//! length. Other types are left to the engine's `CASE`, which finds a common
//! type itself; its result gets its branches' widest length or scale by the
//! same rules, such as the larger scale of two `TIME` or `TIMESTAMP_LTZ`
//! branches ([`crate::widths`], recorded in #177).
//!
//! The result may be NULL when either branch may, even where the condition
//! rules that out: `IFF(x IS NOT NULL, x, 0)` is nullable on Snowflake. The
//! engine works out such cases for a `CASE`, so the condition is passed
//! through `snowmock_iff_condition`, which returns it unchanged and which the
//! engine can't see into.
//!
//! The condition must be BOOLEAN (or an untyped `NULL`); anything else fails
//! with `001044`. Too few arguments fail with `000938`, too many with
//! `000939`.

use crate::typing::TypeOf as _;
use std::sync::Arc;

use arrow::datatypes::DataType;
use datafusion::common::{DFSchema, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::expr::Case;
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawScalarExpr};
use datafusion::logical_expr::{
    ColumnarValue, Expr, ExprSchemable, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    TypeSignature, Volatility, cast, lit,
};
use snowmock_core::SfError;

use crate::arith::{Fixed, MAX_PRECISION, Operand, operand};
use crate::bitwise;
use crate::coerce;
use crate::comparisons;
use crate::ltz;
use crate::mixed_texts;
use crate::widths::{self, Rule, Width};
use crate::{format_funcs, literal, sized};

/// The engine name of `IFF`.
pub(crate) const NAME: &str = "iff";

/// The functions to register in every engine session.
pub(crate) fn functions() -> Vec<ScalarUDF> {
    vec![ScalarUDF::from(Iff::new())]
}

/// The name of the function the condition is passed through.
pub(crate) const CONDITION: &str = "snowmock_iff_condition";

/// What a branch contributes to the result type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Branch {
    /// An untyped `NULL`.
    Null,
    /// A fixed-point number.
    Number(Fixed),
    /// Text, with its length when known.
    Text(Option<usize>),
    /// Bytes, with their length when known.
    Binary(Option<usize>),
    /// Anything else, typed by the engine.
    Other,
}

/// How the planned `CASE` is typed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Typing {
    /// Both branches cast to `NUMBER(p,s)`.
    Number(Fixed),
    /// Text of this length.
    Text(usize),
    /// Bytes of this length.
    Binary(usize),
    /// The engine's own type.
    Engine,
}

/// What `expr` contributes to an `IFF`'s type.
pub(crate) fn branch(expr: &Expr, schema: &DFSchema) -> Result<Branch> {
    match operand(expr, schema) {
        Some(Operand::Null) => return Ok(Branch::Null),
        Some(Operand::Number(f)) => return Ok(Branch::Number(f)),
        None => {}
    }
    let (_, field) = expr.to_field(schema)?;
    let length = match expr {
        Expr::Literal(value, _) => literal::length(value),
        _ => field
            .metadata()
            .get(sized::LENGTH)
            .and_then(|n| n.parse().ok()),
    };
    Ok(match field.data_type() {
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => Branch::Text(length),
        DataType::Binary | DataType::LargeBinary | DataType::BinaryView => Branch::Binary(length),
        _ => Branch::Other,
    })
}

/// The result type of `IFF(_, a, b)`.
fn result_type(a: Branch, b: Branch) -> Typing {
    use Branch as B;
    match (a, b) {
        (B::Number(x), B::Number(y)) => Typing::Number(common(x, y)),
        (B::Number(x), B::Null) | (B::Null, B::Number(x)) => Typing::Number(x),
        (B::Null, B::Null) => Typing::Text(0),
        (B::Text(_), B::Null) | (B::Null, B::Text(_)) => {
            Typing::Text(usize::try_from(snowmock_sql::CAST_VARCHAR_LENGTH).unwrap_or(usize::MAX))
        }
        (B::Text(Some(x)), B::Text(Some(y))) => Typing::Text(x.max(y)),
        (B::Binary(Some(x)), B::Binary(Some(y))) => Typing::Binary(x.max(y)),
        (B::Binary(Some(x)), B::Null) | (B::Null, B::Binary(Some(x))) => Typing::Binary(x),
        _ => Typing::Engine,
    }
}

/// The type both of two numbers fit: the larger scale and the larger number
/// of digits before the point, with the scale kept when that passes 38 digits.
pub(crate) fn common((p1, s1): Fixed, (p2, s2): Fixed) -> Fixed {
    let lead = p1.saturating_sub(s1).max(p2.saturating_sub(s2));
    let scale = s1.max(s2);
    (
        lead.saturating_add(scale).clamp(1, MAX_PRECISION),
        scale.min(MAX_PRECISION),
    )
}

/// Plans `iff(condition, a, b)` as a `CASE` (see the module docs).
#[derive(Debug)]
pub(crate) struct Planner {
    condition: Arc<ScalarUDF>,
    varchar: Arc<ScalarUDF>,
    binary: Arc<ScalarUDF>,
    width: Arc<ScalarUDF>,
    time_zone: String,
}

impl Planner {
    pub(crate) fn new(time_zone: &str) -> Self {
        Self {
            time_zone: time_zone.to_string(),
            condition: Arc::new(ScalarUDF::from(Condition::new())),
            varchar: Arc::new(sized::varchar_cast()),
            binary: Arc::new(sized::binary_cast()),
            width: Arc::new(widths::tag_function()),
        }
    }
}

impl ExprPlanner for Planner {
    fn plan_scalar(
        &self,
        expr: RawScalarExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawScalarExpr>> {
        if expr.func.name() != NAME {
            return Ok(PlannerResult::Original(expr));
        }
        let [condition, a, b] =
            <[Expr; 3]>::try_from(expr.args).map_err(|args| sf(arity_error(args.len())))?;
        if !matches!(
            condition.type_of(schema)?,
            DataType::Boolean | DataType::Null
        ) {
            return Err(sf(argument_error(&[&condition, &a, &b], schema)?));
        }
        comparisons::dated_numbers([&a, &b], schema)?;
        let (mut a, mut b) = (a, b);
        mixed_texts::convert(&mut [&mut a, &mut b], schema, &self.width, &self.time_zone)?;
        let result = result_type(branch(&a, schema)?, branch(&b, schema)?);
        let width = widths::widest(
            &[Width::of_expr(&a, schema)?, Width::of_expr(&b, schema)?],
            Rule::Conditional,
        );
        let floats = coerce::float_meets_number(&[a.type_of(schema)?, b.type_of(schema)?]);
        let (a, b) = match result {
            _ if floats => (cast(a, DataType::Float64), cast(b, DataType::Float64)),
            Typing::Number((p, s)) => {
                let ty = DataType::Decimal128(p, i8::try_from(s).unwrap_or(0));
                (
                    bitwise::common_cast(a, ty.clone(), schema)?,
                    bitwise::common_cast(b, ty, schema)?,
                )
            }
            _ => {
                // The scale is known, so each can have the type of the result.
                ltz::meet(&mut [&mut a, &mut b], schema, &self.time_zone)?;
                (a, b)
            }
        };
        let case = Expr::Case(Case::new(
            None,
            vec![(Box::new(self.condition.call(vec![condition])), Box::new(a))],
            Some(Box::new(b)),
        ));
        let sized = |udf: &Arc<ScalarUDF>, length: usize, try_: Expr| {
            udf.call(vec![
                case.clone(),
                lit(i64::try_from(length).unwrap_or(i64::MAX)),
                try_,
            ])
        };
        Ok(PlannerResult::Planned(match result {
            Typing::Text(length) => sized(&self.varchar, length, lit(sized::SIZES_A_RESULT)),
            Typing::Binary(length) => sized(&self.binary, length, lit(false)),
            Typing::Number(_) => case,
            Typing::Engine => format_funcs::tag(&self.width, case, width),
        }))
    }
}

pub(crate) fn sf(e: SfError) -> DataFusionError {
    DataFusionError::External(Box::new(e))
}

/// A call with other than three arguments.
fn arity_error(got: usize) -> SfError {
    if got < 3 {
        SfError::new(
            "000938",
            "22023",
            format!(
                "SQL compilation error: error line 0 at position 0\nnot enough arguments for function [IFF], expected 3, got {got}"
            ),
        )
    } else {
        SfError::new(
            "000939",
            "22023",
            format!(
                "SQL compilation error: error line 0 at position 0\ntoo many arguments for function [IFF] expected 3, got {got}"
            ),
        )
    }
}

/// A condition that isn't BOOLEAN. The message lists each argument's type.
fn argument_error(args: &[&Expr], schema: &DFSchema) -> Result<SfError> {
    let types = args
        .iter()
        .map(|e| type_name(e, schema))
        .collect::<Result<Vec<_>>>()?;
    Ok(SfError::new(
        "001044",
        "42P13",
        format!(
            "SQL compilation error: error line 0 at position 0\nInvalid argument types for function 'IFF': ({})",
            types.join(", ")
        ),
    ))
}

/// The Snowflake type of `expr`, for a message.
pub(crate) fn type_name(expr: &Expr, schema: &DFSchema) -> Result<String> {
    Ok(match branch(expr, schema)? {
        Branch::Null => "NULL".to_string(),
        Branch::Number((p, s)) => format!("NUMBER({p},{s})"),
        Branch::Text(Some(n)) => format!("VARCHAR({n})"),
        Branch::Binary(Some(n)) => format!("BINARY({n})"),
        Branch::Text(None) | Branch::Binary(None) | Branch::Other => {
            let ty = expr.type_of(schema)?;
            crate::sf_type_of(&ty).map_or_else(|_| ty.to_string(), |t| t.to_string())
        }
    })
}

/// `iff` as the planner finds it; [`Planner`] replaces every call.
#[derive(Debug, PartialEq, Eq, Hash)]
struct Iff {
    signature: Signature,
}

impl Iff {
    fn new() -> Self {
        Self {
            // The planner checks the arguments, so they fail with Snowflake's codes.
            signature: Signature::one_of(
                vec![TypeSignature::Nullary, TypeSignature::VariadicAny],
                Volatility::Immutable,
            ),
        }
    }
}

impl ScalarUDFImpl for Iff {
    fn name(&self) -> &str {
        NAME
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        internal_err!("iff is planned as CASE")
    }

    fn invoke_with_args(&self, _args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        internal_err!("iff is planned as CASE")
    }
}

/// `snowmock_iff_condition(c)`: `c`, as a BOOLEAN (see the module docs).
#[derive(Debug, PartialEq, Eq, Hash)]
struct Condition {
    signature: Signature,
}

impl Condition {
    fn new() -> Self {
        Self {
            signature: Signature::any(1, Volatility::Immutable),
        }
    }
}

impl ScalarUDFImpl for Condition {
    fn name(&self) -> &str {
        CONDITION
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        Ok(DataType::Boolean)
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let [condition] = args.args.as_slice() else {
            return internal_err!("{CONDITION} takes one argument");
        };
        condition.cast_to(&DataType::Boolean, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn branches_take_snowflakes_common_type() {
        // Recorded on Snowflake (#150).
        use Branch as B;
        let cases = [
            (B::Number((1, 0)), B::Number((1, 0)), Typing::Number((1, 0))),
            (B::Number((1, 0)), B::Number((2, 1)), Typing::Number((2, 1))),
            (B::Number((1, 0)), B::Number((5, 2)), Typing::Number((5, 2))),
            (
                B::Number((38, 0)),
                B::Number((10, 2)),
                Typing::Number((38, 2)),
            ),
            (
                B::Number((38, 0)),
                B::Number((2, 1)),
                Typing::Number((38, 1)),
            ),
            (B::Null, B::Number((10, 3)), Typing::Number((10, 3))),
            (B::Number((1, 0)), B::Null, Typing::Number((1, 0))),
            (B::Null, B::Null, Typing::Text(0)),
            (B::Text(Some(1)), B::Text(Some(3)), Typing::Text(3)),
            (B::Text(Some(1)), B::Null, Typing::Text(134_217_728)),
            (B::Null, B::Text(None), Typing::Text(134_217_728)),
            (B::Text(None), B::Text(Some(1)), Typing::Engine),
            (B::Binary(Some(1)), B::Binary(Some(3)), Typing::Binary(3)),
            (B::Binary(Some(1)), B::Null, Typing::Binary(1)),
            (B::Binary(None), B::Null, Typing::Engine),
            (B::Number((1, 0)), B::Other, Typing::Engine),
            (B::Text(Some(1)), B::Number((1, 0)), Typing::Engine),
        ];
        for (a, b, want) in cases {
            assert_eq!(result_type(a, b), want, "{a:?}, {b:?}");
        }
    }

    #[test]
    fn arity_errors_follow_snowflake() {
        assert_eq!(arity_error(2).code, "000938");
        assert_eq!(arity_error(0).code, "000938");
        assert_eq!(arity_error(4).code, "000939");
    }
}
