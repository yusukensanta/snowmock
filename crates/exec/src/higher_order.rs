//! `FILTER`, `TRANSFORM` and `REDUCE`, the functions that take a lambda, as
//! recorded on Snowflake 2026-12-26 (#653).
//!
//! The elements of the array are one column of `VARIANT` values, over which the
//! engine evaluates the lambda's body. A SQL NULL in an array is a NULL there,
//! and a NULL that the body gives is `undefined` in the array that comes out. A
//! `VARIANT` that is no array counts as an array of itself, and a JSON null as
//! no array.

use crate::typing::TypeOf as _;
use std::sync::Arc;

use arrow::array::{Array, ArrayRef, AsArray, Decimal128Array, StringArray, UInt32Array};
use arrow::compute::{CastOptions, cast_with_options, interleave, take, take_arrays};
use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::tree_node::{TreeNode, TreeNodeRecursion};
use datafusion::common::{DFSchema, ScalarValue, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::execution::context::SessionContext;
use datafusion::logical_expr::{
    ColumnarValue, Expr, HigherOrderFunctionArgs, HigherOrderReturnFieldArgs, HigherOrderSignature,
    HigherOrderUDF, HigherOrderUDFImpl, LambdaArgument, LambdaParametersProgress, ValueOrLambda,
    Volatility,
};
use snowmock_core::SfError;

use crate::format_funcs::scale_of;
use crate::variant::json::Json;
use crate::variant::{Kind, convert, values, values_of_scale};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Which {
    Filter,
    Transform,
    Reduce,
}

pub(crate) fn register(ctx: &SessionContext) {
    for which in [Which::Filter, Which::Transform, Which::Reduce] {
        let signature = HigherOrderSignature::user_defined(Volatility::Immutable);
        let function = Arc::new(Function { which, signature });
        let function = HigherOrderUDF::new_from_shared_impl(function);
        ctx.register_higher_order_function(Arc::new(function));
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Function {
    which: Which,
    signature: HigherOrderSignature,
}

fn variant() -> FieldRef {
    Arc::new(Field::new("", Kind::Variant.data_type(), true))
}

/// The type that `REDUCE` keeps its value in, for one that is `ty`: wide enough
/// that the type of the next step is the same one.
fn kept(ty: &DataType) -> DataType {
    match ty {
        DataType::Decimal128(_, scale) => DataType::Decimal128(38, *scale),
        t if t.is_integer() => DataType::Decimal128(38, 0),
        t if t.is_string() => DataType::Utf8,
        other => other.clone(),
    }
}

impl Function {
    fn invalid_fields(
        &self,
        fields: &[ValueOrLambda<FieldRef, Option<FieldRef>>],
    ) -> DataFusionError {
        let types: Vec<_> = fields
            .iter()
            .map(|a| match a {
                ValueOrLambda::Value(f) => ValueOrLambda::Value(f.data_type().clone()),
                ValueOrLambda::Lambda(_) => ValueOrLambda::Lambda(DataType::Null),
            })
            .collect();
        self.invalid(&types)
    }

    /// `001044`: arguments that the function doesn't take.
    fn invalid(&self, types: &[ValueOrLambda<DataType, DataType>]) -> DataFusionError {
        let name = self.name().to_ascii_uppercase();
        let types: Vec<_> = types
            .iter()
            .map(|t| match t {
                ValueOrLambda::Value(t) => shown(t),
                ValueOrLambda::Lambda(_) => "FUNCTION(VARIANT)".into(),
            })
            .collect();
        let message = format!(
            "SQL compilation error: error line 0 at position 0\nInvalid argument types for \
             function '{name}': ({})",
            types.join(", ")
        );
        DataFusionError::External(Box::new(SfError::new("001044", "42P13", message)))
    }
}

fn shown(ty: &DataType) -> String {
    crate::sf_type_of(ty).map_or_else(|_| ty.to_string(), |t| t.to_string())
}

impl HigherOrderUDFImpl for Function {
    fn name(&self) -> &'static str {
        match self.which {
            Which::Filter => "filter",
            Which::Transform => "transform",
            Which::Reduce => "reduce",
        }
    }

    fn signature(&self) -> &HigherOrderSignature {
        &self.signature
    }

    fn clear_null_values(&self) -> bool {
        false
    }

    fn coerce_value_types(&self, types: &[DataType]) -> Result<Vec<DataType>> {
        Ok(types.to_vec())
    }

    fn lambda_parameters(
        &self,
        step: usize,
        fields: &[ValueOrLambda<FieldRef, Option<FieldRef>>],
    ) -> Result<LambdaParametersProgress> {
        if self.which != Which::Reduce {
            if !matches!(fields, [ValueOrLambda::Value(_), ValueOrLambda::Lambda(_)]) {
                return Err(self.invalid_fields(fields));
            }
            // The element and its place, from 0.
            let place = Arc::new(Field::new("", DataType::Decimal128(9, 0), false));
            let parameters = vec![vec![variant(), place]];
            return Ok(LambdaParametersProgress::Complete(parameters));
        }
        let [_, ValueOrLambda::Value(start), ValueOrLambda::Lambda(body)] = fields else {
            return Err(self.invalid_fields(fields));
        };
        // The value has the type of what the body gives, which can depend on the
        // type it has: the body is planned until the two agree.
        let start = started(start.data_type());
        let mut ty = match body {
            Some(body) if *body.data_type() != DataType::Null => kept(body.data_type()),
            _ => start.clone(),
        };
        // A `CASE` of a whole number and a `FLOAT` says this before the engine
        // converts its branches: what it says of a `FLOAT` tells. A body that is
        // cast to the type says it again.
        if step == 1
            && matches!(ty, DataType::Decimal128(38, 15))
            && matches!(start, DataType::Decimal128(_, 0))
        {
            ty = DataType::Float64;
        }
        // The engine also asks, at step 0 and with the body known, when it types
        // a plan.
        let done = body.is_some() && (step != 1 || ty == start);
        let parameters = vec![vec![Arc::new(Field::new("", ty, true)), variant()]];
        Ok(if done {
            LambdaParametersProgress::Complete(parameters)
        } else {
            LambdaParametersProgress::Partial(parameters.into_iter().map(Some).collect())
        })
    }

    fn return_field_from_args(&self, args: HigherOrderReturnFieldArgs) -> Result<FieldRef> {
        let types: Vec<_> = args
            .arg_fields
            .iter()
            .map(|a| match a {
                ValueOrLambda::Value(f) => ValueOrLambda::Value(f.data_type().clone()),
                ValueOrLambda::Lambda(f) => ValueOrLambda::Lambda(f.data_type().clone()),
            })
            .collect();
        let array = |ty: &DataType| {
            matches!(Kind::of(ty), Some(Kind::Array | Kind::Variant)) || *ty == DataType::Null
        };
        let ty = match (self.which, types.as_slice()) {
            (Which::Filter, [ValueOrLambda::Value(list), ValueOrLambda::Lambda(body)])
                if array(list) && matches!(body, DataType::Boolean | DataType::Null) =>
            {
                Kind::Array.data_type()
            }
            (Which::Transform, [ValueOrLambda::Value(list), ValueOrLambda::Lambda(_)])
                if array(list) =>
            {
                Kind::Array.data_type()
            }
            (
                Which::Reduce,
                [
                    ValueOrLambda::Value(list),
                    ValueOrLambda::Value(start),
                    ValueOrLambda::Lambda(body),
                ],
            ) if array(list) => {
                let ty = match body {
                    DataType::Null => started(start),
                    body => kept(body),
                };
                if !converts(start, &ty) {
                    let what = format!(
                        "REDUCE that starts with {} and keeps {}",
                        shown(start),
                        shown(&ty)
                    );
                    return Err(crate::int_args::sf(SfError::not_supported(what)));
                }
                ty
            }
            _ => return Err(self.invalid(&types)),
        };
        Ok(Arc::new(Field::new(self.name(), ty, true)))
    }

    fn invoke_with_args(&self, args: HigherOrderFunctionArgs) -> Result<ColumnarValue> {
        let rows = args.number_rows;
        let Some(ValueOrLambda::Value(list)) = args.args.first() else {
            return internal_err!("{} takes an array first", self.name());
        };
        let elements = Elements::read(&list.to_array(rows)?)?;
        let out = match (self.which, &args.args[1..]) {
            (Which::Reduce, [ValueOrLambda::Value(start), ValueOrLambda::Lambda(body)]) => {
                let ty = args.return_field.data_type();
                reduce(&elements, &start.to_array(rows)?, body, ty)?
            }
            (_, [ValueOrLambda::Lambda(body)]) => {
                let of_each = elements.of_each(body)?;
                if self.which == Which::Filter {
                    elements.filtered(&of_each)?
                } else {
                    let scale = match args.arg_fields.get(1) {
                        Some(ValueOrLambda::Lambda(made)) => scale_of(made),
                        _ => 9,
                    };
                    elements.transformed(&of_each, scale)?
                }
            }
            _ => return internal_err!("the arguments of {}", self.name()),
        };
        Ok(ColumnarValue::Array(out))
    }
}

/// Fails for a lambda of `REDUCE` that doesn't name the value and the element
/// (the engine takes one that names fewer than it is given), and for one that
/// gives more decimal places than the value it reads has: each round would be
/// rounded to the places of the one before.
pub(crate) fn check(name: &str, args: &[Expr], schema: &DFSchema) -> Result<()> {
    let Some(Expr::Lambda(lambda)) = args.last() else {
        return Ok(());
    };
    if name != "reduce" {
        return Ok(());
    }
    if lambda.params.len() != 2 {
        let message = "SQL compilation error: error line 0 at position 0\nInvalid argument types \
                       for function 'REDUCE': (ARRAY, ANY, FUNCTION(ANY))";
        return Err(crate::int_args::sf(SfError::new(
            "001044", "42P13", message,
        )));
    }
    let mut read = None;
    lambda.body.apply(|e| {
        if let Expr::LambdaVariable(variable) = e
            && lambda.params.first() == Some(&variable.name)
            && let Some(field) = &variable.field
        {
            read = Some(field.data_type().clone());
        }
        Ok(TreeNodeRecursion::Continue)
    })?;
    if let Some(DataType::Decimal128(_, read)) = read
        && let DataType::Decimal128(_, made) = lambda.body.type_of(schema)?
        && made > read
    {
        let what = "REDUCE with a lambda that gives more decimal places each time";
        return Err(crate::int_args::sf(SfError::not_supported(what)));
    }
    Ok(())
}

/// The type that `REDUCE` starts with for a start of type `ty`.
fn started(ty: &DataType) -> DataType {
    match ty {
        DataType::Null => Kind::Variant.data_type(),
        ty => kept(ty),
    }
}

/// Whether a start of type `from` is the same value as a `to`: the engine's own
/// conversion of the others writes or rounds them as Snowflake doesn't.
fn converts(from: &DataType, to: &DataType) -> bool {
    let whole = |t: &DataType| t.is_integer() || matches!(t, DataType::Decimal128(_, 0));
    match (from, to) {
        (DataType::Null, _) => true,
        _ if Kind::of(to) == Some(Kind::Variant) => true,
        (DataType::Decimal128(_, from), DataType::Decimal128(_, to)) => from <= to,
        _ if from.is_integer() => to.is_numeric() || to.is_string(),
        (_, DataType::Float64) => from.is_numeric(),
        (_, DataType::Utf8) => {
            from.is_string()
                || whole(from)
                || matches!(from, DataType::Boolean | DataType::Decimal128(..))
        }
        _ => from == to,
    }
}

/// `values` as values of the type `ty`.
fn typed(values: &ArrayRef, ty: &DataType) -> Result<ArrayRef> {
    if values.data_type() == ty {
        return Ok(Arc::clone(values));
    }
    if Kind::of(ty) == Some(Kind::Variant) {
        return convert(Kind::Variant, values).map_err(crate::int_args::sf);
    }
    let options = CastOptions {
        safe: false,
        ..CastOptions::default()
    };
    Ok(cast_with_options(values, ty, &options)?)
}

/// The elements of each row's array, one after another.
struct Elements {
    /// Where each row's elements start, and after them where the last end.
    starts: Vec<usize>,
    /// Whether the row has an array at all.
    present: Vec<bool>,
    /// The elements as they were stored.
    json: Vec<Json>,
    /// The elements as `VARIANT` values.
    column: ArrayRef,
}

impl Elements {
    fn read(array: &ArrayRef) -> Result<Self> {
        let (mut starts, mut present) = (vec![0], Vec::new());
        let mut json = Vec::new();
        for row in values(array).map_err(crate::int_args::sf)? {
            present.push(!matches!(row, None | Some(Json::Null | Json::Undefined)));
            match row {
                None | Some(Json::Null | Json::Undefined) => {}
                Some(Json::Array(items)) => json.extend(items),
                Some(other) => json.push(other),
            }
            starts.push(json.len());
        }
        let texts: StringArray = json
            .iter()
            .map(|v| (*v != Json::Undefined).then(|| v.stored()))
            .collect();
        Ok(Self {
            starts,
            present,
            column: Kind::Variant.column(texts),
            json,
        })
    }

    /// The row of each element.
    fn rows(&self) -> UInt32Array {
        let rows = self.starts.windows(2).enumerate().flat_map(|(row, pair)| {
            let row = u32::try_from(row).unwrap_or(u32::MAX);
            std::iter::repeat_n(row, pair[1] - pair[0])
        });
        rows.collect::<Vec<_>>().into()
    }

    /// What `body` gives for each element.
    fn of_each(&self, body: &LambdaArgument) -> Result<ArrayRef> {
        let element = || Ok(Arc::clone(&self.column));
        let place = || {
            let places = self
                .starts
                .windows(2)
                .flat_map(|pair| (0..pair[1] - pair[0]).map(|at| at as i128));
            let places: Decimal128Array = places.collect::<Vec<_>>().into();
            Ok(Arc::new(places.with_precision_and_scale(9, 0)?) as ArrayRef)
        };
        let rows = self.rows();
        body.evaluate(&[&element, &place], |captured| {
            Ok(take_arrays(captured, &rows, None)?)
        })?
        .into_array(rows.len())
    }

    /// A column of arrays with the elements that `of_row` gives for each row.
    fn arrays(&self, of_row: impl Fn(usize, usize) -> Vec<Json>) -> Result<ArrayRef> {
        let mut texts = Vec::with_capacity(self.present.len());
        for (row, pair) in self.starts.windows(2).enumerate() {
            let array = self.present[row].then(|| Json::Array(of_row(pair[0], pair[1])));
            if array
                .as_ref()
                .is_some_and(|a| a.depth() > crate::variant::json::MAX_DEPTH)
            {
                return Err(crate::int_args::sf(SfError::not_supported(
                    "a value nested deeper than 1,000 levels",
                )));
            }
            texts.push(array.map(|a| a.stored()));
        }
        Ok(Kind::Array.column(StringArray::from(texts)))
    }

    fn filtered(&self, keep: &ArrayRef) -> Result<ArrayRef> {
        let keep = typed(keep, &DataType::Boolean)?;
        let keep = keep.as_boolean();
        self.arrays(|from, to| {
            let kept = (from..to).filter(|&i| keep.is_valid(i) && keep.value(i));
            kept.map(|i| self.json[i].clone()).collect()
        })
    }

    fn transformed(&self, made: &ArrayRef, scale: u8) -> Result<ArrayRef> {
        let made = values_of_scale(made, scale).map_err(crate::int_args::sf)?;
        self.arrays(|from, to| {
            let made = made[from..to].iter();
            made.map(|v| v.clone().unwrap_or(Json::Undefined)).collect()
        })
    }
}

/// Runs `body` over each row's elements in turn, one place of all rows at a time.
fn reduce(
    elements: &Elements,
    start: &ArrayRef,
    body: &LambdaArgument,
    ty: &DataType,
) -> Result<ArrayRef> {
    let mut kept = typed(start, ty)?;
    let rows = elements.present.len();
    let longest = elements.starts.windows(2).map(|p| p[1] - p[0]).max();
    for place in 0..longest.unwrap_or(0) {
        let here: Vec<usize> = (0..rows)
            .filter(|&row| elements.starts[row] + place < elements.starts[row + 1])
            .collect();
        let these: UInt32Array = here
            .iter()
            .map(|&row| u32::try_from(row).unwrap_or(u32::MAX))
            .collect::<Vec<_>>()
            .into();
        let at: UInt32Array = here
            .iter()
            .map(|&row| u32::try_from(elements.starts[row] + place).unwrap_or(u32::MAX))
            .collect::<Vec<_>>()
            .into();
        let value = || Ok(take(&kept, &these, None)?);
        let element = || Ok(take(&elements.column, &at, None)?);
        let made = body
            .evaluate(&[&value, &element], |captured| {
                Ok(take_arrays(captured, &these, None)?)
            })?
            .into_array(here.len())?;
        let made = typed(&made, ty)?;
        let mut from: Vec<_> = (0..rows).map(|row| (0, row)).collect();
        for (i, &row) in here.iter().enumerate() {
            from[row] = (1, i);
        }
        kept = interleave(&[kept.as_ref(), made.as_ref()], &from)?;
    }
    if elements.present.iter().all(|p| *p) {
        return Ok(kept);
    }
    // A row without an array has no value.
    let none = ScalarValue::try_from(ty)?.to_array()?;
    let from: Vec<_> = (0..rows)
        .map(|row| {
            if elements.present[row] {
                (0, row)
            } else {
                (1, 0)
            }
        })
        .collect();
    Ok(interleave(&[kept.as_ref(), none.as_ref()], &from)?)
}
