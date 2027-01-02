//! Aggregates that keep their rows: `LISTAGG`, `MAX_BY`, `MIN_BY`, `MODE` and
//! `PERCENTILE_DISC`; and `BOOLAND_AGG`, `BOOLOR_AGG` and `BOOLXOR_AGG`, which
//! count them. Recorded 2026-12-26.
//!
//! `snowmock_sql` has written the calls for this module (its `aggregates.rs`):
//! the keys of a `WITHIN GROUP` are arguments, after a text that says how they
//! order the rows. [`prepare`] checks and converts the arguments once the engine
//! knows their types.
//!
//! - `LISTAGG` leaves NULLs out, and gives an empty string for no rows. More than
//!   134,217,728 characters fail with `100078`.
//! - `MAX_BY(v, k)` ignores the rows with a NULL key, not those with a NULL value.
//!   Of equal keys the first counts. `MAX_BY(v, k, n)` gives an array of the
//!   values of the best `n`, and NULL for no rows.
//! - `MODE` gives the value it saw first of those that are there as often.
//! - `PERCENTILE_DISC(p)` gives the first value, in order, up to which there are
//!   at least that share of the values.
//! - `BOOLXOR_AGG` is true if exactly one value is.

use crate::instants::is_temporal;
use crate::typing::{IsBytes as _, TypeOf as _};
use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap};
use std::ops::Range;
use std::sync::Arc;

use arrow::array::{Array, ArrayRef, AsArray, BinaryArray, BooleanArray, Int64Array, RecordBatch};
use arrow::compute::SortOptions;
use arrow::datatypes::{DataType, Field, FieldRef, Int64Type, Schema};
use arrow::row::{RowConverter, SortField};
use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::common::{DFSchema, ScalarValue, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::expr::{AggregateFunction, Cast};
use datafusion::logical_expr::function::{AccumulatorArgs, StateFieldsArgs};
use datafusion::logical_expr::{
    Accumulator, AggregateUDF, AggregateUDFImpl, ColumnarValue, Expr, LogicalPlan, Signature,
    TypeSignature, Volatility,
};
use snowmock_core::SfError;

use crate::ltz::{input_schema, map_named};
use crate::timestamp_tz::is_timestamp_tz;
use crate::variant::{self, Kind};
use crate::{events, mixed_bytes, seeded, sized};

const LISTAGG: &str = "snowmock_listagg";
/// Before the text of how `LISTAGG` orders: the last argument is what counts once.
const SAME: char = '=';
const PERCENTILE_DISC: &str = "snowmock_percentile_disc";
/// The longest text, in characters.
const LONGEST: usize = 134_217_728;
/// The most values of a `MAX_BY(v, k, n)`.
const MOST: i64 = 1000;

/// The keys of the `WITHIN GROUP` of `call`, if it is a `LISTAGG`: the
/// arguments after the value, the separator and the text of how they order.
pub(crate) fn listagg_keys(call: &AggregateFunction) -> &[Expr] {
    match call.params.args.get(3..) {
        Some(keys) if call.func.name() == LISTAGG => keys,
        _ => &[],
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Which {
    Listagg,
    MaxBy,
    MinBy,
    Mode,
    PercentileDisc,
    And,
    Or,
    Xor,
}

impl Which {
    const ALL: [Self; 8] = [
        Self::Listagg,
        Self::MaxBy,
        Self::MinBy,
        Self::Mode,
        Self::PercentileDisc,
        Self::And,
        Self::Or,
        Self::Xor,
    ];

    const fn name(self) -> &'static str {
        match self {
            Self::Listagg => LISTAGG,
            Self::MaxBy => "max_by",
            Self::MinBy => "min_by",
            Self::Mode => "mode",
            Self::PercentileDisc => PERCENTILE_DISC,
            Self::And => "booland_agg",
            Self::Or => "boolor_agg",
            Self::Xor => "boolxor_agg",
        }
    }

    fn of(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|which| which.name() == name)
    }

    /// The name on Snowflake.
    fn shown(self) -> String {
        let name = self.name();
        let name = name.strip_prefix("snowmock_").unwrap_or(name);
        name.to_ascii_uppercase()
    }

    const fn is_bool(self) -> bool {
        matches!(self, Self::And | Self::Or | Self::Xor)
    }
}

/// Whether `name` is one of these aggregates.
pub(crate) fn is_ours(name: &str) -> bool {
    Which::of(name).is_some()
}

/// The aggregates to register in every engine session.
pub(crate) fn functions() -> impl Iterator<Item = AggregateUDF> {
    Which::ALL
        .into_iter()
        .map(|which| function(which, which != Which::Listagg))
}

fn function(which: Which, nullable: bool) -> AggregateUDF {
    AggregateUDF::from(Collecting {
        which,
        nullable,
        signature: Signature::one_of(vec![TypeSignature::VariadicAny], Volatility::Immutable),
    })
}

fn sf(code: &str, sqlstate: &str, message: impl Into<String>) -> DataFusionError {
    DataFusionError::External(Box::new(SfError::new(code, sqlstate, message)))
}

fn compile(code: &str, sqlstate: &str, what: &str) -> DataFusionError {
    sf(code, sqlstate, format!("SQL compilation error:\n{what}"))
}

/// `plan` with the arguments of the aggregates checked, and converted to the types
/// that they work with.
pub(crate) fn prepare(plan: LogicalPlan) -> Result<LogicalPlan> {
    plan.transform_up_with_subqueries(|node| {
        let node = map_named(node, |expr| expr.transform_up(outer_row_alone))?.data;
        let schema = input_schema(&node)?;
        let filters = matches!(node, LogicalPlan::Filter(_) | LogicalPlan::Join(_));
        let node = map_named(node, |expr| seeded::prepared(expr, &schema, filters))?.data;
        if !matches!(node, LogicalPlan::Aggregate(_) | LogicalPlan::Window(_)) {
            return Ok(Transformed::no(node));
        }
        map_named(node, |expr| {
            expr.transform_up(|mut expr| {
                let (name, args) = match &mut expr {
                    Expr::AggregateFunction(f) => (f.func.name().to_string(), &mut f.params.args),
                    Expr::WindowFunction(w) => (w.fun.name().to_string(), &mut w.params.args),
                    _ => return Ok(Transformed::no(expr)),
                };
                if name == variant::ARRAY_UNION_AGG {
                    variant::check_array_union(args, &schema)?;
                }
                if name == events::TRUE {
                    let changed = event_condition(&mut args[0], &schema)?;
                    return Ok(Transformed::new_transformed(expr, changed));
                }
                let Some(which) = Which::of(&name) else {
                    return Ok(Transformed::no(expr));
                };
                let changed = arguments(which, args, &schema)?;
                Ok(Transformed::new_transformed(expr, changed))
            })
        })
    })
    .map(|t| t.data)
}

/// A correlated scalar subquery with its `LISTAGG`s and the aggregates that make
/// arrays and objects nullable.
/// An outer row without a match has NULL there, which the engine would take to be
/// impossible. Beside a `LATERAL` it has the value over no rows.
fn outer_row_alone(expr: Expr) -> Result<Transformed<Expr>> {
    let Expr::ScalarSubquery(subquery) = expr else {
        return Ok(Transformed::no(expr));
    };
    if subquery.outer_ref_columns.is_empty() {
        return Ok(Transformed::no(Expr::ScalarSubquery(subquery)));
    }
    let plan = subquery.subquery.as_ref().clone();
    let plan = plan.transform_up(|node| {
        let node = map_named(node, |expr| {
            expr.transform_up(|mut expr| {
                if let Expr::AggregateFunction(f) = &mut expr {
                    let alone = if f.func.name() == LISTAGG {
                        Some(function(Which::Listagg, true))
                    } else {
                        variant::alone(&f.func)
                    };
                    let Some(alone) = alone else {
                        return Ok(Transformed::no(expr));
                    };
                    f.func = Arc::new(alone);
                    return Ok(Transformed::yes(expr));
                }
                Ok(Transformed::no(expr))
            })
        })?;
        node.map_data(LogicalPlan::recompute_schema)
    })?;
    if !plan.transformed {
        return Ok(Transformed::no(Expr::ScalarSubquery(subquery)));
    }
    let subquery = subquery.with_plan(Arc::new(plan.data));
    Ok(Transformed::yes(Expr::ScalarSubquery(subquery)))
}

fn is_text(t: &DataType) -> bool {
    matches!(
        t,
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View | DataType::Null
    )
}

fn read_as(value: &mut Expr, ty: DataType) {
    let inner = std::mem::take(value);
    *value = Expr::Cast(Cast::new(Box::new(inner), ty));
}

/// Checks `args` and converts them. Whether that changed any.
fn arguments(which: Which, args: &mut Vec<Expr>, schema: &DFSchema) -> Result<bool> {
    let Some(first) = args.first() else {
        return internal_err!("{} without arguments", which.name());
    };
    let ty = first.type_of(schema)?;
    let container = matches!(Kind::of(&ty), Some(Kind::Array | Kind::Object));
    match which {
        Which::Listagg => {
            if container || ty.is_bytes() {
                let types = &args[..2];
                return Err(mixed_bytes::no_such_arguments("LISTAGG", types, schema)?);
            }
            constant(which, args, 1)?;
            let same = distinct_tz(args, schema)?;
            let mut changed = same.is_some();
            for arg in &mut args[..2] {
                let ty = arg.type_of(schema)?;
                if is_timestamp_tz(&ty) {
                    *arg = variant::text_of(std::mem::take(arg));
                    changed = true;
                } else if !is_text(&ty) {
                    read_as(arg, DataType::Utf8);
                    changed = true;
                }
            }
            args.extend(same);
            Ok(changed)
        }
        Which::MaxBy | Which::MinBy => {
            if let Some(limit) = args.get(2) {
                let ty = limit.type_of(schema)?;
                if ty == DataType::Boolean {
                    let name = which.shown();
                    return Err(mixed_bytes::no_such_arguments(&name, args, schema)?);
                }
                let most = limit_of(which, limit)?;
                args[2] = Expr::Literal(ScalarValue::Int64(Some(most)), None);
            }
            Ok(args.len() > 2)
        }
        Which::Mode => match Kind::of(&ty) {
            Some(kind @ (Kind::Array | Kind::Object)) => Err(compile(
                "002016",
                "22000",
                &format!(
                    "Function MODE does not support {} argument type",
                    kind.sf_type()
                ),
            )),
            _ => Ok(false),
        },
        Which::PercentileDisc => percentile_arguments(args, &ty, schema),
        Which::And | Which::Or | Which::Xor => condition(&mut args[0], schema),
    }
}

/// The value of a `LISTAGG(DISTINCT …)` of a `TIMESTAMP_TZ`. Its text tells two
/// offsets of one instant apart, so the aggregate gets the value too, after the
/// keys, and goes by it: the text that says how to order starts with [`SAME`].
fn distinct_tz(args: &mut [Expr], schema: &DFSchema) -> Result<Option<Expr>> {
    let [value, _, Expr::Literal(how, _), ..] = args else {
        return Ok(None);
    };
    let distinct = how.try_as_str().flatten().filter(|h| h.starts_with('D'));
    let Some(distinct) = distinct else {
        return Ok(None);
    };
    // A second copy of a volatile one, a sequence's number say, would be
    // another value: that one goes by its text.
    if value.is_volatile() || !is_timestamp_tz(&value.type_of(schema)?) {
        return Ok(None);
    }
    let text = format!("{SAME}{distinct}");
    let value = value.clone();
    args[2] = Expr::Literal(ScalarValue::Utf8(Some(text)), None);
    Ok(Some(value))
}

/// Reads `value` as `TO_BOOLEAN` does. Whether that changed it.
fn condition(value: &mut Expr, schema: &DFSchema) -> Result<bool> {
    let ty = value.type_of(schema)?;
    let container = matches!(Kind::of(&ty), Some(Kind::Array | Kind::Object));
    if ty.is_floating() || is_temporal(&ty) || is_timestamp_tz(&ty) || container {
        let shown = mixed_bytes::written(value);
        let what = format!("invalid type [TO_BOOLEAN({shown})] for parameter 'TO_BOOLEAN'");
        return Err(compile("001007", "22023", &what));
    }
    if ty == DataType::Boolean {
        return Ok(false);
    }
    read_as(value, DataType::Boolean);
    Ok(true)
}

/// The condition of `CONDITIONAL_TRUE_EVENT`, which differs from that of the boolean
/// aggregates: a `FLOAT` is one, true unless it is 0, and a type that is none is
/// `001044` (recorded 2027-01-02).
fn event_condition(value: &mut Expr, schema: &DFSchema) -> Result<bool> {
    let ty = value.type_of(schema)?;
    let container = matches!(Kind::of(&ty), Some(Kind::Array | Kind::Object));
    if is_temporal(&ty) || is_timestamp_tz(&ty) || ty == DataType::Binary || container {
        // A difference of two timestamps is no type of snowmock's.
        let shown = match crate::sf_type_of(&ty) {
            Ok(shown) => shown.to_string(),
            Err(_) => "INTERVAL DAY(9) TO SECOND(9)".into(),
        };
        return Err(sf(
            "001044",
            "42P13",
            format!(
                "SQL compilation error: error line 0 at position 0\nInvalid argument types for \
                 function 'CONDITIONAL_TRUE_EVENT': ({shown})"
            ),
        ));
    }
    if ty == DataType::Boolean {
        return Ok(false);
    }
    read_as(value, DataType::Boolean);
    Ok(true)
}

/// `001015` unless the argument at `place` reads no row.
fn constant(which: Which, args: &[Expr], place: usize) -> Result<()> {
    let is_constant = args.get(place).is_none_or(|arg| {
        arg.column_refs().is_empty() && !arg.is_volatile() && !arg.contains_outer()
    });
    if is_constant {
        return Ok(());
    }
    let what = format!(
        "argument {} to function {} needs to be constant, found '{}'",
        place + 1,
        which.shown(),
        mixed_bytes::written(&args[place])
    );
    Err(compile("001015", "22023", &what))
}

/// The `n` of a `MAX_BY(v, k, n)`: a whole number, or a string of one.
fn limit_of(which: Which, limit: &Expr) -> Result<i64> {
    let written = mixed_bytes::written(limit);
    let digits = written.trim_matches('\'');
    let is_null = matches!(limit, Expr::Literal(value, _) if value.is_null());
    let whole = digits.strip_prefix('-').unwrap_or(digits);
    let is_whole = matches!(limit, Expr::Literal(..) | Expr::Negative(_))
        && !whole.is_empty()
        && whole.bytes().all(|b| b.is_ascii_digit());
    if !is_null && !is_whole {
        let what = format!(
            "argument 3 to function {} needs to be constant, found '{written}'",
            which.shown()
        );
        return Err(compile("001015", "22023", &what));
    }
    let reason = if is_null {
        "must be non-null"
    } else if digits.starts_with('-') || whole.bytes().all(|b| b == b'0') {
        "must be a positive number"
    } else {
        match whole.parse::<i64>() {
            Ok(n) if n <= MOST => return Ok(n),
            _ => "cannot be larger than 1000",
        }
    };
    let shown = if is_null { "null" } else { digits };
    let what = format!(
        "Invalid value [{shown}] for function '{}', parameter 3: N (last argument) {reason}",
        which.shown()
    );
    Err(compile("001046", "22023", &what))
}

/// The value of a number literal and how it is written. A fraction below 1 is a
/// cast of one to its type.
fn number_of(expr: &Expr) -> Result<Option<(f64, String)>> {
    Ok(match expr {
        Expr::Literal(value, _) if value.data_type().is_numeric() => {
            match value.cast_to(&DataType::Float64)? {
                ScalarValue::Float64(Some(number)) => Some((number, number.to_string())),
                _ => None,
            }
        }
        Expr::Cast(c) if c.field.data_type().is_decimal() => number_of(&c.expr)?,
        Expr::Negative(inner) => {
            number_of(inner)?.map(|(number, shown)| (-number, format!("-{shown}")))
        }
        _ => None,
    })
}

fn percentile_arguments(args: &mut [Expr], ty: &DataType, schema: &DFSchema) -> Result<bool> {
    let [_, share, how, ..] = args else {
        return internal_err!("PERCENTILE_DISC without its order");
    };
    if !matches!(how, Expr::Literal(v, _) if matches!(v.try_as_str(), Some(Some(_)))) {
        return Err(DataFusionError::External(Box::new(SfError::not_supported(
            "PERCENTILE_DISC with these arguments",
        ))));
    }
    let number = number_of(share)?;
    let Some((number, shown)) = number else {
        let place = usize::from(!share.column_refs().is_empty());
        let what = format!(
            "argument {place} to function PERCENTILE_DISC needs to be constant, found '{}'",
            mixed_bytes::written(share)
        );
        return Err(compile("001015", "22023", &what));
    };
    if !(0.0..=1.0).contains(&number) {
        return Err(sf(
            "100050",
            "22023",
            format!("Invalid parameter value: {shown}. Reason: percentile must be between 0 and 1"),
        ));
    }
    *share = Expr::Literal(ScalarValue::Float64(Some(number)), None);
    let semi = Kind::of(ty) == Some(Kind::Variant);
    if is_text(ty) && !ty.is_null() || semi {
        // Read as a number, as `PERCENTILE_CONT` reads it.
        for place in [0, 3] {
            read_as(&mut args[place], DataType::Decimal128(38, 0));
        }
    } else if !ty.is_numeric() && !ty.is_null() {
        let name = mixed_bytes::type_name(&args[0], schema)?;
        let what = format!("incompatible types: [{name}] and [NUMBER(9,0)]");
        return Err(compile("001010", "42846", &what));
    }
    Ok(true)
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Collecting {
    which: Which,
    nullable: bool,
    signature: Signature,
}

/// The constant argument at `place`.
fn literal(args: &AccumulatorArgs, place: usize) -> Result<Option<ScalarValue>> {
    let Some(expr) = args.exprs.get(place) else {
        return Ok(None);
    };
    let none = RecordBatch::new_empty(Arc::new(Schema::empty()));
    match expr.evaluate(&none)? {
        ColumnarValue::Scalar(value) => Ok(Some(value)),
        ColumnarValue::Array(_) => internal_err!("an argument that isn't constant"),
    }
}

/// How the keys after the text `how` order the rows, and whether equal values
/// count once.
fn order_of(how: &str) -> (bool, Vec<SortOptions>) {
    let distinct = how.starts_with('D');
    let keys: Vec<char> = how.chars().skip(1).collect();
    let options = keys.chunks(2).map(|key| SortOptions {
        descending: key.first() == Some(&'d'),
        nulls_first: key.get(1) == Some(&'f'),
    });
    (distinct, options.collect())
}

impl AggregateUDFImpl for Collecting {
    fn name(&self) -> &'static str {
        self.which.name()
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        internal_err!("return_field is used instead")
    }

    fn return_field(&self, args: &[FieldRef]) -> Result<FieldRef> {
        let Some(value) = args.first() else {
            return internal_err!("{} without arguments", self.name());
        };
        let own = |ty: DataType, nullable: bool| Field::new(self.name(), ty, nullable);
        Ok(Arc::new(match self.which {
            Which::Listagg => own(DataType::Utf8, self.nullable).with_metadata(HashMap::from([(
                sized::LENGTH.to_string(),
                LONGEST.to_string(),
            )])),
            Which::MaxBy | Which::MinBy if args.len() > 2 => own(Kind::Array.data_type(), true),
            Which::And | Which::Or | Which::Xor => own(DataType::Boolean, true),
            _ => value
                .as_ref()
                .clone()
                .with_name(self.name())
                .with_nullable(true),
        }))
    }

    /// The value over no rows.
    fn default_value(&self, data_type: &DataType) -> Result<ScalarValue> {
        if self.nullable {
            ScalarValue::try_from(data_type)
        } else {
            Ok(ScalarValue::Utf8(Some(String::new())))
        }
    }

    fn accumulator(&self, args: AccumulatorArgs) -> Result<Box<dyn Accumulator>> {
        if self.which.is_bool() {
            return Ok(Box::new(Truths {
                which: self.which,
                yes: 0,
                no: 0,
            }));
        }
        let plain = SortOptions {
            descending: self.which == Which::MaxBy,
            nulls_first: false,
        };
        let text = |place: usize| -> Result<String> {
            let value = literal(&args, place)?;
            let text = value.as_ref().and_then(|v| v.try_as_str().flatten());
            Ok(text.unwrap_or_default().to_string())
        };
        let (mut distinct, mut options, mut first_key) = (false, vec![plain], 1);
        let mut same = None;
        let mut job = Job::Mode;
        match self.which {
            Which::Listagg => {
                let how = text(2)?;
                let unmarked = how.strip_prefix(SAME);
                (distinct, options) = order_of(unmarked.unwrap_or(&how));
                first_key = 3;
                same = unmarked.map(|_| args.exprs.len() - 1);
                job = Job::Text(text(1)?);
            }
            Which::PercentileDisc => {
                (_, options) = order_of(&text(2)?);
                first_key = 3;
                let Some(ScalarValue::Float64(Some(share))) = literal(&args, 1)? else {
                    return internal_err!("PERCENTILE_DISC without its share");
                };
                job = Job::Share(share);
            }
            Which::MaxBy | Which::MinBy => {
                job = match literal(&args, 2)? {
                    Some(ScalarValue::Int64(Some(n))) => {
                        Job::Best(usize::try_from(n).unwrap_or(1), true)
                    }
                    _ => Job::Best(1, false),
                };
            }
            _ => first_key = 0,
        }
        let mut fields = Vec::new();
        let keys = options.len();
        for (field, options) in args.expr_fields.iter().skip(first_key).zip(options) {
            fields.push(SortField::new_with_options(
                variant::key_type(field.data_type()),
                options,
            ));
        }
        let value_type = args.expr_fields[0].data_type().clone();
        Ok(Box::new(Group {
            job,
            distinct,
            same,
            key_places: first_key..first_key + keys,
            keys: RowConverter::new(fields)?,
            value_type,
            rows: Vec::new(),
            places: HashMap::new(),
        }))
    }

    fn state_fields(&self, args: StateFieldsArgs) -> Result<Vec<FieldRef>> {
        let list = |name: &str, ty: DataType| {
            let list = DataType::List(Arc::new(Field::new_list_field(ty, true)));
            Arc::new(Field::new(name, list, true))
        };
        if self.which.is_bool() {
            let count = |name| Arc::new(Field::new(name, DataType::Int64, false));
            return Ok(vec![count("yes"), count("no")]);
        }
        Ok(vec![
            list("values", args.input_fields[0].data_type().clone()),
            list("keys", DataType::Binary),
            list("counts", DataType::Int64),
        ])
    }
}

/// How many values were true and false.
#[derive(Debug)]
struct Truths {
    which: Which,
    yes: i64,
    no: i64,
}

impl Accumulator for Truths {
    fn update_batch(&mut self, columns: &[ArrayRef]) -> Result<()> {
        if let Some(values) = columns.first()
            && let Some(values) = values.as_any().downcast_ref::<BooleanArray>()
        {
            for value in values.iter().flatten() {
                if value {
                    self.yes += 1;
                } else {
                    self.no += 1;
                }
            }
        }
        Ok(())
    }

    fn evaluate(&mut self) -> Result<ScalarValue> {
        let value = match self.which {
            _ if self.yes + self.no == 0 => None,
            Which::And => Some(self.no == 0),
            Which::Or => Some(self.yes > 0),
            _ => Some(self.yes == 1),
        };
        Ok(ScalarValue::Boolean(value))
    }

    fn size(&self) -> usize {
        size_of_val(self)
    }

    fn state(&mut self) -> Result<Vec<ScalarValue>> {
        Ok(vec![self.yes.into(), self.no.into()])
    }

    fn merge_batch(&mut self, states: &[ArrayRef]) -> Result<()> {
        let sum = |i: usize| arrow::compute::sum(states[i].as_primitive::<Int64Type>());
        self.yes += sum(0).unwrap_or(0);
        self.no += sum(1).unwrap_or(0);
        Ok(())
    }
}

/// What is made of the rows.
#[derive(Debug)]
enum Job {
    /// The texts with this between them.
    Text(String),
    /// The values of the first rows, this many, and whether as an array.
    Best(usize, bool),
    Mode,
    /// The value at this share of the rows.
    Share(f64),
}

/// A row that counts: its key as bytes that order like it, its value, and how
/// often it was there (for [`Job::Mode`]).
#[derive(Debug)]
struct Row {
    key: Vec<u8>,
    value: ScalarValue,
    count: i64,
}

/// The rows of a group that count.
#[derive(Debug)]
struct Group {
    job: Job,
    distinct: bool,
    /// The argument whose equal values `DISTINCT` counts once, where that isn't
    /// the text. Its bytes end each row's key, with their number.
    same: Option<usize>,
    /// The arguments that are the keys.
    key_places: Range<usize>,
    keys: RowConverter,
    value_type: DataType,
    rows: Vec<Row>,
    /// The place in `rows` of each key, for [`Job::Mode`].
    places: HashMap<Vec<u8>, usize>,
}

impl Group {
    /// `key` as the bytes of the order and those that [`Group::same`] put at
    /// its end.
    fn parts<'a>(&self, key: &'a [u8]) -> (&'a [u8], &'a [u8]) {
        let plain = (key, &[][..]);
        if self.same.is_none() {
            return plain;
        }
        let Some((rest, length)) = key.split_last_chunk::<8>() else {
            return plain;
        };
        let length = usize::try_from(u64::from_be_bytes(*length)).unwrap_or(0);
        rest.split_at_checked(rest.len().wrapping_sub(length))
            .unwrap_or(plain)
    }

    fn add(&mut self, row: Row) {
        match self.job {
            Job::Mode => {
                if let Some(&at) = self.places.get(&row.key) {
                    self.rows[at].count += row.count;
                } else {
                    self.places.insert(row.key.clone(), self.rows.len());
                    self.rows.push(row);
                }
            }
            Job::Best(most, _) => {
                // After the equal ones that were there before.
                let at = self.rows.partition_point(|r| r.key <= row.key);
                if at < most {
                    self.rows.insert(at, row);
                    self.rows.truncate(most);
                }
            }
            _ => self.rows.push(row),
        }
    }

    fn text(&self, between: &str) -> Result<ScalarValue> {
        let mut rows: Vec<&Row> = self.rows.iter().collect();
        // By the keys of the order alone, so equal ones stay as they came.
        rows.sort_by(|a, b| self.parts(&a.key).0.cmp(self.parts(&b.key).0));
        let mut seen = BTreeSet::new();
        let mut out = String::new();
        let mut first = true;
        let mut length = 0;
        let step = between.chars().count();
        for row in rows {
            let text = row.value.try_as_str().flatten().unwrap_or_default();
            let identity = match self.same {
                Some(_) => self.parts(&row.key).1,
                None => text.as_bytes(),
            };
            if self.distinct && !seen.insert(identity) {
                continue;
            }
            if !std::mem::take(&mut first) {
                out.push_str(between);
                length += step;
            }
            out.push_str(text);
            length += text.chars().count();
            if length > LONGEST {
                return Err(sf(
                    "100078",
                    "22000",
                    "String '(LISTAGG result)' is too long and would be truncated",
                ));
            }
        }
        Ok(ScalarValue::Utf8(Some(out)))
    }

    /// The value at `share` of the rows in order.
    fn at_share(&self, share: f64) -> Option<ScalarValue> {
        let mut rows: Vec<&Row> = self.rows.iter().collect();
        rows.sort_by(|a, b| a.key.cmp(&b.key));
        #[allow(clippy::cast_precision_loss)] // far fewer rows than 2^52
        let all = rows.len() as f64;
        #[allow(clippy::cast_precision_loss)]
        let at = (1..=rows.len()).find(|n| *n as f64 / all >= share)?;
        rows.get(at - 1).map(|row| row.value.clone())
    }
}

impl Accumulator for Group {
    fn update_batch(&mut self, columns: &[ArrayRef]) -> Result<()> {
        let Some(values) = columns.first() else {
            return Ok(());
        };
        // A column can get another type after the call was planned
        // ([`crate::set_numbers`]), and only a text joins.
        let values = match self.job {
            Job::Text(_) if values.data_type() != &DataType::Utf8 => {
                &arrow::compute::cast(values, &DataType::Utf8)?
            }
            _ => values,
        };
        let given = columns
            .get(self.key_places.clone())
            .unwrap_or_default()
            .iter();
        let given = given.map(variant::comparable).collect::<Result<Vec<_>>>()?;
        let keys = if given.is_empty() {
            None
        } else {
            Some(self.keys.convert_columns(&given)?)
        };
        let same = self.same.and_then(|at| columns.get(at));
        let same = same.map(variant::comparable).transpose()?;
        // `MAX_BY` ignores the rows without a key, the others those without a value.
        let counted = match self.job {
            Job::Best(..) => given.first().map(Array::logical_nulls),
            _ => Some(values.logical_nulls()),
        };
        let counted = counted.flatten();
        for i in 0..values.len() {
            if counted.as_ref().is_some_and(|valid| valid.is_null(i)) {
                continue;
            }
            let mut key = keys
                .as_ref()
                .map_or_else(Vec::new, |k| k.row(i).as_ref().to_vec());
            if let Some(same) = &same {
                let bytes = same.as_binary::<i32>().value(i);
                key.extend_from_slice(bytes);
                key.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
            }
            // Don't copy a value that won't stay.
            if let Job::Best(most, _) = self.job
                && self.rows.len() >= most
                && self.rows.last().is_some_and(|last| last.key <= key)
            {
                continue;
            }
            if matches!(self.job, Job::Mode)
                && let Some(&at) = self.places.get(&key)
            {
                self.rows[at].count += 1;
                continue;
            }
            self.add(Row {
                key,
                value: ScalarValue::try_from_array(values, i)?,
                count: 1,
            });
        }
        Ok(())
    }

    fn evaluate(&mut self) -> Result<ScalarValue> {
        let found = match &self.job {
            Job::Text(between) => return self.text(between),
            Job::Best(_, true) if self.rows.is_empty() => {
                return ScalarValue::try_from(&Kind::Array.data_type());
            }
            Job::Best(_, true) => {
                let values = self.rows.iter().map(|row| row.value.clone());
                return variant::array_of(&ScalarValue::iter_to_array(values)?);
            }
            Job::Best(_, false) => self.rows.first().map(|row| row.value.clone()),
            Job::Mode => {
                // Of equal counts the first.
                let best = self.rows.iter().reduce(|best, row| {
                    if row.count.cmp(&best.count) == Ordering::Greater {
                        row
                    } else {
                        best
                    }
                });
                best.map(|row| row.value.clone())
            }
            Job::Share(share) => self.at_share(*share),
        };
        found.map_or_else(|| ScalarValue::try_from(&self.value_type), Ok)
    }

    fn size(&self) -> usize {
        size_of_val(self)
            + self
                .rows
                .iter()
                .map(|row| 2 * row.key.capacity() + row.value.size() + size_of::<i64>())
                .sum::<usize>()
    }

    fn state(&mut self) -> Result<Vec<ScalarValue>> {
        let values: Vec<ScalarValue> = self.rows.iter().map(|r| r.value.clone()).collect();
        let keys = self
            .rows
            .iter()
            .map(|r| ScalarValue::Binary(Some(r.key.clone())));
        let counts = self.rows.iter().map(|r| ScalarValue::Int64(Some(r.count)));
        let list = |values: &[ScalarValue], ty: &DataType| {
            ScalarValue::List(ScalarValue::new_list_nullable(values, ty))
        };
        Ok(vec![
            list(&values, &self.value_type),
            list(&keys.collect::<Vec<_>>(), &DataType::Binary),
            list(&counts.collect::<Vec<_>>(), &DataType::Int64),
        ])
    }

    fn merge_batch(&mut self, states: &[ArrayRef]) -> Result<()> {
        let [values, keys, counts] = states else {
            return internal_err!("the state of an aggregate");
        };
        let (values, keys) = (values.as_list::<i32>(), keys.as_list::<i32>());
        let counts = counts.as_list::<i32>();
        for i in 0..values.len() {
            if values.is_null(i) {
                continue;
            }
            let (values, keys, counts) = (values.value(i), keys.value(i), counts.value(i));
            let keys: &BinaryArray = keys.as_binary();
            let counts: &Int64Array = counts.as_primitive();
            for row in 0..values.len() {
                self.add(Row {
                    key: keys.value(row).to_vec(),
                    value: ScalarValue::try_from_array(&values, row)?,
                    count: counts.value(row),
                });
            }
        }
        Ok(())
    }
}
