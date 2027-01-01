//! `BITAND`, `BITOR`, `BITXOR`, `BITNOT`, `BITSHIFTLEFT` and `BITSHIFTRIGHT`,
//! also with `BIT_` names.
//!
//! What Snowflake does (recorded 2026-12-26, #569):
//!
//! - A number, a string or a `VARIANT` is a whole number, rounded half away from
//!   zero. The bits are those of 128-bit two's complement, so a shift to the
//!   left wraps.
//! - Two binary values of different lengths need `'LEFT'` or `'RIGHT'`, the side
//!   that the shorter one is padded on. A shift keeps the length.
//! - The precision of a result follows the digits of the arguments
//!   ([`precision`]).

use std::sync::Arc;

use arrow::array::{Array, ArrayRef, AsArray, BinaryArray, Decimal128Array};
use arrow::compute::cast;
use arrow::compute::kernels::cast_utils::parse_decimal;
use arrow::datatypes::{DataType, Decimal128Type, Field, FieldRef, Float64Type, Metadata};
use datafusion::common::config::ConfigOptions;
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{DFSchema, ScalarValue};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::utils::grouping_set_to_exprlist;
use datafusion::logical_expr::{
    Cast, ColumnarValue, Distinct, Expr, ExprSchemable as _, LogicalPlan, ReturnFieldArgs,
    ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, TryCast, Values, Volatility,
};
use datafusion::optimizer::AnalyzerRule;
use snowmock_core::SfError;

use crate::args::{self, Texts};
use crate::arith;
use crate::ltz::{input_schema, map_named};
use crate::null_args;
use crate::typing::{IsBytes as _, TypeOf as _};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Op {
    And,
    Or,
    Xor,
    Not,
    Left,
    Right,
}

const NAMES: [(Op, &str, &str); 6] = [
    (Op::And, "bitand", "bit_and"),
    (Op::Or, "bitor", "bit_or"),
    (Op::Xor, "bitxor", "bit_xor"),
    (Op::Not, "bitnot", "bit_not"),
    (Op::Left, "bitshiftleft", "bit_shiftleft"),
    (Op::Right, "bitshiftright", "bit_shiftright"),
];

/// The functions, to register.
pub(crate) fn functions() -> impl Iterator<Item = ScalarUDF> {
    // A function for each name, which errors give as it was written.
    let names = NAMES.into_iter();
    names.flat_map(|(op, name, other)| {
        [name, other].map(|name| {
            ScalarUDF::from(Bits {
                op,
                name,
                signature: Signature::user_defined(Volatility::Immutable),
                computed: 0,
                wide: 0,
            })
        })
    })
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Bits {
    op: Op,
    name: &'static str,
    signature: Signature,
    /// The arguments that the engine computes, a bit for each: see [`Widths`].
    computed: u8,
    /// The arguments that come from a cast to an integer name, a bit for each.
    wide: u8,
}

/// Which arguments of a call are computed, a bit for each. The digits of a
/// result come from its literals, and such an argument is none where the result is
/// planned but can be one once the engine has folded it, also one that names a
/// column (`coalesce('1', s)`), which gave the result another type than planned
/// (#1412).
fn computed(args: &[Expr]) -> u8 {
    let computed = |arg: &Expr| !matches!(arg, Expr::Literal(..) | Expr::Column(_));
    let bits = args.iter().take(8).enumerate();
    bits.fold(0, |mask, (at, arg)| mask | (u8::from(computed(arg)) << at))
}

/// The literal at `at`, unless the argument was computed before it was one.
pub(crate) fn literal<'a>(
    args: &ReturnFieldArgs<'a>,
    at: usize,
    computed: u8,
) -> Option<&'a ScalarValue> {
    let was = at < 8 && computed & (1 << at) != 0;
    args.scalar_arguments
        .get(at)
        .copied()
        .flatten()
        .filter(|_| !was)
}

/// Whether `expr`, which reads the columns of `input`, is a `NUMBER(38,0)` that
/// the engine holds as a 64-bit integer: a cast to `INT` or another integer
/// name, and what is made of one. Its 38 digits count in the bit functions
/// (recorded 2026-12-30, #1473), where other integers of the engine, such as a
/// `LENGTH`, have 18 or fewer.
fn from_int_cast(expr: &Expr, input: Option<&LogicalPlan>) -> bool {
    let any = |exprs: &[&Expr]| exprs.iter().any(|e| from_int_cast(e, input));
    match expr {
        // As `engine_cast` of `snowmock-sql` writes it.
        Expr::Cast(Cast { expr, field }) | Expr::TryCast(TryCast { expr, field }) => {
            *field.data_type() == DataType::Int64
                && matches!(
                    &**expr,
                    Expr::Cast(Cast { field, .. }) | Expr::TryCast(TryCast { field, .. })
                        if *field.data_type() == DataType::Decimal128(38, 0)
                )
        }
        Expr::Alias(alias) => any(&[&alias.expr]),
        Expr::Negative(inner) => any(&[inner]),
        Expr::BinaryExpr(b) => any(&[&b.left, &b.right]),
        Expr::Case(case) => {
            let thens = case.when_then_expr.iter().map(|(_, then)| &**then);
            thens
                .chain(case.else_expr.as_deref())
                .any(|e| from_int_cast(e, input))
        }
        Expr::ScalarFunction(f) if matches!(f.func.name(), "abs" | "coalesce" | "nvl") => {
            f.args.iter().any(|e| from_int_cast(e, input))
        }
        Expr::AggregateFunction(f) if matches!(f.func.name(), "min" | "max" | "sum") => {
            f.params.args.first().is_some_and(|e| any(&[e]))
        }
        Expr::WindowFunction(w) => {
            matches!(
                w.fun.name(),
                "min" | "max" | "sum" | "lag" | "lead" | "first_value" | "last_value"
            ) && w.params.args.first().is_some_and(|e| any(&[e]))
        }
        Expr::ScalarSubquery(s) => column_from_int_cast(&s.subquery, 0),
        Expr::Column(column) => input.is_some_and(|input| {
            let at = input.schema().maybe_index_of_column(column);
            at.is_some_and(|at| column_from_int_cast(input, at))
        }),
        _ => false,
    }
}

/// [`from_int_cast`] for the column at `at` of `plan`.
fn column_from_int_cast(plan: &LogicalPlan, at: usize) -> bool {
    let of = |expr: Option<&Expr>, input| expr.is_some_and(|e| from_int_cast(e, Some(input)));
    match plan {
        LogicalPlan::Projection(p) => of(p.expr.get(at), &p.input),
        LogicalPlan::SubqueryAlias(a) => column_from_int_cast(&a.input, at),
        LogicalPlan::Filter(f) => column_from_int_cast(&f.input, at),
        LogicalPlan::Sort(s) => column_from_int_cast(&s.input, at),
        LogicalPlan::Limit(l) => column_from_int_cast(&l.input, at),
        LogicalPlan::Distinct(Distinct::All(input)) => column_from_int_cast(input, at),
        LogicalPlan::Aggregate(a) => {
            // The keys come first, then the calls.
            let keys = a.schema.fields().len() - a.aggr_expr.len();
            match at.checked_sub(keys) {
                Some(call) => of(a.aggr_expr.get(call), &a.input),
                None => grouping_set_to_exprlist(&a.group_expr)
                    .is_ok_and(|keys| of(keys.get(at).copied(), &a.input)),
            }
        }
        LogicalPlan::Window(w) => match at.checked_sub(w.input.schema().fields().len()) {
            Some(call) => of(w.window_expr.get(call), &w.input),
            None => column_from_int_cast(&w.input, at),
        },
        LogicalPlan::Union(u) => u.inputs.iter().any(|i| column_from_int_cast(i, at)),
        LogicalPlan::Join(j) => {
            let left = j.left.schema().fields().len();
            match at.checked_sub(left) {
                Some(right) => column_from_int_cast(&j.right, right),
                None => column_from_int_cast(&j.left, at),
            }
        }
        _ => false,
    }
}

/// Which arguments of a bit function are [`from_int_cast`].
fn wide(args: &[Expr], input: Option<&LogicalPlan>) -> u8 {
    let bits = args.iter().take(8).enumerate();
    bits.fold(0, |mask, (at, arg)| {
        mask | (u8::from(from_int_cast(arg, input)) << at)
    })
}

/// The name of the field of a cast that a conditional adds to bring its number results
/// to one type, which is not one that the statement wrote. Only [`int_casts`] reads it,
/// and takes it away.
const COMMON: &str = "snowmock_common";

/// `value`, a result of a conditional, as `ty`, the type that they share.
pub(crate) fn common_cast(value: Expr, ty: DataType, schema: &DFSchema) -> Result<Expr> {
    let (_, source) = value.to_field(schema)?;
    Ok(marked_cast(value, ty, source.metadata().clone()))
}

/// The cast of [`common_cast`]. The engine takes the metadata of the result from a named
/// field, so it has that of the value, as the result of a plain cast does.
fn marked_cast(value: Expr, ty: DataType, metadata: Metadata) -> Expr {
    let field = Field::new(COMMON, ty, true).with_metadata(metadata);
    Expr::Cast(Cast::new_from_field(Box::new(value), Arc::new(field)))
}

/// The name of the field of a cast whose precision was planned from that of its value,
/// as `ABS` and `ROUND` add them. It is for [`int_casts`] too.
const DERIVED: &str = "snowmock_derived";

/// [`DERIVED`] for the cast of a call's result, whose precision was planned from that of
/// the call's first argument: the result alone can have fewer digits, as the engine's
/// `FLOOR` of a value with places.
const OF_CALL: &str = "snowmock_of_call";

/// `value` as `ty`, a type that follows from its own.
pub(crate) fn derived_cast(value: Expr, ty: DataType, schema: &DFSchema) -> Result<Expr> {
    named_cast(DERIVED, value, ty, schema)
}

/// `call` as `ty`, a type that follows from that of its first argument.
pub(crate) fn call_cast(call: Expr, ty: DataType, schema: &DFSchema) -> Result<Expr> {
    named_cast(OF_CALL, call, ty, schema)
}

/// A cast that [`int_casts`] reads. As a plain cast it is NULL where the value can be.
fn named_cast(name: &str, value: Expr, ty: DataType, schema: &DFSchema) -> Result<Expr> {
    let (_, source) = value.to_field(schema)?;
    let field = Field::new(name, ty, source.is_nullable());
    let field = field.with_metadata(source.metadata().clone());
    Ok(Expr::Cast(Cast::new_from_field(
        Box::new(value),
        Arc::new(field),
    )))
}

/// Gives the [`derived_cast`] or [`call_cast`] `expr` 38 digits where what its precision
/// follows from has them now.
fn widen_derived(expr: &mut Expr, schema: &DFSchema) -> Result<bool> {
    let Expr::Cast(cast) = expr else {
        return Ok(false);
    };
    let field = &cast.field;
    let DataType::Decimal128(precision, scale) = *field.data_type() else {
        return Ok(false);
    };
    let source = match (field.name().as_str(), cast.expr.as_ref()) {
        (OF_CALL, Expr::ScalarFunction(call)) => call.args.first(),
        (DERIVED | OF_CALL, value) => Some(value),
        _ => None,
    };
    let Some(source) = source.filter(|_| precision < arith::MAX_PRECISION) else {
        return Ok(false);
    };
    if !matches!(
        source.type_of(schema)?,
        DataType::Decimal128(arith::MAX_PRECISION, _)
    ) {
        return Ok(false);
    }
    let ty = DataType::Decimal128(arith::MAX_PRECISION, scale);
    cast.field = Arc::new(field.as_ref().clone().with_data_type(ty));
    Ok(true)
}

/// `plan` with plain casts in place of those of [`common_cast`], [`derived_cast`] and
/// [`call_cast`].
fn unmarked(plan: LogicalPlan) -> Result<LogicalPlan> {
    plan.transform_up_with_subqueries(|node| {
        map_named(node, |expr| {
            expr.transform_up(|expr| {
                Ok(match expr {
                    Expr::Cast(c)
                        if matches!(c.field.name().as_str(), COMMON | DERIVED | OF_CALL) =>
                    {
                        Transformed::yes(Expr::Cast(Cast::new(c.expr, c.field.data_type().clone())))
                    }
                    other => Transformed::no(other),
                })
            })
        })
    })
    .map(|t| t.data)
}

/// Gives the results of the conditional `expr` 38 digits where one of them has them now:
/// they were brought to one type before the bit function among them was widened
/// (recorded 2027-01-01, #1599).
fn widen_common(expr: &mut Expr, schema: &DFSchema) -> Result<bool> {
    let mut results: Vec<&mut Expr> = match expr {
        Expr::Case(case) => {
            let thens = case
                .when_then_expr
                .iter_mut()
                .map(|(_, then)| then.as_mut());
            thens.chain(case.else_expr.as_deref_mut()).collect()
        }
        Expr::ScalarFunction(f)
            if matches!(
                f.func.name(),
                "coalesce" | "nvl" | "nvl2" | "nullif" | "snowmock_zero_if_null"
            ) =>
        {
            // `NVL2` tests its first argument and returns one of the others.
            let tested = usize::from(f.func.name() == "nvl2");
            f.args.iter_mut().skip(tested).collect()
        }
        _ => return Ok(false),
    };
    let narrow = |e: &Expr| match e {
        Expr::Cast(c) if c.field.name() == COMMON => match c.field.data_type() {
            DataType::Decimal128(p, s) if *p < arith::MAX_PRECISION => {
                Some((c.expr.clone(), *s, c.field.metadata().clone()))
            }
            _ => None,
        },
        _ => None,
    };
    let mut full = false;
    for result in &results {
        let value = match result {
            Expr::Cast(c) if c.field.name() == COMMON => c.expr.as_ref(),
            other => other,
        };
        let ty = value.type_of(schema)?;
        full |= matches!(ty, DataType::Decimal128(arith::MAX_PRECISION, _));
    }
    let mut changed = false;
    for result in &mut results {
        if full && let Some((value, scale, metadata)) = narrow(result) {
            let ty = DataType::Decimal128(arith::MAX_PRECISION, scale);
            **result = marked_cast(*value, ty, metadata);
            changed = true;
        }
    }
    Ok(changed)
}

/// `plan` with what [`wide`] says of each bit function. A wider result changes
/// the types that are planned, so this is done while the statement is planned,
/// not by [`Widths`], which keeps them.
pub(crate) fn int_casts(plan: LogicalPlan) -> Result<LogicalPlan> {
    // The engine reads a recursive CTE by the types it had before it recurses,
    // so one that widens them would fail: such a statement keeps them.
    let mut recursive = false;
    plan.apply_with_subqueries(|node| {
        recursive |= matches!(node, LogicalPlan::RecursiveQuery(_));
        Ok(TreeNodeRecursion::Continue)
    })?;
    if recursive {
        return unmarked(plan);
    }
    let mut widened = false;
    let marked = plan.transform_up_with_subqueries(|node| {
        let input = match node.inputs().as_slice() {
            [input] => Some((*input).clone()),
            _ => None,
        };
        let schema = input_schema(&node)?;
        let mut node = map_named(node, |expr| {
            expr.transform_up(|expr| {
                let mut expr = of_int_casts(expr, input.as_ref(), &mut widened);
                // The arithmetic over a widened result, also in the nodes above.
                if widened {
                    expr.transformed |= widen_common(&mut expr.data, &schema)?;
                    expr.transformed |= widen_derived(&mut expr.data, &schema)?;
                    if let Expr::ScalarFunction(call) = &mut expr.data {
                        expr.transformed |= arith::widen(call, &schema);
                    }
                }
                Ok(expr)
            })
        })?;
        // Which the node above reads.
        if widened {
            node.data = match node.data.recompute_schema()? {
                LogicalPlan::Values(values) => LogicalPlan::Values(retyped(values)?),
                plan => plan,
            };
        }
        Ok(node)
    })?;
    unmarked(marked.data)
}

/// `values` with the types of its first row in the columns of numbers, which the
/// engine keeps when it recomputes the schema.
fn retyped(mut values: Values) -> Result<Values> {
    let Some(row) = values.values.first() else {
        return Ok(values);
    };
    let empty = DFSchema::empty();
    let mut fields = Vec::with_capacity(row.len());
    for ((qualifier, field), value) in values.schema.iter().zip(row) {
        let mut field = Arc::clone(field);
        if let DataType::Decimal128(..) = field.data_type()
            && let ty @ DataType::Decimal128(..) = value.type_of(&empty)?
        {
            field = Arc::new(field.as_ref().clone().with_data_type(ty));
        }
        fields.push((qualifier.cloned(), field));
    }
    let metadata = values.schema.metadata().clone();
    values.schema = Arc::new(DFSchema::new_with_metadata(fields, metadata)?);
    Ok(values)
}

fn of_int_casts(expr: Expr, input: Option<&LogicalPlan>, widened: &mut bool) -> Transformed<Expr> {
    let Expr::ScalarFunction(mut call) = expr else {
        return Transformed::no(expr);
    };
    let wrapped = null_args::wrapped(&call.func);
    let udf = wrapped.unwrap_or(&call.func).inner();
    let bits = udf.downcast_ref::<Bits>();
    let Some((bits, wide)) = bits.map(|b| (b, wide(&call.args, input))) else {
        return Transformed::no(Expr::ScalarFunction(call));
    };
    if wide == 0 {
        return Transformed::no(Expr::ScalarFunction(call));
    }
    *widened = true;
    let marked = ScalarUDF::from(Bits {
        wide,
        signature: bits.signature.clone(),
        ..*bits
    });
    call.func = Arc::new(match wrapped {
        Some(_) => null_args::wrap(Arc::new(marked)),
        None => marked,
    });
    Transformed::yes(Expr::ScalarFunction(call))
}

/// Keeps what [`computed`] says of each call before anything is folded.
#[derive(Debug)]
pub(crate) struct Widths;

impl AnalyzerRule for Widths {
    fn name(&self) -> &'static str {
        "snowmock_bit_widths"
    }

    fn analyze(&self, plan: LogicalPlan, _config: &ConfigOptions) -> Result<LogicalPlan> {
        plan.transform_up_with_subqueries(|node| {
            node.map_expressions(|expr| expr.transform_up(|expr| Ok(marked(expr))))
        })
        .map(|t| t.data)
    }
}

fn marked(expr: Expr) -> Transformed<Expr> {
    let Expr::ScalarFunction(mut call) = expr else {
        return Transformed::no(expr);
    };
    let mask = computed(&call.args);
    // Behind what makes it nullable.
    let wrapped = null_args::wrapped(&call.func);
    let udf = wrapped.unwrap_or(&call.func).inner();
    let marked = if mask == 0 {
        None
    } else if let Some(bits) = udf.downcast_ref::<Bits>() {
        Some(ScalarUDF::from(Bits {
            computed: mask,
            signature: bits.signature.clone(),
            ..*bits
        }))
    } else {
        crate::bit_funcs::marked(udf.as_ref(), mask)
    };
    let Some(marked) = marked else {
        return Transformed::no(Expr::ScalarFunction(call));
    };
    call.func = Arc::new(match wrapped {
        Some(_) => null_args::wrap(Arc::new(marked)),
        None => marked,
    });
    Transformed::yes(Expr::ScalarFunction(call))
}

fn failed(error: SfError) -> DataFusionError {
    DataFusionError::External(Box::new(error))
}

fn parameter(value: &str, reason: &str) -> DataFusionError {
    let message = format!("Invalid parameter value: {value}. Reason: {reason}");
    failed(SfError::new("100050", "22023", message))
}

fn out_of_range(value: &str) -> DataFusionError {
    let message = format!("Numeric value '{value}' is out of range");
    failed(SfError::new("100039", "22003", message))
}

/// Whether `ty` is one that is read as a whole number.
pub(crate) fn is_number(ty: &DataType) -> bool {
    ty.is_integer()
        || ty.is_floating()
        || ty.is_string()
        || matches!(ty, DataType::Decimal128(..) | DataType::Null)
}

/// `unscaled / 10^scale`, rounded half away from zero.
fn rounded(unscaled: i128, scale: i8) -> i128 {
    let Ok(scale) = u32::try_from(scale) else {
        return unscaled;
    };
    let unit = 10_i128.pow(scale);
    let (whole, rest) = (unscaled / unit, unscaled % unit);
    whole
        + i128::from(rest.unsigned_abs() >= unit.unsigned_abs().div_ceil(2) && rest != 0)
            * rest.signum()
}

/// A string as a whole number, rounded half away from zero.
fn parsed(text: &str) -> Result<i128> {
    parse_decimal::<Decimal128Type>(text.trim(), 38, 0)
        .map_err(|_| failed(crate::cast::numeric_not_recognized(text)))
}

/// The values of `array` as whole numbers.
pub(crate) fn wholes(array: &ArrayRef) -> Result<Vec<Option<i128>>> {
    let ty = array.data_type();
    Ok(match ty {
        DataType::Decimal128(_, scale) => {
            let values = array.as_primitive::<Decimal128Type>().iter();
            values.map(|v| v.map(|v| rounded(v, *scale))).collect()
        }
        ty if ty.is_floating() => {
            let array = cast(array, &DataType::Float64)?;
            let values = array.as_primitive::<Float64Type>().iter();
            values
                .map(|v| v.map(|v| float(v.round())).transpose())
                .collect::<Result<_>>()?
        }
        ty if ty.is_string() => {
            let array = cast(array, &DataType::Utf8)?;
            let values = array.as_string::<i32>().iter();
            values
                .map(|v| v.map(parsed).transpose())
                .collect::<Result<_>>()?
        }
        DataType::Null => vec![None; array.len()],
        _ => {
            let array = cast(array, &DataType::Decimal128(38, 0))?;
            array.as_primitive::<Decimal128Type>().iter().collect()
        }
    })
}

#[allow(clippy::cast_possible_truncation)]
fn float(value: f64) -> Result<i128> {
    if value.is_finite() && value.abs() < 1.7e38 {
        Ok(value as i128)
    } else {
        Err(out_of_range(&value.to_string()))
    }
}

/// The digits of `value`.
fn digits(value: i128) -> u8 {
    let log = value.unsigned_abs().checked_ilog10().unwrap_or(0);
    u8::try_from(log + 1).unwrap_or(38)
}

/// The digits that an argument counts for. A number counts those before its
/// point. A string constant counts its own, a string from a column 13, those of
/// a `NUMBER(18,5)`, and a `FLOAT` and a NULL none. In `BITOR` every argument
/// that is no exact number counts 18.
pub(crate) fn counted(ty: &DataType, constant: Option<&ScalarValue>, or: bool) -> u8 {
    match ty {
        DataType::Decimal128(p, s) => p.saturating_sub(u8::try_from(*s).unwrap_or(0)),
        ty if ty.is_integer() => {
            let constant = constant.and_then(|v| v.cast_to(&DataType::Decimal128(38, 0)).ok());
            match constant {
                Some(ScalarValue::Decimal128(Some(n), ..)) => digits(n),
                _ => 18,
            }
        }
        _ if or => 18,
        ty if ty.is_string() => match constant.and_then(|v| v.try_as_str().flatten()) {
            Some(text) => parsed(text).map_or(13, digits),
            None => 13,
        },
        _ => 0,
    }
}

/// The precision of a result: `BITOR` one more than the longest argument, the
/// others the longest and 2 at least. A shift to the left has all 38.
fn precision(op: Op, args: &ReturnFieldArgs, computed: u8, wide: u8) -> u8 {
    if op == Op::Left {
        return 38;
    }
    let or = op == Op::Or;
    let longest = args
        .arg_fields
        .iter()
        .enumerate()
        .map(|(i, field)| {
            let ty = field.data_type();
            if i < 8 && wide & (1 << i) != 0 && ty.is_integer() {
                38
            } else {
                counted(ty, literal(args, i, computed), or)
            }
        })
        .max()
        .unwrap_or(0);
    if or {
        longest.saturating_add(1).min(38)
    } else {
        longest.clamp(2, 38)
    }
}

/// `value` shifted by `by` places, which is not negative.
fn shifted(op: Op, value: i128, by: i128) -> i128 {
    let by = u32::try_from(by).unwrap_or(u32::MAX);
    if op == Op::Left {
        value
            .cast_unsigned()
            .checked_shl(by)
            .unwrap_or(0)
            .cast_signed()
    } else {
        value >> by.min(127)
    }
}

/// The bits of `bytes`, the first the highest, shifted by `by` places.
fn shifted_bytes(op: Op, bytes: &[u8], by: i128) -> Vec<u8> {
    let length = bytes.len();
    let Some(by) = usize::try_from(by).ok().filter(|by| *by / 8 < length) else {
        return vec![0; length];
    };
    let (skip, bits) = (by / 8, by % 8);
    let at = |i: Option<usize>| i.and_then(|i| bytes.get(i)).copied().unwrap_or(0);
    (0..length)
        .map(|i| {
            let (near, far) = if op == Op::Left {
                (at(Some(i + skip)), at(Some(i + skip + 1)))
            } else {
                (at(i.checked_sub(skip)), at(i.checked_sub(skip + 1)))
            };
            match (bits, op) {
                (0, _) => near,
                (_, Op::Left) => (near << bits) | (far >> (8 - bits)),
                _ => (near >> bits) | (far << (8 - bits)),
            }
        })
        .collect()
}

fn shift_count(by: i128) -> Result<i128> {
    if by < 0 {
        let reason = "shift parameter must be greater or equal to zero";
        return Err(parameter(&by.to_string(), reason));
    }
    Ok(by)
}

/// `a` and `b` joined by `op`.
fn joined<T>(op: Op, a: T, b: T) -> T
where
    T: std::ops::BitAnd<Output = T> + std::ops::BitOr<Output = T> + std::ops::BitXor<Output = T>,
{
    match op {
        Op::And => a & b,
        Op::Or => a | b,
        _ => a ^ b,
    }
}

/// `a` and `b` of the same length, with the shorter one padded on the side that
/// `mode` names.
fn joined_bytes(op: Op, a: &[u8], b: &[u8], mode: Option<&str>) -> Result<Vec<u8>> {
    let left = match mode {
        Some(mode) if mode.eq_ignore_ascii_case("left") => true,
        Some(mode) if mode.eq_ignore_ascii_case("right") => false,
        Some(mode) => {
            let reason = "Only [left | right] is allowed.";
            return Err(parameter(&mode.to_ascii_uppercase(), reason));
        }
        None if a.len() != b.len() => {
            let message = format!(
                "The lengths of two variable-sized fields do not match: first length {}, second \
                 length {}",
                a.len(),
                b.len()
            );
            return Err(failed(SfError::new("100544", "22026", message)));
        }
        None => true,
    };
    let length = a.len().max(b.len());
    let padded = |x: &[u8]| {
        let mut out = vec![0; length];
        let from = if left { length - x.len() } else { 0 };
        out[from..from + x.len()].copy_from_slice(x);
        out
    };
    let pairs = padded(a).into_iter().zip(padded(b));
    Ok(pairs.map(|(a, b)| joined(op, a, b)).collect())
}

impl Bits {
    fn binary(&self, call: &ScalarFunctionArgs, rows: usize) -> Result<ArrayRef> {
        let bytes = |at: usize| -> Result<ArrayRef> {
            let array = call.args[at].to_array(rows)?;
            Ok(cast(&array, &DataType::Binary)?)
        };
        let first = bytes(0)?;
        let first = first.as_binary::<i32>();
        let value = |array: &BinaryArray, row: usize| {
            array.is_valid(row).then(|| array.value(row).to_vec())
        };
        let out: Vec<Option<Vec<u8>>> = match self.op {
            Op::Not => (0..rows)
                .map(|row| value(first, row).map(|a| a.iter().map(|x| !x).collect()))
                .collect(),
            Op::Left | Op::Right => {
                let by = wholes(&call.args[1].to_array(rows)?)?;
                (0..rows)
                    .map(|row| match (value(first, row), by[row]) {
                        (Some(a), Some(by)) => {
                            Ok(Some(shifted_bytes(self.op, &a, shift_count(by)?)))
                        }
                        _ => Ok(None),
                    })
                    .collect::<Result<_>>()?
            }
            _ => {
                let second = bytes(1)?;
                let second = second.as_binary::<i32>();
                let mode = call.args.get(2).map(Texts::new).transpose()?;
                (0..rows)
                    .map(|row| {
                        let (Some(a), Some(b)) = (value(first, row), value(second, row)) else {
                            return Ok(None);
                        };
                        let mode = match &mode {
                            None => None,
                            Some(mode) => match mode.get(row) {
                                Some(mode) => Some(mode),
                                None => return Ok(None),
                            },
                        };
                        joined_bytes(self.op, &a, &b, mode).map(Some)
                    })
                    .collect::<Result<_>>()?
            }
        };
        Ok(Arc::new(
            out.iter().map(Option::as_deref).collect::<BinaryArray>(),
        ))
    }

    fn numbers(&self, call: &ScalarFunctionArgs, rows: usize) -> Result<ArrayRef> {
        let DataType::Decimal128(precision, _) = call.return_field.data_type() else {
            return datafusion::common::internal_err!("{} gives a number", self.name());
        };
        let read = |at: usize| wholes(&call.args[at].to_array(rows)?);
        let first = read(0)?;
        let out: Vec<Option<i128>> = if self.op == Op::Not {
            first.into_iter().map(|a| a.map(|a| !a)).collect()
        } else {
            let second = read(1)?;
            first
                .into_iter()
                .zip(second)
                .map(|(a, b)| match (a, b) {
                    (Some(a), Some(b)) if matches!(self.op, Op::Left | Op::Right) => {
                        Ok(Some(shifted(self.op, a, shift_count(b)?)))
                    }
                    (Some(a), Some(b)) => Ok(Some(joined(self.op, a, b))),
                    _ => Ok(None),
                })
                .collect::<Result<_>>()?
        };
        let out: Decimal128Array = out.into_iter().collect();
        Ok(Arc::new(out.with_precision_and_scale(*precision, 0)?))
    }
}

impl ScalarUDFImpl for Bits {
    fn name(&self) -> &'static str {
        self.name
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn coerce_types(&self, types: &[DataType]) -> Result<Vec<DataType>> {
        Ok(types.to_vec())
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        datafusion::common::internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let name = self.name().to_ascii_uppercase();
        let got = args.arg_fields.len();
        let (least, most) = match self.op {
            Op::Not => (1, 1),
            Op::Left | Op::Right => (2, 2),
            _ => (2, 3),
        };
        if !(least..=most).contains(&got) {
            let expected = if got < least { least } else { most };
            return Err(failed(args::arity(&name, expected, got)));
        }
        let ty = |at: usize| args.arg_fields[at].data_type();
        let binary = ty(0).is_bytes() || (got > 1 && ty(1).is_bytes());
        let fits = |ty: &DataType| ty.is_bytes() || *ty == DataType::Null;
        let takes = match self.op {
            Op::Not => ty(0).is_bytes() || is_number(ty(0)),
            Op::Left | Op::Right => (ty(0).is_bytes() || is_number(ty(0))) && is_number(ty(1)),
            _ if binary => {
                fits(ty(0))
                    && fits(ty(1))
                    && (got < 3 || ty(2).is_string() || *ty(2) == DataType::Null)
            }
            _ => got == 2 && is_number(ty(0)) && is_number(ty(1)),
        };
        if !takes {
            return Err(failed(crate::variant::invalid_types(&name, &args)));
        }
        let ty = if binary {
            DataType::Binary
        } else {
            DataType::Decimal128(precision(self.op, &args, self.computed, self.wide), 0)
        };
        Ok(Arc::new(Field::new(self.name(), ty, true)))
    }

    fn invoke_with_args(&self, call: ScalarFunctionArgs) -> Result<ColumnarValue> {
        args::result(&call.args, call.number_rows, |rows| {
            if call.return_field.data_type().is_bytes() {
                self.binary(&call, rows)
            } else {
                self.numbers(&call, rows)
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_half_is_rounded_away_from_zero() {
        for (unscaled, scale, whole) in [
            (15, 1, 2),
            (-15, 1, -2),
            (14, 1, 1),
            (-14, 1, -1),
            (5, 2, 0),
            (50, 2, 1),
            (7, 0, 7),
        ] {
            assert_eq!(rounded(unscaled, scale), whole, "{unscaled} {scale}");
        }
    }

    #[test]
    fn bytes_are_shifted_as_one_number() {
        let bytes = [0x00, 0xff, 0x81];
        let whole = 0x0000_ff81_u32;
        for by in 0..30 {
            let left = (u64::from(whole) << by) & 0xff_ffff;
            let right = whole.checked_shr(by).unwrap_or(0);
            let number = |out: Vec<u8>| out.iter().fold(0_u32, |n, b| n << 8 | u32::from(*b));
            let by = i128::from(by);
            assert_eq!(
                u64::from(number(shifted_bytes(Op::Left, &bytes, by))),
                left,
                "{by}"
            );
            assert_eq!(number(shifted_bytes(Op::Right, &bytes, by)), right, "{by}");
        }
    }
}
