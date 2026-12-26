//! `TO_NUMBER`, `TO_DECIMAL`, `TO_NUMERIC`, `TO_DOUBLE` and their `TRY_`
//! forms.
//!
//! With a format, a text is read by [`crate::number_format`]. Without one,
//! each is the cast to `NUMBER(p,s)` or `FLOAT`, so a value is read, rounded
//! and refused as a cast does it. What a function adds is the types it takes
//! and the checks of its precision and scale (recorded on Snowflake
//! 2026-12-26, `recorded_calls/conversions.txt`).

use crate::typing::TypeOf as _;
use arrow::datatypes::DataType;
use datafusion::common::{DFSchema, ScalarValue, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawScalarExpr};
use datafusion::logical_expr::{
    Cast, ColumnarValue, Expr, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, TryCast,
    TypeSignature, Volatility,
};
use snowmock_core::SfError;

use crate::variant::Kind;
use crate::{args, iff, mixed_bytes, number_format};

/// The names; each also has a `try_` form.
const NAMES: [&str; 4] = ["to_number", "to_decimal", "to_numeric", "to_double"];

/// The names, for [`Planner`] to replace.
pub(crate) fn functions() -> impl Iterator<Item = ScalarUDF> {
    let names = NAMES
        .into_iter()
        .flat_map(|n| [n.to_string(), format!("try_{n}")]);
    names.map(|name| {
        ScalarUDF::from(Named {
            name,
            // The planner checks the arguments, so they fail with Snowflake's codes.
            signature: Signature::one_of(
                vec![TypeSignature::Nullary, TypeSignature::VariadicAny],
                Volatility::Immutable,
            ),
        })
    })
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Named {
    name: String,
    signature: Signature,
}

impl ScalarUDFImpl for Named {
    fn name(&self) -> &str {
        &self.name
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        Ok(if self.name.ends_with("double") {
            DataType::Float64
        } else {
            DataType::Decimal128(38, 0)
        })
    }

    fn invoke_with_args(&self, _: ScalarFunctionArgs) -> Result<ColumnarValue> {
        internal_err!("{} is planned as a cast", self.name)
    }
}

#[derive(Debug)]
pub(crate) struct Planner;

impl ExprPlanner for Planner {
    fn plan_scalar(
        &self,
        expr: RawScalarExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawScalarExpr>> {
        let name = expr.func.name();
        let base = name.strip_prefix("try_").unwrap_or(name);
        if !NAMES.contains(&base) {
            return Ok(PlannerResult::Original(expr));
        }
        let call = Call {
            try_: base.len() < name.len(),
            written: name.to_ascii_uppercase(),
            base: base.to_ascii_uppercase(),
            double: base == "to_double",
        };
        Ok(PlannerResult::Planned(call.plan(expr.args, schema)?))
    }
}

/// A call of one of the functions.
struct Call {
    try_: bool,
    /// The name as called, `TRY_TO_DECIMAL`.
    written: String,
    /// The name without `TRY_`, which most messages have.
    base: String,
    double: bool,
}

impl Call {
    fn plan(&self, mut args: Vec<Expr>, schema: &DFSchema) -> Result<Expr> {
        let got = args.len();
        if got == 0 {
            return Err(sf(args::arity(&self.written, 1, 0)));
        }
        // A string as the second argument is a format.
        let format = got > 1 && args[1].type_of(schema)?.is_string();
        let most = match (self.double, format) {
            (true, _) => 2,
            (false, true) => 4,
            (false, false) => 3,
        };
        if got > most {
            if !self.double && !format {
                return Err(sf(unexpected(&self.base, &args[most], most)));
            }
            return Err(sf(args::arity(&self.written, most, got)));
        }
        if format || (self.double && got == 2) {
            return self.formatted(args, schema);
        }
        let to = self.target(&args, 0, schema)?;
        args.truncate(1);
        let Some(value) = args.pop() else {
            return internal_err!("{} takes a value", self.written);
        };
        self.convert(value, to, schema)
    }

    /// The call with a format as its second argument.
    fn formatted(&self, mut args: Vec<Expr>, schema: &DFSchema) -> Result<Expr> {
        let value = args.remove(0);
        let format = args.remove(0);
        let ty = value.type_of(schema)?;
        if !ty.is_string() {
            // `TO_DOUBLE` of a number takes no format.
            if self.double && ty.is_floating() {
                return Err(sf(args::arity(&self.written, 1, 2)));
            }
            let shown = match &value {
                Expr::Literal(v, _) if v.is_null() => "null".to_string(),
                value => mixed_bytes::written(value),
            };
            let message = format!("argument needs to be a string: '{shown}'");
            return Err(sf(compilation("001045", &message)));
        }
        let format_type = format.type_of(schema)?;
        if !(format_type.is_string() || format_type == DataType::Null) {
            let message = "argument 2 to function TO_DOUBLE needs to be a string";
            return Err(sf(SfError::not_supported(message)));
        }
        // The precision and scale follow the format.
        args.insert(0, value.clone());
        let to = self.target(&args, 1, schema)?;
        Ok(number_format::call(value, format, &to, self.try_))
    }

    /// The type that the precision and scale ask for.
    /// `skipped` arguments stand before the precision in the call as written.
    fn target(&self, args: &[Expr], skipped: usize, schema: &DFSchema) -> Result<DataType> {
        if self.double {
            return Ok(DataType::Float64);
        }
        let precision = self.digits(args, 1, skipped, schema)?.unwrap_or(38);
        if !(0..=38).contains(&precision) {
            let message = format!(
                "Invalid number precision {precision} in cast function '{}', must be between 1 \
                 and 38.",
                self.base
            );
            return Err(sf(SfError::new("001854", "22023", message)));
        }
        let scale = self.digits(args, 2, skipped, schema)?.unwrap_or(0);
        let most = precision.min(37);
        if !(0..=most).contains(&scale) {
            let message = format!(
                "Invalid number scale {scale} in cast function '{}', must be between 0 and {most}.",
                self.base
            );
            return Err(sf(SfError::new("001855", "22023", message)));
        }
        if precision == 0 {
            let what = format!("{} with a precision of 0", self.written);
            return Err(sf(SfError::not_supported(what)));
        }
        let precision = u8::try_from(precision).unwrap_or(38);
        let scale = i8::try_from(scale).unwrap_or_default();
        Ok(DataType::Decimal128(precision, scale))
    }

    /// The constant whole number at `place`, if there is one there.
    fn digits(
        &self,
        args: &[Expr],
        place: usize,
        skipped: usize,
        schema: &DFSchema,
    ) -> Result<Option<i64>> {
        let Some(arg) = args.get(place) else {
            return Ok(None);
        };
        let argument = format!(
            "argument {} to function {} needs to be",
            place + skipped + 1,
            self.base
        );
        let (value, negative) = match arg {
            Expr::Literal(value, _) => (value, false),
            Expr::Negative(inner) => match inner.as_ref() {
                Expr::Literal(value, _) => (value, true),
                _ => return Err(sf(not_constant(&argument, arg))),
            },
            _ => return Err(sf(not_constant(&argument, arg))),
        };
        // `3.0` is 3.
        let whole = value
            .cast_to(&DataType::Int64)
            .ok()
            .filter(|_| value.data_type().is_numeric())
            .filter(|cast| {
                cast.cast_to(&value.data_type())
                    .is_ok_and(|back| back == *value)
            });
        if let Some(ScalarValue::Int64(Some(whole))) = whole {
            return Ok(Some(if negative { -whole } else { whole }));
        }
        let found = match value.try_as_str() {
            Some(Some(text)) => format!("''{text}''"),
            _ if value.is_null() || arg.type_of(schema)? == DataType::Null => "'null'".to_string(),
            _ => format!("'{}'", mixed_bytes::written(arg).to_ascii_lowercase()),
        };
        let message = format!("{argument} an integer, found: {found}");
        Err(sf(compilation("001016", &message)))
    }

    /// The cast of `value` to `to` that the call is.
    fn convert(&self, value: Expr, to: DataType, schema: &DFSchema) -> Result<Expr> {
        let from = value.type_of(schema)?;
        let number =
            from.is_integer() || from.is_floating() || matches!(from, DataType::Decimal128(..));
        // A value in a struct is a `VARIANT`, `OBJECT` or `ARRAY`.
        let semi = Kind::of(&from);
        let takes = from.is_string()
            || from == DataType::Null
            || number
            || semi == Some(Kind::Variant)
            || (from == DataType::Boolean && !self.double);
        if !takes {
            let parameter = if self.double {
                "TO_DOUBLE"
            } else if self.try_ {
                "TO_NUMBER"
            } else {
                &self.base
            };
            let message = format!(
                "invalid type [{}({})] for parameter '{parameter}'",
                self.written,
                mixed_bytes::written(&value).to_ascii_uppercase()
            );
            return Err(sf(compilation("001007", &message)));
        }
        if !self.try_ {
            // The engine casts no boolean to a `NUMBER` directly.
            let value = if from == DataType::Boolean {
                Expr::Cast(Cast::new(Box::new(value), DataType::Int8))
            } else {
                value
            };
            return Ok(Expr::Cast(Cast::new(Box::new(value), to)));
        }
        if from.is_string() {
            return Ok(Expr::TryCast(TryCast::new(Box::new(value), to)));
        }
        // Another type only where there is nothing to convert.
        if from == to {
            return Ok(value);
        }
        let from = iff::type_name(&value, schema)?;
        let to = match to {
            DataType::Decimal128(p, s) => format!("NUMBER({p},{s})"),
            _ => "FLOAT".to_string(),
        };
        let message =
            format!("Function TRY_CAST cannot be used with arguments of types {from} and {to}");
        Err(sf(compilation("001065", &message)))
    }
}

fn compilation(code: &str, message: &str) -> SfError {
    let message = format!("SQL compilation error:\n{message}");
    SfError::new(code, "22023", message)
}

fn not_constant(argument: &str, arg: &Expr) -> SfError {
    let found = mixed_bytes::written(arg);
    compilation("001015", &format!("{argument} constant, found '{found}'"))
}

/// `000937`: an argument after the scale.
fn unexpected(name: &str, arg: &Expr, place: usize) -> SfError {
    let message = format!(
        "SQL compilation error: error line 0 at position 0\ninvalid argument for function \
         [{name}] unexpected argument [{}] at position {place},",
        mixed_bytes::written(arg)
    );
    SfError::new("000937", "22023", message)
}

fn sf(error: SfError) -> DataFusionError {
    DataFusionError::External(Box::new(error))
}
