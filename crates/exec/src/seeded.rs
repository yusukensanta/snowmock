//! `UNIFORM`, `RANDSTR`, `NORMAL` and `ZIPF`, whose values depend on a seed, and `SEQ1`,
//! `SEQ2`, `SEQ4` and `SEQ8`, which count rows.
//!
//! One seed gives the same value each time, and here the value that Snowflake
//! gives. That was worked out from recorded values (2026-12-26): the generator is
//! the 64-bit linear congruential one of Knuth's MMIX, started at the seed times
//! 2^64 divided by the golden ratio. What is made of its numbers is what the C++
//! library does:
//!
//! - `RANDSTR`: each number times 62, divided by 2^64, is a place in
//!   `0-9a-zA-Z`.
//! - `UNIFORM` over whole numbers: the range is a power of two and takes the
//!   number's first bits, or the numbers are cut into as many equal parts as the
//!   range has values, and one beyond the last part is drawn again. Numbers with
//!   places are whole numbers of the last place. Over a `FLOAT` it is a number
//!   divided by 2^64, stretched.
//! - `NORMAL`: the polar method, of whose two values the second counts.
//! - `ZIPF(alpha, n, seed)`: the first of 1 to `n` up to which the weights
//!   `k^-alpha` make at least the share of their sum that a number divided by
//!   2^64 is (2026-12-28, #1204).
//!
//! A `SEQn` counts from 0 the rows that its place in the statement sees, and starts
//! again when its bytes are full: `SEQ1` after 127, with a sign (`SEQ1(1)`) at -128.

use crate::instants::is_temporal;
use crate::typing::{IsBytes as _, TypeOf as _};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use arrow::array::{Array, ArrayRef, AsArray, Decimal128Array, Float64Array, StringBuilder};
use arrow::datatypes::{DataType, Decimal128Type, Field, FieldRef};
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{DFSchema, ScalarValue, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::expr::{Cast, ScalarFunction};
use datafusion::logical_expr::{
    ColumnarValue, Expr, Operator, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl,
    Signature, TypeSignature, Volatility,
};
use snowmock_core::SfError;

use crate::mixed_bytes;
use crate::variant::Kind;

const CHARACTERS: &[u8; 62] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
/// The longest `RANDSTR`.
const LONGEST: i64 = 134_217_728;

fn sf(code: &str, sqlstate: &str, message: impl Into<String>) -> DataFusionError {
    DataFusionError::External(Box::new(SfError::new(code, sqlstate, message)))
}

fn invalid(value: &str, reason: &str) -> DataFusionError {
    let message = format!("Invalid parameter value: {value}. Reason: {reason}");
    sf("100050", "22023", message)
}

/// The generator.
struct Numbers(u64);

impl Numbers {
    fn seeded(seed: i64) -> Self {
        Self(seed.cast_unsigned().wrapping_mul(0x9E37_79B9_7F4A_7C15))
    }

    fn next(&mut self) -> u64 {
        let number = self.0;
        self.0 = number
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        number
    }

    /// A number from 0 to below 1.
    #[allow(clippy::cast_precision_loss)] // rounds as Snowflake does
    fn fraction(&mut self) -> f64 {
        self.next() as f64 / 18_446_744_073_709_551_616.0
    }

    /// A number from 0 to `most`.
    fn up_to(&mut self, most: u64) -> u64 {
        let Some(values) = most.checked_add(1) else {
            return self.next();
        };
        if values.is_power_of_two() {
            let bits = values.trailing_zeros();
            return self.next().checked_shr(64 - bits).unwrap_or(0);
        }
        let part = u64::MAX / values;
        loop {
            let number = self.next();
            if number < values * part {
                return number / part;
            }
        }
    }

    /// [`Self::up_to`] for a range that can have more than 64 bits.
    fn up_to_wide(&mut self, most: u128) -> u128 {
        if let Ok(most) = u64::try_from(most) {
            return self.up_to(most).into();
        }
        let high = u64::try_from(most >> 64).unwrap_or(u64::MAX);
        loop {
            let low = u128::from(self.next());
            let number = (u128::from(self.up_to(high)) << 64) | low;
            if number <= most {
                return number;
            }
        }
    }

    fn normal(&mut self) -> f64 {
        loop {
            let x = 2.0 * self.fraction() - 1.0;
            let y = 2.0 * self.fraction() - 1.0;
            let r = x * x + y * y;
            if r > 0.0 && r <= 1.0 {
                return y * (-2.0 * r.ln() / r).sqrt();
            }
        }
    }
}

/// The functions to register in every engine session.
pub(crate) fn functions() -> impl Iterator<Item = ScalarUDF> {
    let seeded = Which::ALL.into_iter().map(|which| {
        ScalarUDF::from(Seeded {
            which,
            signature: any_arguments(Volatility::Immutable),
        })
    });
    let counters = Width::ALL.into_iter().map(counter);
    seeded.chain(counters)
}

fn any_arguments(volatility: Volatility) -> Signature {
    let any = vec![TypeSignature::VariadicAny, TypeSignature::Nullary];
    Signature::one_of(any, volatility)
}

/// Whether `expr` has a `SEQn`, which must be reached by every row.
pub(crate) fn has_counter(expr: &Expr) -> Result<bool> {
    expr.exists(|e| Ok(matches!(e, Expr::ScalarFunction(f) if Width::of(f.func.name()).is_some())))
}

/// Fails for a `SEQn` that not every row reaches. On Snowflake it counts all rows,
/// and the engine gives a branch only its own.
/// The sides of an `AND` or `OR` after the first are such branches too. In a
/// `condition`, that of a `WHERE`, Snowflake has the second half of a range count the
/// rows that the first leaves, and the engine doesn't.
fn no_counter_in_a_branch(expr: &Expr, condition: bool) -> Result<()> {
    let refuse = |branch: &Expr| {
        if has_counter(branch)? {
            return Err(DataFusionError::External(Box::new(SfError::not_supported(
                "a SEQ1, SEQ2, SEQ4 or SEQ8 in a branch of a conditional, an AND or an OR",
            ))));
        }
        Ok(())
    };
    expr.apply(|e| {
        match e {
            Expr::Case(case) => {
                for (i, (when, then)) in case.when_then_expr.iter().enumerate() {
                    if i > 0 {
                        refuse(when)?;
                    }
                    refuse(then)?;
                }
                case.else_expr.as_deref().map_or(Ok(()), refuse)?;
            }
            Expr::BinaryExpr(b) if matches!(b.op, Operator::And | Operator::Or) => {
                refuse(&b.right)?;
            }
            Expr::Between(range) => {
                refuse(&range.high)?;
                if condition {
                    refuse(&range.expr)?;
                }
            }
            Expr::ScalarFunction(f)
                if matches!(
                    f.func.name(),
                    "coalesce" | "nvl" | "ifnull" | "nvl2" | "iff"
                ) =>
            {
                f.args.iter().skip(1).try_for_each(refuse)?;
            }
            _ => {}
        }
        Ok(TreeNodeRecursion::Continue)
    })
    .map(drop)
}

/// `expr`, a `condition` or not, with each call of one of the functions in it prepared
/// ([`prepare`]).
pub(crate) fn prepared(
    expr: Expr,
    schema: &DFSchema,
    condition: bool,
) -> Result<Transformed<Expr>> {
    no_counter_in_a_branch(&expr, condition)?;
    expr.transform_up(|mut expr| {
        let changed = match &mut expr {
            Expr::ScalarFunction(f) => prepare(f, schema)?,
            _ => false,
        };
        Ok(Transformed::new_transformed(expr, changed))
    })
}

/// Checks the arguments of a call of one of the functions and converts them, and
/// gives a `SEQn` a counter of its own. Whether that changed the call.
fn prepare(f: &mut ScalarFunction, schema: &DFSchema) -> Result<bool> {
    if let Some(width) = Width::of(f.func.name()) {
        f.func = Arc::new(counter(width));
        if let Some(sign) = f.args.first_mut() {
            whole(sign, schema)?;
        }
        return Ok(true);
    }
    let Some(which) = Which::of(f.func.name()) else {
        return Ok(false);
    };
    if f.args.len() != which.arguments() {
        let shown = which.name().to_ascii_uppercase();
        return Err(mixed_bytes::no_such_arguments(&shown, &f.args, schema)?);
    }
    for arg in &f.args {
        let ty = arg.type_of(schema)?;
        let container = matches!(Kind::of(&ty), Some(Kind::Array | Kind::Object));
        if ty == DataType::Boolean || is_temporal(&ty) || ty.is_bytes() || container {
            let shown = which.name().to_ascii_uppercase();
            return Err(mixed_bytes::no_such_arguments(&shown, &f.args, schema)?);
        }
    }
    let Some((seed, parameters)) = f.args.split_last_mut() else {
        return Ok(false);
    };
    whole(seed, schema)?;
    match which {
        Which::RandStr => whole(&mut parameters[0], schema)?,
        Which::Zipf => {
            // A string or a FLOAT `n` is read as a FLOAT, to tell a whole one.
            for (i, parameter) in parameters.iter_mut().enumerate() {
                let ty = parameter.type_of(schema)?;
                if i == 0 || !(ty.is_integer() || ty.is_decimal() || ty.is_null()) {
                    read_as(parameter, DataType::Float64);
                }
            }
        }
        Which::Uniform | Which::Normal => {
            for (i, parameter) in parameters.iter().enumerate() {
                if !parameter.column_refs().is_empty() || parameter.is_volatile() {
                    let shown = which.name().to_ascii_uppercase();
                    let found = mixed_bytes::written(parameter);
                    let message = format!(
                        "SQL compilation error:\nargument {} to function {shown} needs to be constant, found '{found}'",
                        i + 1
                    );
                    return Err(sf("001015", "22023", message));
                }
            }
            let types = parameters
                .iter()
                .map(|p| p.type_of(schema))
                .collect::<Result<Vec<_>>>()?;
            let fixed = |t: &DataType| t.is_integer() || t.is_decimal() || t.is_null();
            if which == Which::Normal || !types.iter().all(fixed) {
                for parameter in parameters {
                    read_as(parameter, DataType::Float64);
                }
            }
        }
    }
    Ok(true)
}

fn read_as(value: &mut Expr, ty: DataType) {
    let inner = std::mem::take(value);
    *value = Expr::Cast(Cast::new(Box::new(inner), ty));
}

/// Reads `value` as a whole number.
fn whole(value: &mut Expr, schema: &DFSchema) -> Result<()> {
    let ty = value.type_of(schema)?;
    if !ty.is_integer() && !matches!(ty, DataType::Decimal128(_, 0)) {
        read_as(value, DataType::Decimal128(38, 0));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Which {
    Uniform,
    RandStr,
    Normal,
    Zipf,
}

impl Which {
    const ALL: [Self; 4] = [Self::Uniform, Self::RandStr, Self::Normal, Self::Zipf];

    const fn name(self) -> &'static str {
        match self {
            Self::Uniform => "uniform",
            Self::RandStr => "randstr",
            Self::Normal => "normal",
            Self::Zipf => "zipf",
        }
    }

    fn of(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|which| which.name() == name)
    }

    const fn arguments(self) -> usize {
        match self {
            Self::RandStr => 2,
            _ => 3,
        }
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Seeded {
    which: Which,
    signature: Signature,
}

fn digits_of(number: u64) -> u8 {
    let digits = number.checked_ilog10().unwrap_or(0) + 1;
    u8::try_from(digits).unwrap_or(38)
}

/// The digits before the point and after it of an argument.
fn digits(ty: &DataType, constant: Option<&ScalarValue>) -> (u8, u8) {
    match (ty, constant) {
        (_, Some(ScalarValue::Int64(Some(n)))) => (digits_of(n.unsigned_abs()), 0),
        (_, Some(ScalarValue::UInt64(Some(n)))) => (digits_of(*n), 0),
        (DataType::Decimal128(p, s), _) => {
            let scale = s.unsigned_abs();
            (p.saturating_sub(scale), scale)
        }
        (DataType::Null, _) => (0, 0),
        _ => (38, 0),
    }
}

/// Each value of `array` as a whole number.
fn wholes(array: &ArrayRef) -> Result<Vec<Option<i128>>> {
    if array.data_type().is_null() {
        return Ok(vec![None; array.len()]);
    }
    let wide = arrow::compute::cast(array, &DataType::Decimal128(38, 0))?;
    Ok(wide.as_primitive::<Decimal128Type>().iter().collect())
}

/// Each value of `array` as a whole number of 64 bits. One with more fails.
fn longs(array: &ArrayRef) -> Result<Vec<Option<i64>>> {
    let long = |v: i128| {
        i64::try_from(v).map_err(|_| {
            let message = format!("Numeric value '{v}' is not recognized");
            sf("100038", "22018", message)
        })
    };
    let all = wholes(array)?.into_iter();
    all.map(|v| v.map(long).transpose()).collect()
}

/// The constant `value` of a parameter.
fn first(value: &ArrayRef) -> Result<ScalarValue> {
    if value.is_empty() {
        return Ok(ScalarValue::Null);
    }
    ScalarValue::try_from_array(value, 0)
}

fn float_of(value: &ArrayRef, name: &str) -> Result<f64> {
    match first(value)?.cast_to(&DataType::Float64)? {
        ScalarValue::Float64(Some(v)) => Ok(v),
        _ => Err(invalid("NULL", &format!("{name} must not be NULL"))),
    }
}

/// `value` as a whole number of the last of `scale` places.
fn scaled(value: &ArrayRef, scale: u8, name: &str) -> Result<i128> {
    let wide = DataType::Decimal128(38, i8::try_from(scale).unwrap_or(0));
    match first(value)?.cast_to(&wide)? {
        ScalarValue::Decimal128(Some(v), ..) => Ok(v),
        _ => Err(invalid("NULL", &format!("{name} must not be NULL"))),
    }
}

fn uniform(args: &[ArrayRef], ty: &DataType) -> Result<ArrayRef> {
    let [low, high, seed] = args else {
        return internal_err!("UNIFORM takes three arguments");
    };
    let seeds = longs(seed)?.into_iter();
    let order = |ordered: bool, low: String, high: String| {
        if ordered {
            return Ok(());
        }
        let shown = format!("{low}, {high}");
        Err(invalid(&shown, "a must be smaller than or equal to b"))
    };
    if let DataType::Decimal128(_, scale) = ty {
        let scale = scale.unsigned_abs();
        let (from, to) = (scaled(low, scale, "a")?, scaled(high, scale, "b")?);
        order(
            from <= to,
            first(low)?.to_string(),
            first(high)?.to_string(),
        )?;
        let most = to.wrapping_sub(from).cast_unsigned();
        let value = |seed| {
            let number = Numbers::seeded(seed).up_to_wide(most);
            from.wrapping_add(number.cast_signed())
        };
        let values: Decimal128Array = seeds.map(|seed| seed.map(value)).collect();
        return Ok(Arc::new(values.with_data_type(ty.clone())));
    }
    let (from, to) = (float_of(low, "a")?, float_of(high, "b")?);
    order(from <= to, from.to_string(), to.to_string())?;
    let value = |seed| from + Numbers::seeded(seed).fraction() * (to - from);
    let values: Float64Array = seeds.map(|seed| seed.map(value)).collect();
    Ok(Arc::new(values))
}

fn randstr(args: &[ArrayRef]) -> Result<ArrayRef> {
    let [length, seed] = args else {
        return internal_err!("RANDSTR takes two arguments");
    };
    let mut out = StringBuilder::new();
    let mut text = String::new();
    // The bytes that a column of text can still have.
    let mut left = i64::from(i32::MAX);
    for (length, seed) in longs(length)?.into_iter().zip(longs(seed)?) {
        let length = length.ok_or_else(|| invalid("NULL", "length must not be NULL"))?;
        if length < 0 {
            return Err(invalid(&length.to_string(), "length must not be negative"));
        }
        if length > LONGEST {
            let reason = format!("length must be at most {LONGEST}");
            return Err(invalid(&length.to_string(), &reason));
        }
        let Some(seed) = seed else {
            out.append_null();
            continue;
        };
        left -= length;
        if left < 0 {
            return Err(DataFusionError::External(Box::new(SfError::not_supported(
                "a RANDSTR of more than 2 GiB for one batch of rows",
            ))));
        }
        let mut numbers = Numbers::seeded(seed);
        text.clear();
        for _ in 0..length {
            let place = (u128::from(numbers.next()) * 62) >> 64;
            let place = usize::try_from(place).unwrap_or(0);
            text.push(char::from(CHARACTERS[place]));
        }
        out.append_value(&text);
    }
    Ok(Arc::new(out.finish()))
}

fn normal(args: &[ArrayRef]) -> Result<ArrayRef> {
    let [mean, deviation, seed] = args else {
        return internal_err!("NORMAL takes three arguments");
    };
    let (mean, deviation) = (float_of(mean, "mean")?, float_of(deviation, "stddev")?);
    if deviation < 0.0 {
        let shown = deviation.to_string();
        return Err(invalid(&shown, "stddev must not be negative"));
    }
    let value = |seed| mean + deviation * Numbers::seeded(seed).normal();
    let values: Float64Array = longs(seed)?.into_iter().map(|s| s.map(value)).collect();
    Ok(Arc::new(values))
}

/// The most values that `ZIPF` chooses among.
const MOST_RANKS: u32 = 16_777_215;

/// The sums of the weights `k^-alpha` for `k` from 1 to each rank, for each
/// `alpha` of a batch of rows. The sums up to one `n` serve every smaller one.
#[derive(Default)]
struct Weights {
    of: HashMap<u64, Vec<f64>>,
}

impl Weights {
    fn up_to(&mut self, alpha: f64, n: u32) -> &[f64] {
        let n = n as usize;
        // No more of them are held than the longest one can have.
        let held: usize = self.of.values().map(Vec::len).sum();
        let longer = self.of.get(&alpha.to_bits()).is_none_or(|s| s.len() < n);
        if longer && held.saturating_add(n) > 2 * MOST_RANKS as usize {
            self.of.clear();
        }
        let sums = self.of.entry(alpha.to_bits()).or_default();
        let mut sum = sums.last().copied().unwrap_or(0.0);
        for rank in sums.len() + 1..=n {
            #[allow(clippy::cast_precision_loss)] // At most 16777215.
            let rank = rank as f64;
            sum += rank.powf(-alpha);
            sums.push(sum);
        }
        &sums[..n]
    }
}

/// The rank, from 1, that the share `fraction` of the weights falls on.
fn rank(sums: &[f64], fraction: f64) -> usize {
    let share = fraction * sums.last().copied().unwrap_or(0.0);
    let below = sums.partition_point(|sum| *sum < share);
    below.min(sums.len().saturating_sub(1)) + 1
}

fn zipf(args: &[ArrayRef], ty: &DataType) -> Result<ArrayRef> {
    let [alpha, n, seed] = args else {
        return internal_err!("ZIPF takes three arguments");
    };
    let float = |a: &ArrayRef| arrow::compute::cast(a, &DataType::Float64);
    let (alpha, n) = (float(alpha)?, float(n)?);
    let alpha = alpha.as_primitive::<arrow::datatypes::Float64Type>();
    let n = n.as_primitive::<arrow::datatypes::Float64Type>();
    let mut weights = Weights::default();
    let mut out = Vec::with_capacity(seed.len());
    for (row, seed) in longs(seed)?.into_iter().enumerate() {
        let null = |name: &str| invalid("NULL", &format!("{name} must not be NULL"));
        if alpha.is_null(row) {
            return Err(null("alpha"));
        }
        let alpha = alpha.value(row);
        if alpha.is_nan() || alpha < 0.0 {
            return Err(invalid(&alpha.to_string(), "alpha must be >= 0.0"));
        }
        if n.is_null(row) {
            return Err(null("n"));
        }
        let n = n.value(row);
        if n < 1.0 {
            return Err(invalid(&n.to_string(), "n must be >= 1"));
        }
        if n > f64::from(MOST_RANKS) {
            return Err(invalid(&n.to_string(), "n must be <= 16777215"));
        }
        if n.fract() != 0.0 {
            return Err(DataFusionError::External(Box::new(SfError::not_supported(
                "ZIPF with an n that isn't a whole number",
            ))));
        }
        let Some(seed) = seed else {
            out.push(None);
            continue;
        };
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        // A whole number from 1 to 16777215.
        let sums = weights.up_to(alpha, n as u32);
        let drawn = rank(sums, Numbers::seeded(seed).fraction());
        out.push(i128::try_from(drawn).ok());
    }
    let out: Decimal128Array = out.into_iter().collect();
    Ok(Arc::new(out.with_data_type(ty.clone())))
}

impl ScalarUDFImpl for Seeded {
    fn name(&self) -> &'static str {
        self.which.name()
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let nullable = args.arg_fields.last().is_none_or(|seed| seed.is_nullable());
        let ty = match self.which {
            Which::RandStr => DataType::Utf8,
            Which::Normal => DataType::Float64,
            // The digits of `n`, which is 8 at most.
            Which::Zipf => {
                let n = args.arg_fields.get(1).map(|f| f.data_type());
                let constant = args.scalar_arguments.get(1).copied().flatten();
                let whole = n.filter(|t| t.is_integer() || t.is_decimal());
                let precision = match (whole, constant) {
                    (Some(ty), Some(value)) => digits(ty, Some(value)).0,
                    _ => 8,
                };
                DataType::Decimal128(precision.clamp(1, 8), 0)
            }
            Which::Uniform => {
                let bounds = args.arg_fields.iter().take(2);
                let types: Vec<&DataType> = bounds.map(|f| f.data_type()).collect();
                let fixed = |t: &&DataType| t.is_integer() || t.is_decimal() || t.is_null();
                if types.iter().all(fixed) {
                    let constant = |i: usize| args.scalar_arguments.get(i).copied().flatten();
                    let sizes = types
                        .iter()
                        .enumerate()
                        .map(|(i, t)| digits(t, constant(i)));
                    let (before, after) = sizes.fold((2, 0), |(b, a), (before, after)| {
                        (before.max(b), after.max(a))
                    });
                    let scale = i8::try_from(after).unwrap_or_default();
                    DataType::Decimal128((before + after).min(38), scale)
                } else {
                    DataType::Float64
                }
            }
        };
        Ok(Arc::new(Field::new(self.name(), ty, nullable)))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        // A value of constants stays one.
        let constant = args
            .args
            .iter()
            .all(|arg| matches!(arg, ColumnarValue::Scalar(_)));
        let rows = if constant { 1 } else { args.number_rows };
        let arrays = args
            .args
            .iter()
            .map(|arg| arg.to_array(rows))
            .collect::<Result<Vec<_>>>()?;
        let out = match self.which {
            Which::Uniform => uniform(&arrays, args.return_field.data_type())?,
            Which::RandStr => randstr(&arrays)?,
            Which::Normal => normal(&arrays)?,
            Which::Zipf => zipf(&arrays, args.return_field.data_type())?,
        };
        Ok(if constant {
            ColumnarValue::Scalar(ScalarValue::try_from_array(&out, 0)?)
        } else {
            ColumnarValue::Array(out)
        })
    }
}

/// The bytes of a `SEQn`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Width {
    One,
    Two,
    Four,
    Eight,
}

impl Width {
    const ALL: [Self; 4] = [Self::One, Self::Two, Self::Four, Self::Eight];

    const fn name(self) -> &'static str {
        match self {
            Self::One => "seq1",
            Self::Two => "seq2",
            Self::Four => "seq4",
            Self::Eight => "seq8",
        }
    }

    fn of(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|width| width.name() == name)
    }

    const fn data_type(self) -> DataType {
        DataType::Decimal128(
            match self {
                Self::One => 3,
                Self::Two => 5,
                Self::Four => 10,
                Self::Eight => 19,
            },
            0,
        )
    }

    /// The `count`th number, from 0.
    fn number(self, count: i64, signed: bool) -> i128 {
        let bits = match self {
            Self::One => 8,
            Self::Two => 16,
            Self::Four => 32,
            Self::Eight => 64,
        };
        let half = 1_i128 << (bits - 1);
        let count = i128::from(count);
        if signed {
            (count + half).rem_euclid(2 * half) - half
        } else {
            count % half
        }
    }
}

/// Whether `sql`, written for the engine, can have a `SEQn`. Its rows have to come in
/// order, from one thread.
pub(crate) fn counts_in(sql: &str) -> bool {
    Width::ALL
        .iter()
        .any(|width| sql.contains(&format!("{}(", width.name())))
}

fn counter(width: Width) -> ScalarUDF {
    ScalarUDF::from(Counter {
        width,
        next: Arc::new(AtomicI64::new(0)),
        signature: any_arguments(Volatility::Volatile),
    })
}

#[derive(Debug)]
struct Counter {
    width: Width,
    /// How many rows have a number.
    next: Arc<AtomicI64>,
    signature: Signature,
}

impl PartialEq for Counter {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.next, &other.next)
    }
}

impl Eq for Counter {}

impl Hash for Counter {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.width.hash(state);
    }
}

impl ScalarUDFImpl for Counter {
    fn name(&self) -> &'static str {
        self.width.name()
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        Ok(self.width.data_type())
    }

    fn return_field_from_args(&self, _args: ReturnFieldArgs) -> Result<FieldRef> {
        Ok(Arc::new(Field::new(
            self.name(),
            self.width.data_type(),
            false,
        )))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let sign = match args.args.first() {
            None => 0,
            Some(sign) => {
                let sign = wholes(&sign.to_array(1)?)?;
                sign.first().copied().flatten().unwrap_or(0)
            }
        };
        if !(0..=1).contains(&sign) {
            return Err(invalid(&sign.to_string(), "sign must be 0 or 1"));
        }
        let rows = i64::try_from(args.number_rows).unwrap_or(i64::MAX);
        let start = self.next.fetch_add(rows, Ordering::Relaxed);
        let numbers = (start..start.saturating_add(rows)).map(|n| self.width.number(n, sign == 1));
        let numbers = Decimal128Array::from_iter_values(numbers);
        Ok(ColumnarValue::Array(Arc::new(
            numbers.with_data_type(self.width.data_type()),
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Recorded 2026-12-26.
    #[test]
    fn numbers_are_snowflakes() {
        let uniform = |most: u128, seeds: &[i64]| -> Vec<u128> {
            let each = seeds.iter().map(|s| Numbers::seeded(*s).up_to_wide(most));
            each.collect()
        };
        let seeds = [-2, -1, 0, 1, 2, 3, 1000];
        assert_eq!(uniform(1, &seeds), [1, 0, 0, 1, 0, 1, 0]);
        assert_eq!(uniform(255, &seeds), [195, 97, 0, 158, 60, 218, 8]);
        assert_eq!(
            uniform(4_294_967_295, &[-2, -1, 1, i64::MAX]),
            [3_281_063_053, 1_640_531_526, 2_654_435_769, 3_788_015_174]
        );
        assert_eq!(
            uniform(999_999_999_999, &seeds[..4]),
            [763_932_025_552, 381_966_012_776, 0, 618_033_991_219]
        );
        // The first number is beyond the last part.
        assert_eq!(
            uniform(9_999_999_999_999_999_999, &[1]),
            [3_236_661_110_929_538_048]
        );
        assert_eq!(
            uniform(99_999_999_999_999_999_999, &[0, 1, 2]),
            [0, 29_847_458_893_032_750_101, 22_801_429_638_646_396_970]
        );
        assert_eq!(
            uniform(99_999_999_999_999_999_999_999_999_999_999_999_999, &[1]),
            [19_901_953_055_548_543_208_861_684_932_880_792_597]
        );
        let normal: Vec<f64> = [0, 1, 2, 3, 4, 5, 6, 7, -1, 1000]
            .iter()
            .map(|s| Numbers::seeded(*s).normal())
            .collect();
        let recorded = [
            0.224_970_479_965_063_7,
            -1.143_416_214_223_267,
            -0.784_699_588_302_55,
            -0.365_971_322_006_404,
            -2.386_766_595_291_352,
            0.134_259_682_367_205_5,
            0.981_516_045_154_870_1,
            1.141_060_328_448_601,
            0.190_182_309_970_033_1,
            -0.059_366_356_835_977_71,
        ];
        for (got, want) in normal.iter().zip(recorded) {
            assert!((got - want).abs() < 1e-14, "{got} {want}");
        }
    }

    #[test]
    fn a_counter_starts_again_when_its_bytes_are_full() {
        let one = |n, signed| Width::One.number(n, signed);
        assert_eq!([one(127, false), one(128, false)], [127, 0]);
        assert_eq!(
            [one(127, true), one(128, true), one(256, true)],
            [127, -128, 0]
        );
        assert_eq!(Width::Two.number(32_768, true), -32_768);
        assert_eq!(Width::Eight.number(5, true), 5);
    }

    /// Recorded on Snowflake 2026-12-28: `ZIPF(alpha, n, seed)` for the seeds
    /// -1 to 19, 100, 1000, 1234 and 99999.
    #[test]
    fn zipf_takes_the_rank_that_snowflake_takes() {
        let seeds: Vec<i64> = (-1..20).chain([100, 1000, 1234, 99999]).collect();
        for (alpha, n, recorded) in [
            (1.0, 10, "2,1,3,1,7,2,1,4,1,9,3,1,6,2,1,4,1,8,2,1,5,6,1,4,6"),
            (
                2.0,
                100,
                "1,1,2,1,4,1,1,2,1,10,1,1,3,1,1,2,1,5,1,1,2,3,1,2,3",
            ),
            (
                1.0,
                1_000_000,
                "137,1,4097,17,122472,502,2,14999,61,448396,1837,8,54916,225,1,6726,28,201059,\
                 824,3,24624,59035,1,6869,42668",
            ),
        ] {
            // Sums that were longer before give the same.
            let mut weights = super::Weights::default();
            weights.up_to(alpha, n / 2);
            weights.up_to(alpha, n);
            let got: Vec<String> = seeds
                .iter()
                .map(|seed| {
                    let fraction = Numbers::seeded(*seed).fraction();
                    super::rank(weights.up_to(alpha, n), fraction).to_string()
                })
                .collect();
            assert_eq!(got.join(","), recorded, "{alpha} {n}");
        }
    }
}
