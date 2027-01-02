//! Integer arguments of the engine's functions: a count, position or scale.
//!
//! Snowflake takes any number where a function needs an integer
//! (`SUBSTR(s, a)` over an `INT` column, `LPAD(s, 2.5, 'x')`) and rounds it
//! half away from zero, as a cast to `INT` does. The engine's functions take a
//! 64-bit integer there and reject a `DECIMAL`, which is how the engine holds
//! every `NUMBER`, `INT` columns included.
//!
//! [`Planner`] wraps each such argument in an engine function that rounds a
//! fixed-point value and passes it on as a 64-bit integer. Integer values go
//! through it too, so that a value out of range fails the same way whatever
//! its type. Other types pass through unchanged and fail, or not, as before.
//! A constant argument (`2`, `2.5`, `2::NUMBER`) is converted while the query
//! is planned instead, so the function still sees a literal: the engine's
//! `round` takes its result scale from a literal scale.
//!
//! What a value out of range does depends on the function (recorded on
//! Snowflake, #156):
//!
//! - `SUBSTR`, `LEFT`, `RIGHT` and `CHR` take any value: a position past the
//!   end gives an empty string or the whole string, so a value past the 64-bit
//!   range is clamped to it (to `i64::MIN + 1` below, which the engine's
//!   `substr` can still make 0-based).
//! - `LPAD`, `RPAD`, `ROUND`, `TRUNC` and `SPLIT_PART` need a 32-bit value: a
//!   value past 64 bits fails with `100038` (not recognized), one past 32 bits
//!   with `100039` (out of range).
//! - `REGEXP_COUNT` and `REGEXP_INSTR` take 64 bits: a value past them fails
//!   with `100038`.
//! - `REPEAT` fails with `100046` when the count is past 32 bits.
//!
//! Negative and zero values follow Snowflake, not the engine's
//! PostgreSQL-style rules (recorded on Snowflake, #182):
//!
//! - A `SUBSTR` position of 0 is 1, and a negative one counts from the end:
//!   `SUBSTR('abcd', -2)` is `'cd'`, and one before the start gives `''`.
//!   [`substr_start_arg`] works it out from each row's length.
//! - A negative `SUBSTR` length, or `LEFT` or `RIGHT` count, is 0, which
//!   gives `''` ([`Range::Length`]).
//!
//! `REPEAT`, `LPAD` and `RPAD` fail with `100078` when their result would be
//! longer than 134217728 characters, Snowflake's longest string (recorded on
//! Snowflake, #184). [`check_result_length`] checks each row's count before the
//! function builds the string; the engine itself goes up to 2 GB.
//!
//! A `FLOAT` and a string are read the same way (recorded on Snowflake, #183):
//! a `FLOAT` that doesn't fit 18 digits (9 for the 32-bit functions) fails with
//! `100046`, and a string that isn't a number, or is past 64 bits, with
//! `100038`. `REPEAT`'s count is read with its string ([`Step::Repeat`]),
//! because its `100046` message shows the product of the two.
//!
//! `REPEAT` with a count that isn't whole makes a result as long as the count
//! times the string's length, rounded half up (recorded on Snowflake, #237):
//! [`repeat_to`] builds it, as the engine repeats only whole counts.
//! A `ROUND` or `TRUNC` scale of -38 or below fails with `100050`
//! ([`Range::Scale`]).
//!
//! `REGEXP_COUNT` and `REGEXP_INSTR` fail with `100050` for a position or
//! occurrence below 1, and `CHR` with `100062` for a code that isn't a Unicode
//! scalar value. `SPLIT_PART`'s constant index (`001016`) and a literal
//! `ROUND` or `TRUNC` scale (`001040`) are checked when the call is planned.
//!
//! The functions and argument positions are listed in [`integer_args`].

use crate::literal_digits;
use crate::typing::TypeOf as _;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Arc;

use crate::args::Texts;
use crate::argument_types::unread;
use crate::byte_funcs;
use crate::cast::numeric_not_recognized;
use crate::half_even::{self, Mode};
use crate::week::arity_error;
use arrow::array::{Array, ArrayRef, AsArray, Float64Array, Int64Array, StringBuilder};
use arrow::datatypes::{DataType, Decimal128Type, Field, FieldRef, Float64Type};
use datafusion::common::tree_node::{TreeNode, TreeNodeRecursion};
use datafusion::common::{DFSchema, ScalarValue, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::expr::ScalarFunction;
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawScalarExpr};
use datafusion::logical_expr::{
    Cast, ColumnarValue, Expr, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl,
    Signature, Volatility, lit,
};
use datafusion::optimizer::simplify_expressions::{ExprSimplifier, SimplifyContext};
use snowmock_core::SfError;

/// What a value outside the range a function takes does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Range {
    /// Any value: one past 64 bits is clamped to the nearest 64-bit value.
    Any,
    /// A length: as [`Range::Any`], and a negative value is 0.
    Length,
    /// 64 bits: `100038` past them.
    Int64,
    /// 32 bits: `100038` past 64 bits, `100039` past 32.
    Int32,
    /// `ROUND` and `TRUNC`'s scale: as [`Range::Int32`], and `100050` at -38
    /// or below.
    Scale,
    /// `SPLIT_PART`'s index: as [`Range::Int32`], 0 is 1, and its result type is
    /// nullable.
    Part,
    /// A regular expression's position or occurrence: as [`Range::Int64`]. It has
    /// a function of its own, which [`crate::guard`] doesn't evaluate early.
    Position,
    /// `CHR`'s code: `100062` unless it is a Unicode scalar value.
    Code,
}

const RANGES: [Range; 8] = [
    Range::Any,
    Range::Length,
    Range::Int64,
    Range::Int32,
    Range::Scale,
    Range::Part,
    Range::Position,
    Range::Code,
];

impl Range {
    /// Whether the function takes 32 bits, which is also what a `FLOAT`
    /// argument is limited to (9 digits, not 64 bits' 18).
    fn is_32_bit(self) -> bool {
        matches!(self, Self::Int32 | Self::Scale | Self::Part)
    }
}

/// The smallest value [`Range::Any`] passes on.
const MIN_ANY: i64 = i64::MIN + 1;

/// The integer argument positions of an engine function, by its engine name.
/// `REPEAT`'s count is read with its string ([`Step::Repeat`]).
fn integer_args(name: &str) -> Option<&'static [(usize, Range)]> {
    Some(match name {
        "left" | "right" => &[(1, Range::Length)],
        "chr" => &[(0, Range::Code)],
        // `FACTORIAL(2.5)` is 3! (recorded on Snowflake 2026-12-23).
        "factorial" => &[(0, Range::Int32)],
        // [`crate::regexp`] checks the positions and occurrences: that depends
        // on which of the other arguments are NULL.
        "regexp_instr" => &[
            (2, Range::Position),
            (3, Range::Position),
            (4, Range::Any),
            (6, Range::Any),
        ],
        "regexp_replace" => &[(3, Range::Position), (4, Range::Position)],
        "regexp_substr" | "regexp_substr_all" => {
            &[(2, Range::Position), (3, Range::Position), (5, Range::Any)]
        }
        "regexp_count" => &[(2, Range::Position)],
        "editdistance" => &[(2, Range::Int64)],
        "position" => &[(2, Range::Any)],
        "lpad" | "rpad" => &[(1, Range::Int32)],
        "round" | "trunc" => &[(1, Range::Scale)],
        "split_part" => &[(2, Range::Part)],
        "repeat" => &[],
        _ => return None,
    })
}

/// Wraps a function's integer arguments (see the module docs).
#[derive(Debug)]
pub(crate) struct Planner {
    udfs: HashMap<Range, Arc<ScalarUDF>>,
}

impl Planner {
    pub(crate) fn new() -> Self {
        Self {
            udfs: RANGES
                .into_iter()
                .map(|range| (range, Arc::new(ScalarUDF::from(IntegerArg::new(range)))))
                .collect(),
        }
    }

    fn wrap(&self, args: Vec<Expr>, positions: &[(usize, Range)]) -> Result<Vec<Expr>> {
        args.into_iter()
            .enumerate()
            .map(|(i, arg)| {
                let Some(&(_, range)) = positions.iter().find(|(p, _)| *p == i) else {
                    return Ok(arg);
                };
                if let Some(value) = constant_number(&arg) {
                    let out = IntegerArg::new(range).to_int64(&value.to_array()?, false)?;
                    return Ok(lit(ScalarValue::try_from_array(&out, 0)?));
                }
                let Some(udf) = self.udfs.get(&range) else {
                    return internal_err!("no integer argument function for {range:?}");
                };
                Ok(udf.call(vec![arg]))
            })
            .collect()
    }

    /// `amount` rounded to a whole number of 64 bits, or else of 32.
    pub(crate) fn whole(&self, amount: Expr, wide: bool) -> Result<Expr> {
        let range = if wide { Range::Int64 } else { Range::Int32 };
        Ok(self.wrap(vec![amount], &[(0, range)])?.remove(0))
    }

    /// For `INSERT(s, position, length, new)`: how many characters come before
    /// the new ones, and the position of the first one after them, as `SUBSTR`
    /// takes it. The sums are rounded, not the arguments.
    pub(crate) fn around(
        &self,
        position: &Expr,
        length: &Expr,
        schema: &DFSchema,
    ) -> Result<(Expr, Expr)> {
        let number = |e: &Expr| -> Result<Expr> {
            Ok(if is_text(&e.type_of(schema)?) {
                self.wrap(vec![e.clone()], &[(0, Range::Any)])?.remove(0)
            } else {
                e.clone()
            })
        };
        // With room for the sum of two of the largest integers.
        let wide = |e: Expr| -> Result<Expr> {
            let ty = e.type_of(schema)?;
            Ok(if ty.is_integer() || ty.is_null() {
                let ty = DataType::Decimal128(38, 0);
                Expr::Cast(datafusion::logical_expr::Cast::new(Box::new(e), ty))
            } else {
                e
            })
        };
        let (position, length) = (wide(number(position)?)?, wide(number(length)?)?);
        let before = position.clone() - lit(1_i64);
        let after = position + length;
        let before = self.wrap(vec![before], &[(0, Range::Length)])?.remove(0);
        let after = self.wrap(vec![after], &[(0, Range::Any)])?.remove(0);
        Ok((before, after))
    }

    /// `SUBSTR(s, position [, length])`'s arguments: the length as a
    /// [`Range::Length`], and the position as Snowflake reads it. A constant
    /// position of 0 becomes 1 here; one that may be negative needs each
    /// row's string, so the call needs [`Step::SubstrStart`].
    fn substr(&self, args: Vec<Expr>) -> Result<(Vec<Expr>, Option<Step>)> {
        let mut args = self.wrap(args, &[(1, Range::Any), (2, Range::Length)])?;
        let step = match args.get_mut(1) {
            None | Some(Expr::Literal(ScalarValue::Int64(None) | ScalarValue::Null, _)) => None,
            Some(Expr::Literal(ScalarValue::Int64(Some(p)), _)) if *p > 0 => None,
            Some(position @ Expr::Literal(ScalarValue::Int64(Some(0)), _)) => {
                *position = lit(1_i64);
                None
            }
            Some(_) => Some(Step::SubstrStart),
        };
        Ok((args, step))
    }
}

/// Whether an `LPAD` or `RPAD` call needs its count checked against the
/// longest string (see [`Step::ResultLength`]). A constant count up to the
/// longest string can't be too long.
fn result_length_step(args: &[Expr]) -> Option<Step> {
    let fits = match args.get(1)? {
        Expr::Literal(ScalarValue::Int64(None) | ScalarValue::Null, _) => true,
        Expr::Literal(ScalarValue::Int64(Some(n)), _) => *n <= i64::from(MAX_STRING),
        _ => false,
    };
    (!fits).then_some(Step::ResultLength(Grow::Pad))
}

/// A number, rounded to a 64-bit integer.
pub(crate) fn rounded(value: &ScalarValue) -> Result<ScalarValue> {
    let out = IntegerArg::new(Range::Int64).to_int64(&value.to_array()?, false)?;
    ScalarValue::try_from_array(&out, 0)
}

/// The value of `expr` if it is a constant number.
///
/// A constant is converted while the query is planned, so the function sees
/// a literal: `round` types its result by a literal scale, and by the input's
/// scale otherwise.
pub(crate) fn constant_number(expr: &Expr) -> Option<ScalarValue> {
    constant_value(expr).filter(|value| is_number(&value.data_type()))
}

/// The constant number `expr`, rounded, as a 64-bit integer.
pub(crate) fn constant_integer(expr: &Expr) -> Result<Option<ScalarValue>> {
    let Some(value) = constant_number(expr) else {
        return Ok(None);
    };
    let out = IntegerArg::new(Range::Int64).to_int64(&value.to_array()?, false)?;
    ScalarValue::try_from_array(&out, 0).map(Some)
}

/// The value of `expr` if it is a constant.
pub(crate) fn constant_value(expr: &Expr) -> Option<ScalarValue> {
    // As it was written: a literal counted by its digits folds as before.
    let mut written = expr.clone();
    literal_digits::uncounted(&mut written).ok()?;
    let expr = &written;
    let folded = match expr {
        Expr::Literal(..) => expr.clone(),
        _ if expr.column_refs().is_empty() => {
            // Anything that doesn't fold (a bind, a failing cast) is left to
            // run with the query. So is a function whose argument still has to be
            // cast to a type that it takes, and panics on another: `SQRT(4)`.
            let simplifier = ExprSimplifier::new(SimplifyContext::default());
            let typed = simplifier.coerce(expr.clone(), &DFSchema::empty()).ok()?;
            let (before, after) = (argument_types(expr), argument_types(&typed));
            let constant = if before == after {
                expr.clone()
            } else if only_nulls_change(&before, &after) {
                typed
            } else {
                return None;
            };
            simplifier.simplify(constant).ok()?
        }
        _ => return None,
    };
    match folded {
        Expr::Literal(value, _) => Some(value),
        _ => None,
    }
}

/// The type of each argument of the functions in `expr` that is a literal or a
/// cast: what putting a cast around an argument, or into a literal, changes.
fn argument_types(expr: &Expr) -> Vec<Option<DataType>> {
    let mut types = Vec::new();
    let walked = expr.apply(|e| {
        if let Expr::ScalarFunction(call) = e {
            types.extend(call.args.iter().map(|arg| match arg {
                Expr::Literal(value, _) => Some(value.data_type()),
                Expr::Cast(Cast { field, .. }) => Some(field.data_type().clone()),
                _ => None,
            }));
        }
        Ok(TreeNodeRecursion::Continue)
    });
    debug_assert!(walked.is_ok(), "nothing here fails");
    types
}

/// Whether a NULL without a type is all that has another one.
fn only_nulls_change(before: &[Option<DataType>], after: &[Option<DataType>]) -> bool {
    let mut pairs = before.iter().zip(after);
    before.len() == after.len()
        && pairs.all(|(from, to)| from == to || *from == Some(DataType::Null))
}

impl ExprPlanner for Planner {
    fn plan_scalar(
        &self,
        mut expr: RawScalarExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawScalarExpr>> {
        if expr.func.name() == "round"
            && let Ok(args) = <&[Expr; 3]>::try_from(expr.args.as_slice())
        {
            let mode = half_even::mode(args, schema)?;
            if mode == Mode::Null {
                let null = crate::round_types::null_round(&expr.args[..2], schema)?;
                let null = unread(&expr.args, null);
                return Ok(PlannerResult::Planned(null));
            }
            expr.args.truncate(2);
            half_even::exact(&mut expr.args[0])?;
            return Ok(match self.plan_scalar(expr, schema)? {
                PlannerResult::Planned(rounded) if mode == Mode::ToEven => {
                    PlannerResult::Planned(half_even::to_even(rounded)?)
                }
                planned => planned,
            });
        }
        let step = if expr.func.name() == "substr" {
            let (args, step) = self.substr(expr.args)?;
            expr.args = args;
            step
        } else if let Some(positions) = integer_args(expr.func.name()) {
            let name = expr.func.name().to_string();
            // The scale as written decides the result type of `ROUND` and
            // `TRUNC`, before it is converted for the engine.
            let raw_scale = expr.args.get(1).cloned();
            match name.as_str() {
                "repeat" if expr.args.len() != 2 => {
                    return Err(arity_error("REPEAT", 2, expr.args.len()));
                }
                "round" if expr.args.len() > 3 => {
                    return Err(arity_error("ROUND", 3, expr.args.len()));
                }
                "trunc" if expr.args.len() > 2 => {
                    return Err(arity_error("TRUNC", 2, expr.args.len()));
                }
                "split_part" => check_split_part_index(&expr.args)?,
                "round" | "trunc" => check_scale(raw_scale.as_ref())?,
                _ => {}
            }
            if matches!(name.as_str(), "round" | "trunc")
                && let Some(planned) = real_places(&name, &expr.args, schema)?
            {
                return Ok(PlannerResult::Planned(planned));
            }
            // A `FLOAT` scale isn't an integer: the engine keeps it.
            let float_scale = matches!(name.as_str(), "round" | "trunc")
                && raw_scale
                    .as_ref()
                    .and_then(|s| s.type_of(schema).ok())
                    .is_some_and(|t| t.is_floating());
            expr.args = self.wrap(expr.args, positions)?;
            if matches!(name.as_str(), "round" | "trunc")
                && let Some(typed) =
                    crate::round_types::plan(&expr.func, &expr.args, raw_scale.as_ref(), schema)?
            {
                // A `FLOAT` scale gives a `FLOAT` (#218).
                let typed =
                    if float_scale && matches!(typed.type_of(schema)?, DataType::Decimal128(..)) {
                        Expr::Cast(datafusion::logical_expr::Cast::new(
                            Box::new(typed),
                            DataType::Float64,
                        ))
                    } else {
                        typed
                    };
                return Ok(PlannerResult::Planned(typed));
            }
            match name.as_str() {
                "repeat" => Some(Step::Repeat),
                "lpad" | "rpad" => result_length_step(&expr.args),
                _ => None,
            }
        } else {
            None
        };
        Ok(match step {
            Some(step) => PlannerResult::Planned(ReadOnce::call(expr.func, step, expr.args)),
            None => PlannerResult::Original(expr),
        })
    }

    /// `SUBSTR` and `SUBSTRING` are parsed as their own expression, which
    /// the engine's own planner turns into `substr`. This planner must come
    /// before it.
    fn plan_substring(&self, args: Vec<Expr>) -> Result<PlannerResult<Vec<Expr>>> {
        let (args, step) = self.substr(args)?;
        // Planned here with the nullability wrapper (#152): the engine's own
        // planner would call its `substr` directly.
        let substr = Arc::new(crate::null_args::wrap(
            Arc::new(crate::byte_funcs::substr()),
        ));
        Ok(PlannerResult::Planned(match step {
            Some(step) => ReadOnce::call(substr, step, args),
            None => substr.call(args),
        }))
    }
}

/// `ROUND(x, k)` or `TRUNC(x, k)` whose place is a real exponent, not a number
/// of places: `k` is a `FLOAT`, or `x` is one and `k` has a fraction
/// ([`RealPlaces`]). `None` for other calls, and for a value that is no number
/// or string, which the engine's function refuses.
fn real_places(name: &str, args: &[Expr], schema: &DFSchema) -> Result<Option<Expr>> {
    let [x, places] = args else {
        return Ok(None);
    };
    let (input, ty) = (x.type_of(schema)?, places.type_of(schema)?);
    let fraction = matches!(ty, DataType::Decimal128(_, s) if s > 0);
    // Two texts are two `FLOAT`s (recorded 2027-01-01 and 2027-01-02, #1716).
    let texts = input.is_string() && ty.is_string();
    if !(ty.is_floating() || input.is_floating() && fraction || texts)
        || !(input.is_numeric() || input.is_string())
    {
        return Ok(None);
    }
    let float = |e: &Expr| Expr::Cast(Cast::new(Box::new(e.clone()), DataType::Float64));
    let function = Arc::new(ScalarUDF::from(RealPlaces::new(name == "trunc")));
    Ok(Some(Expr::ScalarFunction(ScalarFunction::new_udf(
        function,
        vec![float(x), float(places)],
    ))))
}

/// `f(x * 10^k) / 10^k` as a `FLOAT`, `f` rounding half away from zero or
/// cutting: `NaN` where the power leaves the range of a double (recorded
/// 2026-12-19 and 2026-12-26, #251). One function, so that `k` is computed
/// once.
#[derive(Debug, PartialEq, Eq, Hash)]
struct RealPlaces {
    cut: bool,
    signature: Signature,
}

impl RealPlaces {
    fn new(cut: bool) -> Self {
        Self {
            cut,
            signature: Signature::exact(
                vec![DataType::Float64, DataType::Float64],
                Volatility::Immutable,
            ),
        }
    }
}

impl ScalarUDFImpl for RealPlaces {
    fn name(&self) -> &'static str {
        if self.cut {
            "snowmock_trunc_places"
        } else {
            "snowmock_round_places"
        }
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        Ok(DataType::Float64)
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let nullable = args.arg_fields.iter().any(|f| f.is_nullable());
        Ok(Arc::new(Field::new(
            self.name(),
            DataType::Float64,
            nullable,
        )))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let arrays = ColumnarValue::values_to_arrays(&args.args)?;
        let [x, places] = arrays.as_slice() else {
            return internal_err!("{} takes two arguments", self.name());
        };
        let cut = self.cut;
        let result: Float64Array = arrow::compute::binary(
            x.as_primitive::<Float64Type>(),
            places.as_primitive::<Float64Type>(),
            |x, places| {
                let power = 10_f64.powf(places);
                let scaled = x * power;
                let whole = if cut { scaled.trunc() } else { scaled.round() };
                whole / power
            },
        )?;
        Ok(ColumnarValue::Array(Arc::new(result)))
    }
}

/// `snowmock_int_arg(x)` (and its 32-bit and count forms): `x` rounded to a
/// 64-bit integer when it is a number, else `x` unchanged.
#[derive(Debug, PartialEq, Eq, Hash)]
struct IntegerArg {
    range: Range,
    signature: Signature,
}

impl IntegerArg {
    fn new(range: Range) -> Self {
        Self {
            range,
            signature: Signature::any(1, Volatility::Immutable),
        }
    }
}

/// Whether `ty` is a number or a string this rounds to a 64-bit integer.
fn is_number(ty: &DataType) -> bool {
    ty.is_integer() || ty.is_floating() || is_text(ty) || matches!(ty, DataType::Decimal128(..))
}

pub(crate) fn is_text(ty: &DataType) -> bool {
    matches!(
        ty,
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
    )
}

impl ScalarUDFImpl for IntegerArg {
    fn name(&self) -> &str {
        match self.range {
            Range::Any => "snowmock_int_arg",
            Range::Length => "snowmock_length_arg",
            Range::Int64 => "snowmock_int64_arg",
            Range::Int32 => "snowmock_int32_arg",
            Range::Scale => "snowmock_scale_arg",
            Range::Part => "snowmock_part_arg",
            Range::Position => "snowmock_position_arg",
            Range::Code => "snowmock_code_arg",
        }
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let [arg] = args.arg_fields else {
            return internal_err!("{} takes one argument", self.name());
        };
        let ty = if is_number(arg.data_type()) {
            DataType::Int64
        } else {
            arg.data_type().clone()
        };
        Ok(Arc::new(Field::new(self.name(), ty, arg.is_nullable())))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let ([value], [field]) = (args.args.as_slice(), args.arg_fields.as_slice()) else {
            return internal_err!("{} takes one argument", self.name());
        };
        if !is_number(field.data_type()) {
            return Ok(value.clone());
        }
        let is_scalar = matches!(value, ColumnarValue::Scalar(_));
        let array = value.to_array(args.number_rows)?;
        let out = self.to_int64(&array, field.is_nullable())?;
        Ok(if is_scalar {
            ColumnarValue::Scalar(ScalarValue::try_from_array(&out, 0)?)
        } else {
            ColumnarValue::Array(out)
        })
    }
}

impl IntegerArg {
    /// `array`'s numbers, rounded, as 64-bit integers.
    fn to_int64(&self, array: &ArrayRef, nullable: bool) -> Result<ArrayRef> {
        let out = read_numbers(array)?
            .into_iter()
            .map(|n| {
                n.map(|n| match n {
                    Num::Fixed(n, _) => self.check(n),
                    Num::Float(x) => self.check_float(x, nullable),
                    Num::Text(n) => self.check_text(n),
                })
                .transpose()
            })
            .collect::<Result<Int64Array>>()?;
        Ok(Arc::new(out))
    }

    /// A number read from a string: one that doesn't fit 64 bits isn't
    /// recognized, whatever the function.
    fn check_text(&self, n: i128) -> Result<i64> {
        if i64::try_from(n).is_err() && !self.range.is_32_bit() {
            return Err(not_recognized(&n.to_string()));
        }
        self.check(n)
    }

    /// A `FLOAT`, rounded: it must fit 18 digits, or 9 for a 32-bit
    /// function, else `100046`.
    fn check_float(&self, x: f64, nullable: bool) -> Result<i64> {
        let (limit, bits) = if self.range.is_32_bit() {
            (1e9, "SB4](9")
        } else {
            (1e18, "SB8](18")
        };
        let rounded = x.round();
        if rounded.is_nan() || rounded.abs() >= limit {
            let null = if nullable || self.range == Range::Part {
                "nullable"
            } else {
                "not null"
            };
            return Err(out_of_range(bits, null, &format_g(x)));
        }
        self.check(float_to_i128(rounded))
    }

    /// `n` as the function takes it, or Snowflake's error.
    fn check(&self, n: i128) -> Result<i64> {
        let fits = |lo: i128, hi: i128| (lo..=hi).contains(&n);
        match self.range {
            // The engine's `substr` fails on a start of `i64::MIN`, which it
            // can't make 0-based.
            Range::Any => {
                Ok(i64::try_from(n.clamp(MIN_ANY.into(), i64::MAX.into())).unwrap_or(MIN_ANY))
            }
            Range::Length => Ok(i64::try_from(n.clamp(0, i64::MAX.into())).unwrap_or_default()),
            Range::Int64 | Range::Position => {
                i64::try_from(n).map_err(|_| not_recognized(&n.to_string()))
            }
            Range::Int32 | Range::Scale | Range::Part => {
                if !fits(i64::MIN.into(), i64::MAX.into()) {
                    Err(not_recognized(&n.to_string()))
                } else if let Ok(n) = i32::try_from(n) {
                    if self.range == Range::Scale && n <= -38 {
                        return Err(sf(SfError::new(
                            "100050",
                            "22023",
                            format!("Invalid parameter value: {n}. Reason: Scale too large"),
                        )));
                    }
                    // `SPLIT_PART` takes part 0 for the first one.
                    Ok(if self.range == Range::Part && n == 0 {
                        1
                    } else {
                        n.into()
                    })
                } else {
                    Err(sf(SfError::new(
                        "100039",
                        "22003",
                        format!("Numeric value '{n}' is out of range"),
                    )))
                }
            }
            Range::Code => match u32::try_from(n).ok().and_then(char::from_u32) {
                Some(_) => Ok(i64::try_from(n).unwrap_or_default()),
                None => Err(sf(SfError::new(
                    "100062",
                    "22021",
                    format!("Invalid character code {n} in the CHR input"),
                ))),
            },
        }
    }
}

/// A number as an integer argument reads it.
#[derive(Debug, Clone, Copy)]
enum Num {
    /// A fixed-point value, rounded, and the precision of its type if known.
    Fixed(i128, Option<u8>),
    /// A `FLOAT`.
    Float(f64),
    /// A number read from a string, rounded.
    Text(i128),
}

/// The numbers in `array`, which is a number or a string.
fn read_numbers(array: &ArrayRef) -> Result<Vec<Option<Num>>> {
    match array.data_type() {
        DataType::Float16 | DataType::Float32 | DataType::Float64 => {
            let floats = arrow::compute::cast(array, &DataType::Float64)?;
            Ok(floats
                .as_primitive::<Float64Type>()
                .iter()
                .map(|v| v.map(Num::Float))
                .collect())
        }
        ty if is_text(ty) => {
            let texts = arrow::compute::cast(array, &DataType::Utf8)?;
            texts
                .as_string::<i32>()
                .iter()
                .map(|v| v.map(parse_text).transpose())
                .collect()
        }
        ty => {
            let (array, precision, scale) = match ty {
                DataType::Decimal128(p, s) => (array.clone(), Some(*p), *s),
                // Every integer type fits 38 digits.
                _ => (
                    arrow::compute::cast(array, &DataType::Decimal128(38, 0))?,
                    None,
                    0,
                ),
            };
            Ok(array
                .as_primitive::<Decimal128Type>()
                .iter()
                .map(|v| {
                    v.map(|v| {
                        // Only a negative scale overflows; keep the sign.
                        let n =
                            round(v, scale).unwrap_or(if v < 0 { i128::MIN } else { i128::MAX });
                        Num::Fixed(n, precision)
                    })
                })
                .collect())
        }
    }
}

/// A number written in a string (`'2'`, `' 2.5 '`, `'1e2'`), or `100038`.
fn parse_text(text: &str) -> Result<Num> {
    let trimmed = text.trim();
    if let Ok(n) = trimmed.parse::<i128>() {
        return Ok(Num::Text(n));
    }
    match trimmed.parse::<f64>() {
        Ok(x) if x.is_finite() && x.round().abs() < 1.7e38 => {
            Ok(Num::Text(float_to_i128(x.round())))
        }
        _ => Err(not_recognized(text)),
    }
}

/// `x`, which is whole and under 2^127, as an integer.
#[allow(clippy::cast_possible_truncation)]
fn float_to_i128(x: f64) -> i128 {
    x as i128
}

fn not_recognized(text: &str) -> DataFusionError {
    sf(numeric_not_recognized(text))
}

/// `100046`: `bits` is `SB8](18` or `SB4](9`.
pub(crate) fn out_of_range(bits: &str, null: &str, value: &str) -> DataFusionError {
    sf(SfError::new(
        "100046",
        "22003",
        format!("Number out of representable range: type FIXED[{bits},0){{{null}}}, value {value}"),
    ))
}

/// `x` as C's `%g` writes it: 6 significant digits, trailing zeros dropped,
/// an exponent below -4 or from 6.
pub(crate) fn format_g(x: f64) -> String {
    if x.is_nan() {
        return "nan".into();
    }
    if x.is_infinite() {
        return if x < 0.0 { "-inf" } else { "inf" }.into();
    }
    if x == 0.0 {
        return "0".into();
    }
    let sci = format!("{x:.5e}");
    let (mantissa, exponent) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exponent: i32 = exponent.parse().unwrap_or_default();
    let trim = |s: &str| {
        if s.contains('.') {
            s.trim_end_matches('0').trim_end_matches('.').to_string()
        } else {
            s.to_string()
        }
    };
    if !(-4..6).contains(&exponent) {
        let sign = if exponent < 0 { '-' } else { '+' };
        return format!("{}e{sign}{:02}", trim(mantissa), exponent.unsigned_abs());
    }
    let decimals = usize::try_from(5 - exponent).unwrap_or_default();
    trim(&format!("{x:.decimals$}"))
}

/// What [`ReadOnce`] does with its evaluated arguments before it calls the
/// engine's function.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Step {
    /// `SUBSTR`'s position made the one the engine reads as Snowflake's,
    /// from each row's string (see [`substr_start_arg`]).
    SubstrStart,
    /// `LPAD` or `RPAD`'s count checked against the longest string, before
    /// the function builds its result (see [`check_result_length`]).
    ResultLength(Grow),
    /// `REPEAT`'s count read with its string (see [`repeat_counts`]), then
    /// checked against the longest string.
    Repeat,
}

/// An engine function that needs its string argument for a [`Step`] before
/// it runs, and evaluates that string once.
///
/// It takes the engine function's arguments, signature and result type.
/// Each batch's arguments arrive evaluated; the step reads or changes them,
/// then the engine's function runs on the same values. A helper beside the
/// function would take the string as an argument of its own, so the plan
/// would hold it twice: the engine would evaluate it twice, and a volatile
/// string could differ between the two (#204). The engine's
/// common-subexpression elimination leaves volatile expressions alone.
#[derive(Debug, PartialEq, Eq, Hash)]
struct ReadOnce {
    inner: Arc<ScalarUDF>,
    step: Step,
    signature: Signature,
}

impl ReadOnce {
    /// `inner(args)`, with `step` before it.
    fn call(inner: Arc<ScalarUDF>, step: Step, args: Vec<Expr>) -> Expr {
        // `REPEAT` reads its own count, which the engine would cast to a
        // 64-bit integer first.
        let signature = match step {
            Step::Repeat => Signature::user_defined(Volatility::Immutable),
            _ => inner.signature().clone(),
        };
        let udf = ScalarUDF::from(Self {
            inner,
            step,
            signature,
        });
        Expr::ScalarFunction(ScalarFunction::new_udf(Arc::new(udf), args))
    }
}

impl ScalarUDFImpl for ReadOnce {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn coerce_types(&self, arg_types: &[DataType]) -> Result<Vec<DataType>> {
        if self.step != Step::Repeat {
            return self.inner.coerce_types(arg_types);
        }
        // The string is read as text and the count stays as it is when it
        // is a number.
        let [string, count] = arg_types else {
            return internal_err!("repeat takes a string and a count");
        };
        let string = if is_text(string) || *string == DataType::Null {
            string.clone()
        } else {
            DataType::Utf8
        };
        let count = if is_number(count) || *count == DataType::Null {
            count.clone()
        } else {
            DataType::Int64
        };
        Ok(vec![string, count])
    }

    fn return_type(&self, arg_types: &[DataType]) -> Result<DataType> {
        self.inner.return_type(arg_types)
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        if self.step != Step::Repeat {
            return self.inner.return_field_from_args(args);
        }
        let fields = repeat_fields(args.arg_fields);
        self.inner.return_field_from_args(ReturnFieldArgs {
            arg_fields: &fields,
            scalar_arguments: args.scalar_arguments,
        })
    }

    fn invoke_with_args(&self, mut args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let rows = args.number_rows;
        match self.step {
            Step::SubstrStart => {
                if let [string, position, ..] = args.args.as_mut_slice() {
                    *position = substr_start_arg(string, position, rows)?;
                }
            }
            Step::ResultLength(grow) => check_result_length(grow, &args.args, rows)?,
            Step::Repeat => {
                let ty = args.return_field.data_type().clone();
                let nullable = args.arg_fields.iter().any(|f| f.is_nullable());
                if let [string, count, ..] = args.args.as_mut_slice() {
                    let (counts, limits) = repeat_counts(string, count, nullable, rows)?;
                    *count = counts;
                    if let Some(limits) = limits
                        && let Some(result) = repeat_to(string, count, &limits, rows, &ty)?
                    {
                        return Ok(result);
                    }
                }
                args.arg_fields = repeat_fields(&args.arg_fields);
                check_result_length(Grow::Repeat, &args.args, rows)?;
            }
        }
        self.inner.invoke_with_args(args)
    }
}

/// `REPEAT`'s argument fields with the count as the 64-bit integer
/// [`repeat_counts`] makes of it.
fn repeat_fields(fields: &[FieldRef]) -> Vec<FieldRef> {
    fields
        .iter()
        .enumerate()
        .map(|(i, f)| {
            if i == 1 && is_number(f.data_type()) {
                Arc::new(Field::new(f.name(), DataType::Int64, f.is_nullable()))
            } else {
                f.clone()
            }
        })
        .collect()
}

/// `REPEAT`'s counts as 64-bit integers, rounded, for each row's `string`.
///
/// Snowflake fails with `100046` when the count times the string's length
/// leaves 32 bits, and shows that product (recorded on Snowflake, #183):
/// `REPEAT('ab', 3000000000)` shows 6000000000, and a string that is empty
/// has a result of 0 whatever the count. A `FLOAT` count fails from 9 digits
/// and shows the product as `%g` writes it. A count that isn't a number is
/// left to the engine.
fn repeat_counts(
    string: &ColumnarValue,
    count: &ColumnarValue,
    nullable: bool,
    rows: usize,
) -> Result<(ColumnarValue, Option<Vec<Option<usize>>>)> {
    if !is_number(&count.data_type()) {
        return Ok((count.clone(), None));
    }
    let is_scalar = matches!(
        (string, count),
        (ColumnarValue::Scalar(_), ColumnarValue::Scalar(_))
    );
    let count_array = count.to_array(rows)?;
    let counts = read_numbers(&count_array)?;
    let chars = row_lengths(string, rows)?.unwrap_or_else(|| vec![Some(0); rows]);
    let fractions = fractional_counts(&count_array, &chars);
    let null = if nullable { "nullable" } else { "not null" };
    let clamp = |n: i128| i64::try_from(n).unwrap_or(if n < 0 { i64::MIN } else { i64::MAX });
    let out = counts
        .into_iter()
        .zip(chars)
        .map(|(n, chars)| {
            let (Some(n), Some(chars)) = (n, chars) else {
                // A NULL string or count: the result is NULL.
                return Ok(n.map(|_| 0));
            };
            let chars = i128::try_from(chars).unwrap_or(i128::MAX);
            let fixed = |n: i128, digits: usize| {
                let product = n.saturating_mul(chars);
                if i32::try_from(product).is_ok() {
                    return Ok(Some(clamp(n)));
                }
                let precision = (digits + 18).min(usize::from(MAX_DIGITS));
                Err(out_of_range(
                    &format!("SB4]({precision}"),
                    null,
                    &product.to_string(),
                ))
            };
            match n {
                Num::Fixed(n, precision) => {
                    fixed(n, precision.map_or_else(|| digits(n), usize::from))
                }
                Num::Text(n) => fixed(
                    n,
                    if n.unsigned_abs() < 10_u128.pow(18) {
                        18
                    } else {
                        digits(n)
                    },
                ),
                Num::Float(x) => {
                    let product = x * float_of(chars);
                    // `chars` is 0 for the empty string: whatever the count.
                    if !product.is_nan() && product.abs() < 1e9 {
                        return Ok(Some(clamp(float_to_i128(x.round().clamp(-1e18, 1e18)))));
                    }
                    Err(out_of_range("SB4](9", null, &format_g(product)))
                }
            }
        })
        .collect::<Result<Int64Array>>()?;
    // A count that isn't whole becomes the next whole one, with the length that is
    // asked for.
    let out: Int64Array = out
        .iter()
        .zip(&fractions)
        .map(|(n, f)| f.map_or(n, |(ceil, _)| Some(ceil)))
        .collect();
    let limits = fractions
        .iter()
        .any(Option::is_some)
        .then(|| fractions.iter().map(|f| f.map(|(_, len)| len)).collect());
    let out: ArrayRef = Arc::new(out);
    let counts = if is_scalar {
        ColumnarValue::Scalar(ScalarValue::try_from_array(&out, 0)?)
    } else {
        ColumnarValue::Array(out)
    };
    Ok((counts, limits))
}

/// For each row whose count isn't a whole number above 0: the whole count
/// above it, and the length of the result, the count times the string's
/// length rounded half up (recorded on Snowflake, #237: `REPEAT('ab', 2.4)` is
/// `'ababa'` and `REPEAT('abc', 0.5)` is `'ab'`). A `FLOAT` and a string work
/// the same as a decimal.
fn fractional_counts(count: &ArrayRef, chars: &[Option<usize>]) -> Vec<Option<(i64, usize)>> {
    let none = || vec![None; chars.len()];
    // The result's length from a count as a fraction, half up.
    let from_float = |x: f64, chars: usize| {
        let len = x * float_of(i128::try_from(chars).unwrap_or(i128::MAX));
        (x.is_finite() && x > 0.0 && x.fract() != 0.0 && len < 1e9).then(|| {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            (x.ceil() as i64, (len + 0.5).floor() as usize)
        })
    };
    match count.data_type() {
        DataType::Decimal128(_, scale) if *scale > 0 => {
            let Some(unit) = 10_i128.checked_pow(u32::from(scale.unsigned_abs())) else {
                return none();
            };
            count
                .as_primitive::<Decimal128Type>()
                .iter()
                .zip(chars)
                .map(|(v, chars)| {
                    let (v, chars) = (v?, i128::try_from((*chars)?).ok()?);
                    if v <= 0 || v % unit == 0 {
                        return None;
                    }
                    let len =
                        (v.checked_mul(chars)?.checked_mul(2)?.checked_add(unit)?) / (2 * unit);
                    Some((
                        i64::try_from(v / unit + 1).ok()?,
                        usize::try_from(len).ok()?,
                    ))
                })
                .collect()
        }
        DataType::Float16 | DataType::Float32 | DataType::Float64 => {
            let Ok(floats) = arrow::compute::cast(count, &DataType::Float64) else {
                return none();
            };
            floats
                .as_primitive::<Float64Type>()
                .iter()
                .zip(chars)
                .map(|(x, chars)| from_float(x?, (*chars)?))
                .collect()
        }
        ty if is_text(ty) => {
            let Ok(texts) = arrow::compute::cast(count, &DataType::Utf8) else {
                return none();
            };
            texts
                .as_string::<i32>()
                .iter()
                .zip(chars)
                .map(|(t, chars)| {
                    let t = t?.trim();
                    if t.parse::<i128>().is_ok() {
                        return None;
                    }
                    from_float(t.parse::<f64>().ok()?, (*chars)?)
                })
                .collect()
        }
        _ => none(),
    }
}

/// `string` repeated `counts` times, each row cut to its length in `limits` (characters)
/// if it has one. `None` if it isn't text. The engine would build the whole repeats first,
/// which can be more than a batch holds, or than a string can have, although what is
/// left of them isn't (#497). `ty` is the type of the result.
fn repeat_to(
    string: &ColumnarValue,
    counts: &ColumnarValue,
    limits: &[Option<usize>],
    rows: usize,
    ty: &DataType,
) -> Result<Option<ColumnarValue>> {
    if !is_text(&string.data_type()) || !is_text(ty) || counts.data_type() != DataType::Int64 {
        return Ok(None);
    }
    let is_scalar = matches!(
        (string, counts),
        (ColumnarValue::Scalar(_), ColumnarValue::Scalar(_))
    );
    let texts = Texts::new(string)?;
    // A constant is counted once.
    let Some(lengths) = row_lengths(string, rows)? else {
        return Ok(None);
    };
    let counts = counts.to_array(rows)?;
    let counts = counts.as_primitive::<arrow::datatypes::Int64Type>();
    // Each row's whole repeats, and the bytes of the one that is cut.
    let mut parts = Vec::with_capacity(rows);
    let mut bytes = 0_usize;
    for (row, limit) in limits.iter().enumerate() {
        let (Some(text), false) = (texts.get(row), counts.is_null(row)) else {
            parts.push(None);
            continue;
        };
        let (mut whole, mut rest) = (usize::try_from(counts.value(row)).unwrap_or(0), 0);
        let chars = lengths[row].unwrap_or(0);
        if let Some(limit) = limit.filter(|_| chars > 0) {
            result_length(Grow::Repeat, limit, 1)?;
            whole = limit / chars;
            rest = limit % chars;
            // Not all characters have one byte.
            if chars < text.len() {
                rest = text.char_indices().nth(rest).map_or(0, |(at, _)| at);
            }
        } else {
            result_length(Grow::Repeat, chars, counts.value(row))?;
        }
        bytes = bytes.saturating_add(text.len().saturating_mul(whole).saturating_add(rest));
        parts.push(Some((text, whole, rest)));
    }
    if i32::try_from(bytes).is_err() {
        return Err(byte_funcs::too_much("text"));
    }
    let mut out = StringBuilder::with_capacity(rows, bytes);
    for part in parts {
        let Some((text, whole, rest)) = part else {
            out.append_null();
            continue;
        };
        for _ in 0..if text.is_empty() { 0 } else { whole } {
            out.write_str(text)
                .map_err(|e| DataFusionError::Internal(e.to_string()))?;
        }
        out.append_value(&text[..rest]);
    }
    let out = arrow::compute::cast(&out.finish(), ty)?;
    Ok(Some(if is_scalar {
        ColumnarValue::Scalar(ScalarValue::try_from_array(&out, 0)?)
    } else {
        ColumnarValue::Array(out)
    }))
}

/// The most digits of a `NUMBER`.
const MAX_DIGITS: u8 = 38;

/// How many digits `n` has.
fn digits(n: i128) -> usize {
    n.unsigned_abs().to_string().len()
}

#[allow(clippy::cast_precision_loss)]
fn float_of(n: i128) -> f64 {
    n as f64
}

/// Snowflake's `SUBSTR` positions as the engine's `substr` reads them, for
/// each row's `string`.
///
/// Snowflake reads a position of 0 as 1 and counts a negative one from the
/// end of the string, giving an empty string when that falls before its
/// start. The engine counts every position from the start, PostgreSQL-style,
/// so the negative ones depend on each row's length: characters for a
/// string, bytes for a binary value. A position that isn't a 64-bit integer
/// (a `FLOAT`, a string) passes through unchanged.
fn substr_start_arg(
    string: &ColumnarValue,
    position: &ColumnarValue,
    rows: usize,
) -> Result<ColumnarValue> {
    if position.data_type() != DataType::Int64 {
        return Ok(position.clone());
    }
    let is_scalar = matches!(
        (string, position),
        (ColumnarValue::Scalar(_), ColumnarValue::Scalar(_))
    );
    let positions = position.to_array(rows)?;
    let positions = positions.as_primitive::<arrow::datatypes::Int64Type>();
    let Some(lengths) = row_lengths(string, rows)? else {
        return Ok(position.clone());
    };
    let out: Int64Array = positions
        .iter()
        .zip(lengths)
        .map(|(p, len)| p.map(|p| substr_start(len.unwrap_or_default(), p)))
        .collect();
    let out: ArrayRef = Arc::new(out);
    Ok(if is_scalar {
        ColumnarValue::Scalar(ScalarValue::try_from_array(&out, 0)?)
    } else {
        ColumnarValue::Array(out)
    })
}

/// Snowflake's 1-based `position` in a value `len` long, as the engine's.
fn substr_start(len: usize, position: i64) -> i64 {
    match position {
        1.. => position,
        0 => 1,
        _ => {
            let len = i64::try_from(len).unwrap_or(i64::MAX);
            // Before the first character: past the last, which is empty.
            match len.saturating_add(position).saturating_add(1) {
                start @ 1.. => start,
                _ => len.saturating_add(1),
            }
        }
    }
}

/// The longest string Snowflake makes, in characters.
pub(crate) const MAX_STRING: u32 = snowmock_sql::CAST_VARCHAR_LENGTH;

/// How a function's result grows with its count.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Grow {
    /// `REPEAT(s, n)`: `n` times `s`.
    Repeat,
    /// `LPAD` and `RPAD(s, n [, pad])`: `n` characters, whatever the pad.
    Pad,
}

/// Snowflake's error when a result of count `n` over a string of `chars`
/// characters would be longer than the longest string.
fn result_length(grow: Grow, chars: usize, n: i64) -> Result<()> {
    let n = u128::try_from(n).unwrap_or_default();
    let len = match grow {
        Grow::Repeat => n.saturating_mul(u128::try_from(chars).unwrap_or(u128::MAX)),
        Grow::Pad => n,
    };
    if len <= u128::from(MAX_STRING) {
        return Ok(());
    }
    Err(sf(SfError::new(
        "100078",
        "22000",
        "String '(padded string)' is too long and would be truncated",
    )))
}

/// Fails if a row of `REPEAT(s, n)`, `LPAD(s, n [, pad])` or
/// `RPAD(s, n [, pad])`, given its evaluated arguments, would be longer than
/// the longest string.
///
/// The engine builds strings of up to 2 GB; Snowflake fails past 134217728
/// characters. This runs before the function, so a result that is too long
/// fails before it is built. Rows whose result is NULL don't fail. A count
/// that isn't a 64-bit integer isn't checked.
fn check_result_length(grow: Grow, args: &[ColumnarValue], rows: usize) -> Result<()> {
    let [string, count, rest @ ..] = args else {
        return internal_err!("{grow:?} takes a string and a count");
    };
    if count.data_type() != DataType::Int64 {
        return Ok(());
    }
    let counts = count.to_array(rows)?;
    let counts = counts.as_primitive::<arrow::datatypes::Int64Type>();
    let pad_is_null = rest.first().map(|p| nulls(p, rows));
    let chars = match grow {
        Grow::Repeat => match row_lengths(string, rows)? {
            Some(chars) => chars,
            None => return Ok(()),
        },
        // A pad's result is `n` characters long, whatever `s` is.
        Grow::Pad => nulls(string, rows)
            .into_iter()
            .map(|null| (!null).then_some(0))
            .collect(),
    };
    for (i, (n, chars)) in counts.iter().zip(chars).enumerate() {
        let pad_is_null = pad_is_null.as_ref().is_some_and(|n| n[i]);
        if let (Some(n), Some(chars), false) = (n, chars, pad_is_null) {
            result_length(grow, chars, n)?;
        }
    }
    Ok(())
}

/// [`lengths`] for each row. A constant is read once: it can be long, and a
/// copy for each row could be more than an array holds.
fn row_lengths(value: &ColumnarValue, rows: usize) -> Result<Option<Vec<Option<usize>>>> {
    Ok(match value {
        ColumnarValue::Scalar(_) => lengths(&value.to_array(1)?).map(|l| vec![l[0]; rows]),
        ColumnarValue::Array(array) => lengths(array),
    })
}

/// Whether the value is NULL, for each row.
fn nulls(value: &ColumnarValue, rows: usize) -> Vec<bool> {
    match value {
        ColumnarValue::Scalar(scalar) => vec![scalar.is_null(); rows],
        ColumnarValue::Array(array) => {
            // The array of a NULL literal has no null buffer: read its logical nulls.
            let nulls = array.logical_nulls();
            (0..rows)
                .map(|i| nulls.as_ref().is_some_and(|n| n.is_null(i)))
                .collect()
        }
    }
}

/// Each value's length: characters for a string, bytes for a binary value,
/// `None` for a NULL. Another type counts the characters of its text, as the
/// engine's `substr` reads it; `None` if it has none.
pub(crate) fn lengths(array: &ArrayRef) -> Option<Vec<Option<usize>>> {
    let chars = |s: Option<&str>| s.map(|s| s.chars().count());
    let bytes = |b: Option<&[u8]>| b.map(<[u8]>::len);
    Some(match array.data_type() {
        DataType::Utf8 => array.as_string::<i32>().iter().map(chars).collect(),
        DataType::LargeUtf8 => array.as_string::<i64>().iter().map(chars).collect(),
        DataType::Utf8View => array.as_string_view().iter().map(chars).collect(),
        DataType::Binary => array.as_binary::<i32>().iter().map(bytes).collect(),
        DataType::LargeBinary => array.as_binary::<i64>().iter().map(bytes).collect(),
        DataType::BinaryView => array.as_binary_view().iter().map(bytes).collect(),
        DataType::Null => vec![None; array.len()],
        _ => arrow::compute::cast(array, &DataType::Utf8)
            .ok()?
            .as_string::<i32>()
            .iter()
            .map(chars)
            .collect(),
    })
}

/// A constant exact number as `(digits, scale)`: its `10^scale`th parts.
/// `None` for anything else (a `FLOAT`, a string, a column).
fn exact_constant(expr: &Expr) -> Option<(i128, i8)> {
    let value = constant_number(expr)?;
    let ty = value.data_type();
    if !ty.is_integer() && !matches!(ty, DataType::Decimal128(..)) {
        return None;
    }
    match value.cast_to(&DataType::Decimal128(38, 0)) {
        Ok(ScalarValue::Decimal128(Some(v), _, 0)) if ty.is_integer() => Some((v, 0)),
        _ => match value {
            ScalarValue::Decimal128(Some(v), _, s) => Some((v, s)),
            _ => None,
        },
    }
}

/// `v` with `scale` decimals, as it is written.
fn decimal_text(v: i128, scale: i8) -> String {
    let Ok(scale) = usize::try_from(scale) else {
        return format!("{v}{}", "0".repeat(usize::from(scale.unsigned_abs())));
    };
    if scale == 0 {
        return v.to_string();
    }
    let digits = format!("{:0>width$}", v.unsigned_abs(), width = scale + 1);
    let (whole, fraction) = digits.split_at(digits.len() - scale);
    let sign = if v < 0 { "-" } else { "" };
    let fraction = fraction.trim_end_matches('0');
    if fraction.is_empty() {
        format!("{sign}{whole}")
    } else {
        format!("{sign}{whole}.{fraction}")
    }
}

/// The whole number `v` with `scale` decimals is, if it is one.
fn whole_number(v: i128, scale: i8) -> Option<i128> {
    match u32::try_from(scale) {
        Ok(0) => Some(v),
        Ok(scale) => {
            let unit = 10_i128.checked_pow(scale)?;
            (v % unit == 0).then_some(v / unit)
        }
        Err(_) => v.checked_mul(10_i128.checked_pow(u32::from(scale.unsigned_abs()))?),
    }
}

fn compile_error(code: &str, sqlstate: &str, message: &str) -> DataFusionError {
    sf(SfError::new(
        code,
        sqlstate,
        format!("SQL compilation error:\n{message}"),
    ))
}

/// `SPLIT_PART`'s index, when it is a constant number, must be an integer of
/// 32 bits: `001016` at compile time (`2.0` is accepted), even where the
/// query would not run the call. A `FLOAT` or a string is read at run time.
fn check_split_part_index(args: &[Expr]) -> Result<()> {
    let Some((v, scale)) = args.get(2).and_then(exact_constant) else {
        return Ok(());
    };
    if whole_number(v, scale).is_some_and(|n| i32::try_from(n).is_ok()) {
        return Ok(());
    }
    let found = match whole_number(v, scale) {
        Some(n) => n.to_string(),
        None => decimal_text(v, scale),
    };
    Err(compile_error(
        "001016",
        "22023",
        &format!("argument 3 to function SPLIT_PART needs to be an integer, found: '{found}'"),
    ))
}

/// `ROUND`, `TRUNC`, `CEIL` and `FLOOR`'s scale, when it is a plain literal,
/// must not be below -38 once cut to 32 bits: `001040` at compile time (the
/// message names `ROUND` for all four, #280). A cast or an expression is read
/// at run time.
pub(crate) fn check_scale(scale: Option<&Expr>) -> Result<()> {
    let Some(Expr::Literal(..)) = scale else {
        return Ok(());
    };
    let Some((v, s)) = scale.and_then(exact_constant) else {
        return Ok(());
    };
    let Some(n) = whole_number(v, s) else {
        return Ok(());
    };
    // Cut to 32 bits, as Snowflake does.
    let low = n.rem_euclid(1 << 32);
    let cut = if low >= 1 << 31 { low - (1 << 32) } else { low };
    if i64::try_from(n).is_err() || cut >= -38 {
        return Ok(());
    }
    let digits = cut.unsigned_abs().to_string();
    let mut grouped = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(c);
    }
    Err(compile_error(
        "001040",
        "22023",
        &format!("Invalid value [-{grouped}] for function 'ROUND' at position 2"),
    ))
}

/// `v / 10^scale` rounded half away from zero, or `None` if it overflows.
fn round(v: i128, scale: i8) -> Option<i128> {
    let factor = 10_i128.checked_pow(u32::from(scale.unsigned_abs()))?;
    if scale <= 0 {
        return v.checked_mul(factor);
    }
    let (q, r) = (v / factor, v % factor);
    Some(if r.unsigned_abs() * 2 >= factor.unsigned_abs() {
        q + v.signum()
    } else {
        q
    })
}

pub(crate) fn sf(e: SfError) -> DataFusionError {
    DataFusionError::External(Box::new(e))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    /// Any fixed statement start time; these tests do not read the clock.
    const T0: snowmock_core::Timestamp =
        snowmock_core::Timestamp::from_micros(1_709_296_496_789_012);

    use super::*;

    #[test]
    fn rounds_half_away_from_zero() {
        // Recorded on Snowflake (#156): `SUBSTR('abcd', 2.5)` starts at 3,
        // `SUBSTR('abcd', -1.5)` at -2.
        for (v, scale, want) in [
            (25, 1, 3),
            (24, 1, 2),
            (-15, 1, -2),
            (-14, 1, -1),
            (249_999, 5, 2),
            (7, 0, 7),
            (5, 1, 1),
            (4, 1, 0),
        ] {
            assert_eq!(round(v, scale), Some(want), "{v}e-{scale}");
        }
        assert_eq!(round(3, -2), Some(300));
        assert_eq!(round(i128::MAX, -1), None);
    }

    #[test]
    fn out_of_range_follows_the_function() {
        let any = IntegerArg::new(Range::Any);
        assert_eq!(any.check(10_i128.pow(20)).ok(), Some(i64::MAX));
        assert_eq!(any.check(-(10_i128.pow(20))).ok(), Some(MIN_ANY));
        assert_eq!(any.check(-5).ok(), Some(-5));

        let code = |range, n: i128| {
            IntegerArg::new(range)
                .check(n)
                .map_err(|e| crate::now::sf_cause(&e).cloned())
        };
        let int32 = |n| code(Range::Int32, n);
        assert_eq!(int32(2_147_483_647).ok(), Some(2_147_483_647));
        assert_eq!(int32(-2_147_483_648).ok(), Some(-2_147_483_648));
        let e = int32(2_147_483_648).unwrap_err().unwrap();
        assert_eq!(
            (e.code.as_str(), e.message.as_str()),
            ("100039", "Numeric value '2147483648' is out of range")
        );
        let e = int32(-(10_i128.pow(20))).unwrap_err().unwrap();
        assert_eq!(
            (e.code.as_str(), e.message.as_str()),
            (
                "100038",
                "Numeric value '-100000000000000000000' is not recognized"
            )
        );
    }

    #[test]
    fn a_long_constant_is_not_copied_for_each_row() {
        // 300 kB times 8001 rows is more than an array holds (#489). Strings go the
        // same way, but slowly: `byte_funcs.rs` tests their parts.
        let engine = engine();
        let rows: Vec<_> = (0..8001).map(|i| format!("({i}, {})", i % 3 + 1)).collect();
        for (call, total) in [
            ("substr(lpad(x'00', 300000, x'01'), n, 1)", 8_001),
            ("substr(lpad(x'00', 300000, x'01'), -n, 1)", 8_001),
            ("lpad(x'0a', n, lpad(x'00', 300000, x'01'))", 16_002),
            ("repeat(repeat('a', 300000), 0 * n)", 0),
            // Not a whole count: half of the constant for one row in 4000.
            (
                "repeat(repeat('a', 300000), CASE WHEN i % 4000 = 0 THEN 0.5 ELSE 0 END)",
                450_000,
            ),
        ] {
            let sum = format!(
                "(SELECT SUM(LENGTH({call})) FROM (VALUES {}) AS t(i, n))",
                rows.join(", ")
            );
            let want = snowmock_core::Value::Number {
                unscaled: total,
                scale: 0,
            };
            assert_eq!(value(&engine, &sum), Ok(want), "{call}");
        }
    }

    #[test]
    fn floats_print_as_c_does() {
        for (x, want) in [
            (1e30, "1e+30"),
            (6e10, "6e+10"),
            (3e9, "3e+09"),
            (-3e9, "-3e+09"),
            (2.2e9, "2.2e+09"),
            (9.3e18, "9.3e+18"),
            (123_456.0, "123456"),
            (1_234_567.0, "1.23457e+06"),
            (0.5, "0.5"),
            (0.0001, "0.0001"),
            (0.00001, "1e-05"),
            (f64::NAN, "nan"),
        ] {
            assert_eq!(format_g(x), want, "{x}");
        }
    }

    #[test]
    fn results_past_the_longest_string_fail() {
        // Recorded on Snowflake (#184): the longest string is 134217728
        // characters, whatever their bytes.
        let max = 134_217_728;
        assert!(result_length(Grow::Repeat, 1, max).is_ok());
        assert!(result_length(Grow::Repeat, 2, max / 2).is_ok());
        assert!(result_length(Grow::Repeat, 0, i64::from(i32::MAX)).is_ok());
        assert!(result_length(Grow::Repeat, 5, -3).is_ok());
        assert!(result_length(Grow::Pad, 0, max).is_ok());
        let e = result_length(Grow::Repeat, 1, max + 1).unwrap_err();
        let e = crate::now::sf_cause(&e).unwrap();
        assert_eq!(
            (e.code.as_str(), e.sqlstate.as_str(), e.message.as_str()),
            (
                "100078",
                "22000",
                "String '(padded string)' is too long and would be truncated"
            )
        );
        assert!(result_length(Grow::Repeat, 2, max / 2 + 1).is_err());
        assert!(result_length(Grow::Repeat, usize::MAX, 2).is_err());
        assert!(result_length(Grow::Pad, 0, max + 1).is_err());
        assert!(result_length(Grow::Pad, 5, i64::from(i32::MAX)).is_err());
    }

    #[test]
    fn repeat_and_pad_stop_at_the_longest_string() {
        // Recorded on Snowflake (#184). Each failing case fails before the
        // string is built.
        let e = engine();
        for expr in [
            "repeat('a', 134217729)",
            "repeat('ab', 67108865)",
            "repeat('a', 200000000)",
            "repeat('😀', 134217729)",
            "repeat('a', CAST(200000000 AS DECIMAL(38,0)))",
            "lpad('a', 134217729, 'x')",
            "rpad('a', 134217729, 'x')",
            "lpad('a', 200000000)",
            "lpad('a', 200000000, '')",
            "lpad('', 134217729, '')",
            "rpad('abc', 134217729, '')",
        ] {
            assert_eq!(value(&e, expr), Err("100078".to_string()), "{expr}");
        }
        let null = Ok(snowmock_core::Value::Null);
        for (expr, want) in [
            ("repeat(NULL, 200000000)", null.clone()),
            ("repeat('', 200000000)", text("")),
            ("lpad(NULL, 200000000, 'x')", null.clone()),
            ("lpad('a', 200000000, NULL)", null),
            ("repeat('ab', -3)", text("")),
            // Past the longest string in bytes, not in characters.
            (
                "length(repeat('é', 67108865)) = 67108865",
                Ok(snowmock_core::Value::Boolean(true)),
            ),
        ] {
            assert_eq!(value(&e, expr), want, "{expr}");
        }
        // Still 100046 past 32 bits.
        assert_eq!(
            value(&e, "repeat('a', 2147483648)"),
            Err("100046".to_string())
        );
    }

    #[test]
    fn the_longest_string_is_checked_per_row() {
        // Recorded on Snowflake (#184): rows that are filtered out, or give
        // NULL, don't fail.
        let e = engine();
        let rows = |sql: &str| e.query(sql, vec![], T0).map(|r| r.rows).map_err(|e| e.code);
        let from = r#"FROM (SELECT column1 AS "S", CAST(column2 AS DECIMAL(38,0)) AS "N"
                       FROM (VALUES ('a', 200000000), ('b', 1), (NULL, 200000000)))"#;
        let t = |s: &str| vec![snowmock_core::Value::Text(s.into())];
        assert_eq!(
            rows(&format!(
                r#"SELECT repeat("S", "N") AS "R" {from} WHERE "S" = 'b'"#
            )),
            Ok(vec![t("b")])
        );
        assert_eq!(
            rows(&format!(
                r#"SELECT lpad("S", "N", 'x') AS "R" {from} WHERE "S" IS NULL"#
            )),
            Ok(vec![vec![snowmock_core::Value::Null]])
        );
        assert_eq!(
            rows(&format!(r#"SELECT repeat("S", "N") AS "R" {from}"#)),
            Err("100078".to_string())
        );
        assert_eq!(
            rows(&format!(r#"SELECT rpad("S", "N") AS "R" {from}"#)),
            Err("100078".to_string())
        );
    }

    fn engine() -> crate::Engine {
        crate::Engine::new(snowmock_storage::PartitionStore::in_memory())
    }

    /// The single value `SELECT {expr}` gives, or the error code.
    fn value(engine: &crate::Engine, expr: &str) -> Result<snowmock_core::Value, String> {
        engine
            .query(&format!(r#"SELECT {expr} AS "X""#), vec![], T0)
            .map(|r| r.rows[0][0].clone())
            .map_err(|e| e.code)
    }

    #[allow(clippy::unnecessary_wraps)]
    fn text(s: &str) -> Result<snowmock_core::Value, String> {
        Ok(snowmock_core::Value::Text(s.into()))
    }

    #[test]
    fn numbers_are_integer_arguments() {
        // Recorded on Snowflake (#156). How snowmock-sql writes
        // `2::NUMBER(38,0)`, `2.5` and `NULL::INT` for the engine.
        let e = engine();
        let d = |v: &str, p: u8, s: u8| format!("CAST({v} AS DECIMAL({p},{s}))");
        for (expr, want) in [
            (format!("substr('abcd', {})", d("2", 38, 0)), text("bcd")),
            (format!("substr('abcd', {})", d("2", 10, 0)), text("bcd")),
            ("substr('abcd', 2.5)".into(), text("cd")),
            ("substr('abcd', 2.4)".into(), text("bcd")),
            ("substring('abcd', 2.5)".into(), text("cd")),
            ("substr('abcd', 1, 2.5)".into(), text("abc")),
            ("substr('abcd', 1, 0.4)".into(), text("")),
            (format!("substr('abcd', {})", d("1e20", 38, 0)), text("")),
            (
                format!("substr('abcd', 1, {})", d("1e20", 38, 0)),
                text("abcd"),
            ),
            ("substr('abcd', 9223372036854775808)".into(), text("")),
            (
                "substr('abcd', CAST(NULL AS DECIMAL(38,0)))".to_string(),
                Ok(snowmock_core::Value::Null),
            ),
            ("left('abc', 2.5)".into(), text("abc")),
            ("left('abc', 1.4)".into(), text("a")),
            (format!("left('abc', {})", d("1e20", 38, 0)), text("abc")),
            ("right('abc', 2.5)".into(), text("abc")),
            (format!("right('abc', {})", d("1e20", 38, 0)), text("abc")),
            ("lpad('abc', 5.5, 'x')".into(), text("xxxabc")),
            ("lpad('abc', 4.4, 'x')".into(), text("xabc")),
            ("rpad('abc', 5.5, 'x')".into(), text("abcxxx")),
            ("repeat('a', 2.5)".into(), text("aaa")),
            ("repeat('a', 2.4)".into(), text("aa")),
            ("split_part('a,b,c', ',', 2.0)".into(), text("b")),
            (
                "split_part('a,b,c', ',', CAST(2.5 AS DOUBLE))".into(),
                text("c"),
            ),
            (
                format!("split_part('a,b,c', ',', {})", d("2", 38, 0)),
                text("b"),
            ),
            ("chr(65.6)".into(), text("B")),
            (
                "regexp_count('aaa', 'a', 2.5)".into(),
                Ok(snowmock_core::Value::Number {
                    unscaled: 1,
                    scale: 0,
                }),
            ),
            (
                "regexp_instr('abcb', 'b', 1, 1.4)".into(),
                Ok(snowmock_core::Value::Number {
                    unscaled: 2,
                    scale: 0,
                }),
            ),
            (
                "round(1.234, 1.6)".into(),
                // A fraction is not a constant scale: the type stays at
                // scale 3 (#197).
                Ok(snowmock_core::Value::Number {
                    unscaled: 1230,
                    scale: 3,
                }),
            ),
            (
                format!("trunc(1.234, {})", d("2", 38, 0)),
                Ok(snowmock_core::Value::Number {
                    unscaled: 1230,
                    scale: 3,
                }),
            ),
            (
                format!("round(CAST(1.234 AS DOUBLE), {})", d("2", 38, 0)),
                Ok(snowmock_core::Value::Float(1.23)),
            ),
        ] {
            assert_eq!(value(&e, &expr), want, "{expr}");
        }
    }

    #[test]
    fn values_out_of_range_fail_as_snowflake_does() {
        // Recorded on Snowflake (#156).
        let e = engine();
        let big = "CAST(1e20 AS DECIMAL(38,0))";
        for (expr, code) in [
            (format!("repeat('a', {big})"), "100046"),
            ("repeat('a', 2147483648)".into(), "100046"),
            ("repeat('a', 9223372036854775808)".into(), "100046"),
            (format!("lpad('abc', {big}, 'x')"), "100038"),
            ("lpad('abc', -2147483649, 'x')".into(), "100039"),
            ("rpad('abc', 9223372036854775808, 'x')".into(), "100038"),
            (format!("round(1.234, {big})"), "100038"),
            ("round(1.234, 4294967296)".into(), "100039"),
            ("round(1.234, 2147483648)".into(), "001040"),
            (format!("trunc(1.234, {big})"), "100038"),
            (format!("split_part('a,b,c', ',', {big})"), "001016"),
            (format!("regexp_count('aaa', 'a', {big})"), "100038"),
            (format!("regexp_instr('abcb', 'b', 1, {big})"), "100038"),
        ] {
            assert_eq!(value(&e, &expr), Err(code.to_string()), "{expr}");
        }
        assert_eq!(value(&e, "repeat('a', -2147483648)"), text(""));
    }

    #[test]
    fn negative_positions_and_lengths_follow_snowflake() {
        // Recorded on Snowflake (#182).
        let e = engine();
        let big = "CAST(1e20 AS DECIMAL(38,0))";
        for (expr, want) in [
            ("substr('abcd', -2)".to_string(), "cd"),
            ("substr('abcd', -4)".into(), "abcd"),
            ("substr('abcd', -5)".into(), ""),
            ("substr('abcd', -100)".into(), ""),
            ("substr('abcd', 0)".into(), "abcd"),
            ("substr('abcd', 0, 2)".into(), "ab"),
            ("substr('abcd', 1, 0)".into(), ""),
            ("substr('abcd', 2, -1)".into(), ""),
            ("substr('abcd', -2, 1)".into(), "c"),
            ("substr('abcd', -3, 2)".into(), "bc"),
            ("substr('abcd', -2, 5)".into(), "cd"),
            ("substr('abcd', -5, 2)".into(), ""),
            ("substr('abcd', -6, 3)".into(), ""),
            ("substr('abcd', -1, 0)".into(), ""),
            ("substr('abcd', 0, 0)".into(), ""),
            ("substr('', -1)".into(), ""),
            ("substring('abcd', -2)".into(), "cd"),
            ("substr('héllo', -3, 2)".into(), "ll"),
            ("substr('abcd', -9223372036854775807)".into(), ""),
            ("substr('abcd', -1.5)".into(), "cd"),
            (format!("substr('abcd', -{big})"), ""),
            (format!("substr('abcd', 1, -{big})"), ""),
            (format!("substr('abcd', -5, {big})"), ""),
            (format!("substr('abcd', -2, {big})"), "cd"),
            ("left('abc', 0)".into(), ""),
            ("left('abc', -1)".into(), ""),
            ("left('abc', -100)".into(), ""),
            (format!("left('abc', -{big})"), ""),
            ("right('abc', 0)".into(), ""),
            ("right('abc', -1)".into(), ""),
            ("right('abc', -100)".into(), ""),
            ("left('héllo', 2)".into(), "hé"),
            ("right('héllo', 4)".into(), "éllo"),
        ] {
            assert_eq!(value(&e, &expr), text(want), "{expr}");
        }
    }

    #[test]
    fn substr_counts_from_the_end_of_each_row() {
        // A position from a column, over strings of different lengths.
        let e = engine();
        let res = e
            .query(
                r#"SELECT substr("S", "P") AS "A", substr("S", "P", 2) AS "B", substring("S", "P") AS "C"
                   FROM (SELECT column1 AS "S", CAST(column2 AS DECIMAL(38,0)) AS "P"
                         FROM (VALUES ('abcd', -2), ('xy', -2), ('xy', -3), ('héllo', -4), ('abc', 0),
                                      (NULL, -1), ('abc', NULL)))"#,
                vec![],
                T0,
            )
            .unwrap();
        let t = |s: &str| snowmock_core::Value::Text(s.into());
        let n = snowmock_core::Value::Null;
        assert_eq!(
            res.rows,
            [
                vec![t("cd"), t("cd"), t("cd")],
                vec![t("xy"), t("xy"), t("xy")],
                vec![t(""), t(""), t("")],
                vec![t("éllo"), t("él"), t("éllo")],
                vec![t("abc"), t("ab"), t("abc")],
                vec![n.clone(), n.clone(), n.clone()],
                vec![n.clone(), n.clone(), n],
            ]
        );
    }

    /// 1000 rows, for queries whose outcome depends on `random()`.
    const THOUSAND_ROWS: &str = "(VALUES (0),(1),(2),(3),(4),(5),(6),(7),(8),(9)) AS a, \
         (VALUES (0),(1),(2),(3),(4),(5),(6),(7),(8),(9)) AS b, \
         (VALUES (0),(1),(2),(3),(4),(5),(6),(7),(8),(9)) AS c";

    #[test]
    fn a_volatile_string_is_read_once_by_substr() {
        // `S` is 5 to 24 characters long, different on each evaluation. If
        // the position were worked out from one evaluation and the string cut
        // from another, the result would not be 3 characters long (#204).
        let e = engine();
        let res = e
            .query(
                &format!(
                    r#"SELECT count(*) AS "N" FROM (
                         SELECT substr(repeat('x', CAST(5 + abs(random() % 20) AS BIGINT)), -3) AS "R"
                         FROM {THOUSAND_ROWS})
                       WHERE length("R") <> 3"#
                ),
                vec![],
                T0,
            )
            .unwrap();
        assert_eq!(
            res.rows,
            [vec![snowmock_core::Value::Number {
                unscaled: 0,
                scale: 0
            }]]
        );
    }

    #[test]
    fn a_volatile_string_is_read_once_by_repeat_and_pad() {
        // `S` is NULL or 'x', different on each evaluation, and the result
        // would be one character past the longest string. A NULL `S` gives
        // NULL and an 'x' fails, so no run may give a string: one would mean
        // the check read a NULL and the function an 'x' (#204).
        let e = engine();
        let s = "CASE WHEN random() < 0 THEN 'x' END";
        let n = MAX_STRING + 1;
        for f in [
            format!("repeat({s}, {n})"),
            format!("lpad({s}, {n}, 'y')"),
            format!("rpad({s}, {n})"),
        ] {
            for _ in 0..16 {
                let got = e
                    .query(&format!(r#"SELECT {f} IS NULL AS "X""#), vec![], T0)
                    .map(|r| r.rows[0][0].clone())
                    .map_err(|e| e.code);
                assert!(
                    matches!(&got, Ok(snowmock_core::Value::Boolean(true)))
                        || got == Err("100078".to_string()),
                    "{f}: {got:?}"
                );
            }
        }
    }

    #[test]
    fn truncate_is_trunc() {
        // Recorded on Snowflake (#185, #197): `TRUNCATE` is `TRUNC`, integer
        // arguments included.
        let e = engine();
        let n = |unscaled, scale| Ok(snowmock_core::Value::Number { unscaled, scale });
        for (expr, want) in [
            ("truncate(1.567, 1)", n(15, 1)),
            ("TRUNCATE(1.567, 1)", n(15, 1)),
            ("truncate(-1.567)", n(-1, 0)),
            ("truncate(1567, -2)", n(1500, 0)),
            ("truncate(1.567, 2.5)", n(1567, 3)),
            ("truncate(1.567, CAST(1 AS DECIMAL(38,0)))", n(1500, 3)),
            ("truncate(1.567, NULL)", Ok(snowmock_core::Value::Null)),
        ] {
            assert_eq!(value(&e, expr), want, "{expr}");
        }
        assert_eq!(
            value(&e, "truncate(1.5, CAST(1e20 AS DECIMAL(38,0)))"),
            Err("100038".to_string())
        );
    }

    /// The `(precision, scale)` of `SELECT {expr}` over a table of one row.
    fn number_type(e: &crate::Engine, expr: &str) -> (u8, u8) {
        let sql = format!(
            r#"SELECT {expr} AS "X" FROM (SELECT CAST(1.567 AS DECIMAL(10,3)) AS "A",
                  CAST(1 AS DECIMAL(5,0)) AS "S", CAST(1.5 AS DECIMAL(20,5)) AS "B")"#
        );
        let described = e.describe(&sql, vec![], T0).unwrap();
        let res = e.query(&sql, vec![], T0).unwrap();
        assert_eq!(described, res.columns, "{expr}");
        let snowmock_core::SfType::Number { precision, scale } = res.columns[0].ty else {
            panic!("{expr}: {:?}", res.columns[0].ty);
        };
        (precision, scale)
    }

    #[test]
    fn rounding_results_have_snowflakes_types() {
        // Recorded on Snowflake (#197).
        let e = engine();
        for (expr, want) in [
            ("trunc(1.567, 1)", (5, 1)),
            ("trunc(\"A\", 1)", (11, 1)),
            ("trunc(\"A\")", (11, 0)),
            ("trunc(-1.567)", (5, 0)),
            ("trunc(1567, -2)", (5, 0)),
            ("trunc(1.5, 40)", (2, 1)),
            ("trunc(123.4, -5)", (7, 0)),
            ("trunc(1.567, 2.5)", (18, 3)),
            ("trunc(1.567, \"S\")", (18, 3)),
            ("trunc(\"B\", \"S\")", (38, 5)),
            ("trunc(1.567, 1 + 1)", (18, 3)),
            ("trunc(1.567, CAST(1 AS DECIMAL(10,0)))", (18, 3)),
            ("trunc(1.5, 1.0)", (2, 1)),
            ("truncate(1.567, 1)", (5, 1)),
            ("trunc(5)", (1, 0)),
            ("trunc(CAST(1.5 AS DECIMAL(3,1)))", (4, 0)),
            ("round(1.567, 1)", (5, 1)),
            ("round(1567)", (4, 0)),
            ("round(1567, -2)", (5, 0)),
            ("round(999.99, 1)", (6, 1)),
            ("round(\"A\", -2)", (11, 0)),
            ("trunc('1.567', 1)", (19, 1)),
            ("round('1.567', 1)", (19, 1)),
            ("trunc('12', 1)", (18, 0)),
            ("trunc('12.5', 2)", (18, 1)),
            ("trunc('1234567.5678', 1)", (19, 1)),
        ] {
            assert_eq!(number_type(&e, expr), want, "{expr}");
        }
    }

    #[test]
    fn rounding_values_keep_their_digits() {
        let e = engine();
        let n = |unscaled, scale| Ok(snowmock_core::Value::Number { unscaled, scale });
        for (expr, want) in [
            ("trunc(123.4, -5)", n(0, 0)),
            ("round(1567, -2)", n(1600, 0)),
            ("round(999.99, 1)", n(10000, 1)),
            ("trunc(999.99, 1)", n(9999, 1)),
            ("round(-2.5)", n(-3, 0)),
            ("trunc(1.567, 2.5)", n(1567, 3)),
        ] {
            assert_eq!(value(&e, expr), want, "{expr}");
        }
        for (expr, want) in [
            ("trunc('1.567', 1)", n(15, 1)),
            ("round('1.567', 1)", n(16, 1)),
            ("trunc('1234567.5678', 1)", n(12_345_675, 1)),
        ] {
            assert_eq!(value(&e, expr), want, "{expr}");
        }
        assert_eq!(value(&e, "trunc('abc', 1)"), Err("100038".to_string()));
        // Without a scale a string is a FLOAT, as is a FLOAT.
        assert_eq!(
            value(&e, "trunc('1.567')"),
            Ok(snowmock_core::Value::Float(1.0))
        );
        // A NULL input or scale gives a VARCHAR NULL in TRUNC.
        for expr in ["trunc(1.567, NULL)", "trunc(NULL, 1)"] {
            let res = e
                .query(&format!(r#"SELECT {expr} AS "X""#), vec![], T0)
                .unwrap();
            assert_eq!(res.rows[0][0], snowmock_core::Value::Null, "{expr}");
            assert!(
                matches!(res.columns[0].ty, snowmock_core::SfType::Varchar { .. }),
                "{expr}: {:?}",
                res.columns[0].ty
            );
            assert!(res.columns[0].nullable, "{expr}");
        }
        // A FLOAT stays a FLOAT.
        assert_eq!(
            value(&e, "trunc(CAST(1.567 AS DOUBLE), 1)"),
            Ok(snowmock_core::Value::Float(1.5))
        );
    }

    #[test]
    fn integer_columns_are_integer_arguments() {
        // `INT` columns are `DECIMAL(38,0)` in the engine (#156).
        let e = engine();
        let res = e
            .query(
                r#"SELECT substr('abcd', "A") AS "S", left('abcd', "A") AS "L", repeat('x', "A") AS "R",
                          lpad('a', "A", '-') AS "P", round(1.25, "A") AS "N"
                   FROM (SELECT CAST(column1 AS DECIMAL(38,0)) AS "A" FROM (VALUES (2), (NULL)))"#,
                vec![],
                T0,
            )
            .unwrap();
        let n = snowmock_core::Value::Null;
        assert_eq!(
            res.rows,
            [
                vec![
                    snowmock_core::Value::Text("bcd".into()),
                    snowmock_core::Value::Text("ab".into()),
                    snowmock_core::Value::Text("xx".into()),
                    snowmock_core::Value::Text("-a".into()),
                    snowmock_core::Value::Number {
                        unscaled: 125,
                        scale: 2
                    },
                ],
                vec![n.clone(), n.clone(), n.clone(), n.clone(), n],
            ]
        );
    }

    #[test]
    fn not_null_arguments_keep_the_result_not_null() {
        let e = engine();
        let sql = r#"SELECT round("A", "A") AS "X" FROM (SELECT CAST(2 AS DECIMAL(38,0)) AS "A")"#;
        let cols = e.describe(sql, vec![], T0).unwrap();
        assert!(!cols[0].nullable);
    }
    #[test]
    fn a_constant_scale_keeps_rounds_result_type() {
        // The column type must have the scale the values have. Before #156 a
        // literal scale typed `round` by it; a wrapped one would not.
        let e = engine();
        for (expr, scale) in [
            ("round(1.234, 2)", 2),
            // Only a plain literal is a constant scale (#197).
            ("round(1.234, CAST(2 AS DECIMAL(38,0)))", 3),
            ("round(1.234, 1.6)", 3),
            ("round(1.234, 100)", 3),
        ] {
            let sql = format!(r#"SELECT {expr} AS "X""#);
            let described = e.describe(&sql, vec![], T0).unwrap();
            let res = e.query(&sql, vec![], T0).unwrap();
            assert_eq!(described, res.columns, "{expr}");
            let snowmock_core::SfType::Number { scale: got, .. } = res.columns[0].ty else {
                panic!("{expr}: {:?}", res.columns[0].ty);
            };
            assert_eq!(got, scale, "{expr}");
            let snowmock_core::Value::Number { scale: value, .. } = res.rows[0][0] else {
                panic!("{expr}: {:?}", res.rows[0][0]);
            };
            assert_eq!(value, scale, "{expr}");
        }
    }
    /// The error `SELECT {expr}` fails with, as code and message.
    fn failure(engine: &crate::Engine, expr: &str) -> (String, String) {
        let err = engine
            .query(&format!(r#"SELECT {expr} AS "X""#), vec![], T0)
            .err()
            .unwrap();
        (err.code, err.message)
    }

    #[test]
    fn floats_and_strings_are_rounded_as_integer_arguments() {
        // Recorded on Snowflake (#183).
        let e = engine();
        let f = |v: &str| format!("CAST({v} AS DOUBLE)");
        for (expr, want) in [
            (format!("substr('abcd', {})", f("2.5")), "cd"),
            (format!("substr('abcd', {})", f("2.4")), "bcd"),
            ("substr('abcd', '2.5')".to_string(), "cd"),
            ("substr('abcd', '2')".into(), "bcd"),
            (format!("left('abcd', {})", f("2.5")), "abc"),
            ("left('abcd', '2')".into(), "ab"),
            (format!("right('abcd', {})", f("2.5")), "bcd"),
            (format!("lpad('a', {}, 'x')", f("3.5")), "xxxa"),
            ("lpad('a', '3', 'x')".into(), "xxa"),
            (format!("repeat('a', {})", f("2.5")), "aaa"),
            ("repeat('ab', '2')".into(), "abab"),
            ("repeat('ab', ' 2 ')".into(), "abab"),
            (format!("split_part('a,b,c', ',', {})", f("2.5")), "c"),
            ("split_part('a,b,c', ',', '2')".into(), "b"),
            ("chr('65')".into(), "A"),
            (format!("chr({})", f("65.5")), "B"),
        ] {
            assert_eq!(value(&e, &expr), text(want), "{expr}");
        }
        let n = |unscaled| Ok(snowmock_core::Value::Number { unscaled, scale: 0 });
        assert_eq!(
            value(&e, &format!("regexp_count('aaa', 'a', {})", f("1.5"))),
            n(2)
        );
        assert_eq!(value(&e, "regexp_count('aaa', 'a', '2')"), n(2));
    }

    #[test]
    fn floats_out_of_range_and_other_strings_fail() {
        // Recorded on Snowflake (#183).
        let e = engine();
        let f = |v: &str| format!("CAST({v} AS DOUBLE)");
        for (expr, code, message) in [
            (
                "substr('abcd', 'x')".to_string(),
                "100038",
                "Numeric value 'x' is not recognized",
            ),
            (
                format!("substr('abcd', {})", f("1e30")),
                "100046",
                "Number out of representable range: type FIXED[SB8](18,0){not null}, value 1e+30",
            ),
            (
                format!("lpad('a', {}, 'x')", f("3e10")),
                "100046",
                "Number out of representable range: type FIXED[SB4](9,0){not null}, value 3e+10",
            ),
            (
                format!("repeat('ab', {})", f("3e10")),
                "100046",
                "Number out of representable range: type FIXED[SB4](9,0){not null}, value 6e+10",
            ),
            (
                format!("split_part('a,b,c', ',', {})", f("3e10")),
                "100046",
                "Number out of representable range: type FIXED[SB4](9,0){nullable}, value 3e+10",
            ),
            // The message shows the count times the string's length.
            (
                "repeat('ab', 3000000000)".into(),
                "100046",
                "Number out of representable range: type FIXED[SB4](28,0){not null}, value 6000000000",
            ),
            (
                "repeat('abc', 3000000000)".into(),
                "100046",
                "Number out of representable range: type FIXED[SB4](28,0){not null}, value 9000000000",
            ),
        ] {
            let (got_code, got_message) = failure(&e, &expr);
            assert_eq!(
                (got_code.as_str(), got_message.as_str()),
                (code, message),
                "{expr}"
            );
        }
    }

    #[test]
    fn constants_that_are_not_integers_fail_to_compile() {
        // Recorded on Snowflake (#183).
        let e = engine();
        assert_eq!(value(&e, "split_part('a,b,c', ',', 2.0)"), text("b"));
        for expr in [
            "split_part('a,b,c', ',', 2.5)",
            "split_part('a,b,c', ',', 3000000000)",
            "split_part('a,b,c', ',', 3000000000.0)",
        ] {
            let (code, message) = failure(&e, expr);
            assert_eq!(code, "001016", "{expr}");
            assert!(
                message.contains("argument 3 to function SPLIT_PART needs to be an integer"),
                "{message}"
            );
        }
        for expr in [
            "round(1.234, -39)",
            "round(1.234, 3000000000)",
            "trunc(1.234, -39)",
            "truncate(1.234, 3000000000)",
        ] {
            let (code, message) = failure(&e, expr);
            assert_eq!(code, "001040", "{expr}");
            assert!(
                message.contains("for function 'ROUND' at position 2"),
                "{message}"
            );
        }
        assert!(
            failure(&e, "round(1.234, 3000000000)")
                .1
                .contains("Invalid value [-1,294,967,296]")
        );
        assert!(
            failure(&e, "round(1.234, -39)")
                .1
                .contains("Invalid value [-39]")
        );
    }

    #[test]
    fn regexp_positions_must_be_positive() {
        // Recorded on Snowflake (#183).
        let e = engine();
        for (expr, message) in [
            (
                "regexp_count('aaa', 'a', 0)",
                "Invalid parameter value: 0. Reason: Position must be positive",
            ),
            (
                "regexp_count('aaa', 'a', -1)",
                "Invalid parameter value: -1. Reason: Position must be positive",
            ),
            (
                "regexp_instr('aaa', 'a', 0)",
                "Invalid parameter value: 0. Reason: Position must be positive",
            ),
            (
                "regexp_instr('aaa', 'a', 1, 0)",
                "Invalid parameter value: 0. Reason: Occurrence must be positive",
            ),
        ] {
            let (code, got) = failure(&e, expr);
            assert_eq!((code.as_str(), got.as_str()), ("100050", message), "{expr}");
        }
    }

    #[test]
    fn a_null_argument_comes_before_a_bad_regexp_position() {
        // Recorded on Snowflake (#631).
        let e = engine();
        for expr in [
            "regexp_count(NULL, 'a', 0)",
            "regexp_count('a', NULL, 0)",
            "regexp_count('a', 'a', 0, NULL)",
            "regexp_instr(NULL, 'a', 1, 0)",
            "regexp_instr('a', 'a', 0, 1, 0, NULL)",
            "regexp_instr('a', 'a', 0, 1, 0, 'c', NULL)",
            "regexp_substr(NULL, 'a', 0)",
            "regexp_substr('a', 'a', NULL, 0)",
            "regexp_substr_all(NULL, 'a', -1, -1)",
            "regexp_replace(NULL, 'a', 'b', 1, -1)",
            "regexp_replace('a', NULL, 'b', 0)",
            "regexp_replace('a', 'a', NULL, 0)",
        ] {
            assert_eq!(value(&e, expr), Ok(snowmock_core::Value::Null), "{expr}");
        }
        for (expr, reason) in [
            (
                "regexp_substr('a', 'a', 0, NULL)",
                "0. Reason: Position must be positive",
            ),
            (
                "regexp_instr('a', 'a', 0, 1, NULL)",
                "0. Reason: Position must be positive",
            ),
            (
                "regexp_replace('a', 'a', 'b', -1, NULL)",
                "-1. Reason: Position must be positive",
            ),
            (
                "regexp_substr_all('a', 'a', 1, 0)",
                "0. Reason: Occurrence must be positive",
            ),
            (
                "regexp_replace('a', 'a', 'b', 1, -1)",
                "-1. Reason: Occurrence must not be negative",
            ),
        ] {
            let (code, got) = failure(&e, expr);
            let expected = format!("Invalid parameter value: {reason}");
            assert_eq!((code.as_str(), got), ("100050", expected), "{expr}");
        }
    }

    #[test]
    fn chr_codes_out_of_range_fail() {
        // Recorded on Snowflake (#183).
        let e = engine();
        for (expr, shown) in [
            ("chr(-1)", "-1"),
            ("chr(1114112)", "1114112"),
            ("chr(55296)", "55296"),
            ("chr(3000000000)", "3000000000"),
            ("chr(CAST(3e10 AS DOUBLE))", "30000000000"),
        ] {
            let (code, message) = failure(&e, expr);
            assert_eq!(code, "100062", "{expr}");
            assert_eq!(
                message,
                format!("Invalid character code {shown} in the CHR input")
            );
        }
        assert_eq!(value(&e, "chr(1114111)"), text("\u{10ffff}"));
        assert_eq!(value(&e, "chr(256)"), text("\u{100}"));
    }

    #[test]
    fn float_and_string_columns_are_integer_arguments() {
        // Recorded on Snowflake (#183): each row is read on its own.
        let e = engine();
        let res = e
            .query(
                r#"SELECT substr('abcd', "F") AS "S", repeat('ab', "T") AS "R", lpad('a', "F", '-') AS "P"
                   FROM (SELECT CAST(column1 AS DOUBLE) AS "F", CAST(column2 AS VARCHAR) AS "T"
                         FROM (VALUES (2.5, '2'), (NULL, NULL), (1.4, ' 1 ')))"#,
                vec![],
                T0,
            )
            .unwrap();
        let t = |s: &str| snowmock_core::Value::Text(s.into());
        let n = snowmock_core::Value::Null;
        assert_eq!(
            res.rows,
            [
                vec![t("cd"), t("abab"), t("--a")],
                vec![n.clone(), n.clone(), n],
                vec![t("abcd"), t("ab"), t("a")],
            ]
        );
        let bad = e.query(
            r#"SELECT repeat('ab', "T") AS "R" FROM (SELECT CAST(column1 AS VARCHAR) AS "T" FROM (VALUES ('2'), ('x')))"#,
            vec![],
            T0,
        );
        assert_eq!(bad.unwrap_err().code, "100038");
    }

    #[test]
    fn a_fractional_repeat_count_sets_the_length() {
        // Recorded on Snowflake (#237): the result is as long as the count
        // times the string's length, rounded half up.
        let e = engine();
        for (expr, want) in [
            ("repeat('ab', 2.4)", "ababa"),
            ("repeat('abc', 0.5)", "ab"),
            ("repeat('ab', 2.5)", "ababa"),
            ("repeat('ab', 1.25)", "aba"),
            ("repeat('abc', 1.5)", "abcab"),
            ("repeat('ab', 0.2)", ""),
            ("repeat('abc', 0.1)", ""),
            ("repeat('abc', -0.5)", ""),
            ("repeat('ab', 2.4::DOUBLE)", "ababa"),
            ("repeat('abc', 0.5::DOUBLE)", "ab"),
            ("repeat('ab', '2.4')", "ababa"),
            ("repeat('ab', 2)", "abab"),
            ("repeat('ab', 2.0)", "abab"),
        ] {
            assert_eq!(value(&e, expr), text(want), "{expr}");
        }
        let res = e
            .query(
                r#"SELECT repeat("S", "N") FROM (SELECT column1 AS "S", CAST(column2 AS DECIMAL(10,1)) AS "N"
                   FROM (VALUES ('ab', 2.4), ('abc', 0.5), ('abc', 2), (NULL, 1.5)))"#,
                vec![],
                T0,
            )
            .unwrap();
        let got: Vec<_> = res.rows.iter().map(|r| r[0].clone()).collect();
        assert_eq!(
            got,
            [
                snowmock_core::Value::Text("ababa".into()),
                snowmock_core::Value::Text("ab".into()),
                snowmock_core::Value::Text("abcabc".into()),
                snowmock_core::Value::Null,
            ]
        );
    }

    #[test]
    fn a_scale_of_minus_38_or_below_fails_at_run_time() {
        // Recorded on Snowflake (#237).
        let e = engine();
        for expr in [
            "round(1.5, -38)",
            "round(1.5, '-38')",
            "trunc(5, '-39')",
            "round(1.5, -39.5)",
            "round(5, CAST(-40 AS DECIMAL(5,0)))",
        ] {
            let (code, _) = failure(&e, expr);
            assert_eq!(code, "100050", "{expr}");
        }
        let (_, message) = failure(&e, "round(1.5, -38)");
        assert_eq!(
            message,
            "Invalid parameter value: -38. Reason: Scale too large"
        );
        let res = e
            .query(
                r#"SELECT round(1.5, "N") FROM (SELECT CAST(column1 AS DECIMAL(38,0)) AS "N" FROM (VALUES (-38)))"#,
                vec![],
                T0,
            )
            .unwrap_err();
        assert_eq!(res.code, "100050");
        assert!(value(&e, "round(1.5, -37)").is_ok());
    }
}
