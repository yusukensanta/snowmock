//! `UUID` values in the engine (ADR 0019).
//!
//! A value is a struct with one field, `uuid`, that holds its 16 bytes in the
//! order in which they are printed. SQL NULL is a NULL struct. The engine
//! compares, orders, groups and joins such structs by their bytes, as
//! Snowflake orders them, and doesn't mix them with another type.
//!
//! - The query rewrite (`snowmock_sql`) turns `x::UUID` into [`CAST`] and
//!   `TRY_CAST(x AS UUID)` into [`TRY_CAST`]. Recorded 2026-12-31: only text in
//!   the form 8-4-4-4-12 is one, in either case; an empty text is NULL; other
//!   text is `260024`, and another type `001007`.
//! - [`Planner`] and [`rewrite`] read text beside a `UUID` as one, in a
//!   comparison, `IN` and `BETWEEN`.
//! - [`rewrite`] makes text of one for a cast to `VARCHAR`, which has all 36
//!   characters whatever the length says, and refuses every use of one that
//!   isn't known to give Snowflake's answer.

use std::sync::{Arc, LazyLock};

use arrow::array::{Array, ArrayRef, AsArray, FixedSizeBinaryBuilder, StringArray, StructArray};
use arrow::buffer::NullBuffer;
use arrow::datatypes::{DataType, Field, Fields};
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{Column, DFSchema, ScalarValue};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::expr::InSubquery;
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawBinaryExpr};
use datafusion::logical_expr::{
    ColumnarValue, Expr, LogicalPlan, LogicalPlanBuilder, Operator, ScalarFunctionArgs, ScalarUDF,
    ScalarUDFImpl, Signature, Volatility, WindowFrameUnits,
};
use snowmock_core::{SfError, SfResult};
use uuid::Uuid;

use crate::ltz::{input_schema, is_text, map_named};
use crate::mixed_bytes::written;
use crate::typing::TypeOf as _;

/// The field of the struct.
const FIELD: &str = "uuid";
/// The length of the text of a value.
pub(crate) const TEXT_LENGTH: usize = 36;

const CAST: &str = "snowmock_uuid";
const TRY_CAST: &str = "snowmock_try_uuid";
const TEXT: &str = "snowmock_uuid_text";

/// Made once: the type of each cell of a result is compared with them.
static FIELDS: LazyLock<Fields> =
    LazyLock::new(|| Fields::from(vec![Field::new(FIELD, DataType::FixedSizeBinary(16), true)]));

/// The type a `UUID` is held as in the engine and in a partition.
pub(crate) fn struct_type() -> DataType {
    DataType::Struct(FIELDS.clone())
}

pub(crate) fn is_uuid(ty: &DataType) -> bool {
    matches!(ty, DataType::Struct(fields) if *fields == *FIELDS)
}

/// `text` as a `UUID`; `None` for any form but Snowflake's.
fn parse(text: &str) -> Option<[u8; 16]> {
    if text.len() != TEXT_LENGTH {
        return None;
    }
    Uuid::try_parse(text).ok().map(Uuid::into_bytes)
}

/// `260024`: text that is no `UUID`.
fn invalid(text: &str) -> SfError {
    SfError::new(
        "260024",
        "22018",
        format!(
            "UUID '{text}' is invalid, expected format is \
             xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx (8-4-4-4-12 hexadecimal digits with hyphens)"
        ),
    )
}

/// What a text that is no `UUID` becomes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Bad {
    /// An error, but NULL for an empty text: a cast and a comparison.
    Fails,
    /// An error, for an empty text too: what a statement writes to a column.
    FailsEmpty,
    /// NULL.
    Null,
}

/// The column of `texts`, of any string type, as `UUID`s.
pub(crate) fn from_texts(texts: &ArrayRef, bad: Bad) -> Result<ArrayRef> {
    let texts = arrow::compute::cast(texts, &DataType::Utf8)?;
    let texts = texts.as_string::<i32>();
    let mut bytes = FixedSizeBinaryBuilder::with_capacity(texts.len(), 16);
    let mut valid = Vec::with_capacity(texts.len());
    for text in texts {
        let value = match (text, bad) {
            (None, _) | (Some(""), Bad::Fails) => None,
            (Some(text), Bad::Null) => parse(text),
            (Some(text), _) => Some(parse(text).ok_or_else(|| sf(invalid(text)))?),
        };
        valid.push(value.is_some());
        match value {
            Some(value) => bytes.append_value(value)?,
            None => bytes.append_null(),
        }
    }
    let nulls = NullBuffer::from(valid);
    let column = StructArray::try_new(FIELDS.clone(), vec![Arc::new(bytes.finish())], Some(nulls))?;
    Ok(Arc::new(column))
}

/// The text of the value in `row` of a column of `UUID`s; `None` for NULL.
pub(crate) fn text_at(values: &ArrayRef, row: usize) -> Option<String> {
    let values = values.as_struct();
    let bytes = values.column(0).as_fixed_size_binary_opt()?;
    if values.is_null(row) || bytes.is_null(row) {
        return None;
    }
    let value = Uuid::from_slice(bytes.value(row)).ok()?;
    Some(value.hyphenated().to_string())
}

fn sf(error: SfError) -> DataFusionError {
    DataFusionError::External(Box::new(error))
}

fn refused(what: impl std::fmt::Display) -> DataFusionError {
    sf(SfError::not_supported(what))
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Convert {
    name: &'static str,
    signature: Signature,
}

/// The functions to register in every engine session.
pub(crate) fn functions() -> impl Iterator<Item = ScalarUDF> {
    [CAST, TRY_CAST, TEXT].into_iter().map(function)
}

fn function(name: &'static str) -> ScalarUDF {
    ScalarUDF::from(Convert {
        name,
        signature: Signature::any(1, Volatility::Immutable),
    })
}

/// `001007`: a cast of `ty`, which isn't text, to a `UUID`. The engine tells a
/// function its argument's type alone, so [`rewrite`] writes the value.
fn no_cast_to(value: &str) -> DataFusionError {
    sf(SfError::new(
        "001007",
        "22023",
        format!("SQL compilation error:\ninvalid type [{value}] for parameter 'TO_UUID'"),
    ))
}

impl ScalarUDFImpl for Convert {
    fn name(&self) -> &str {
        self.name
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        Ok(match self.name {
            TEXT => DataType::Utf8,
            _ => struct_type(),
        })
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let [value] = args.args.as_slice() else {
            return Err(refused(self.name));
        };
        let array = value.to_array(1)?;
        let result: ArrayRef = match (self.name, array.data_type()) {
            (TEXT, ty) if is_uuid(ty) => {
                let texts = (0..array.len()).map(|row| text_at(&array, row));
                Arc::new(texts.collect::<StringArray>())
            }
            (CAST | TRY_CAST, ty) if is_uuid(ty) => array,
            (CAST, ty) if is_text(ty) || ty.is_null() => from_texts(&array, Bad::Fails)?,
            (TRY_CAST, ty) if is_text(ty) || ty.is_null() => from_texts(&array, Bad::Null)?,
            (_, ty) => return Err(refused(format!("{} of {ty}", self.name))),
        };
        Ok(match value {
            ColumnarValue::Scalar(_) => {
                ColumnarValue::Scalar(ScalarValue::try_from_array(&result, 0)?)
            }
            ColumnarValue::Array(_) => ColumnarValue::Array(result),
        })
    }
}

fn call(name: &'static str, value: Expr) -> Expr {
    static CALLS: LazyLock<[Arc<ScalarUDF>; 3]> =
        LazyLock::new(|| [CAST, TRY_CAST, TEXT].map(|name| Arc::new(function(name))));
    let at = [CAST, TRY_CAST, TEXT].iter().position(|n| *n == name);
    let function = Arc::clone(&CALLS[at.unwrap_or_default()]);
    Expr::ScalarFunction(datafusion::logical_expr::expr::ScalarFunction::new_udf(
        function,
        vec![value],
    ))
}

/// Reads the text among `values` as `UUID`s, when another of them is one.
/// Whether one of them is; a value of a third type is `001038`.
fn meet(values: &mut [&mut Expr], schema: &DFSchema) -> Result<bool> {
    let types = values
        .iter()
        .map(|e| e.type_of(schema))
        .collect::<Result<Vec<_>>>()?;
    if !types.iter().any(is_uuid) {
        return Ok(false);
    }
    for (value, ty) in values.iter_mut().zip(&types) {
        if is_text(ty) || ty.is_null() {
            **value = call(CAST, std::mem::take(*value));
        } else if !is_uuid(ty) {
            let name = crate::mixed_bytes::type_name(value, schema)?;
            return Err(sf(SfError::new(
                "001038",
                "22023",
                format!(
                    "SQL compilation error:\nCan not convert parameter '{}' of type [{name}] \
                     into expected type [UUID]",
                    written(value)
                ),
            )));
        }
    }
    Ok(true)
}

/// Reads text beside a `UUID` as one in a comparison. The engine types a
/// comparison of a select list before any pass over the plan runs.
#[derive(Debug)]
pub(crate) struct Planner;

impl ExprPlanner for Planner {
    fn plan_binary_op(
        &self,
        mut expr: RawBinaryExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawBinaryExpr>> {
        use datafusion::sql::sqlparser::ast::BinaryOperator as B;
        let compares = matches!(
            expr.op,
            B::Eq | B::NotEq | B::Lt | B::LtEq | B::Gt | B::GtEq | B::Spaceship
        );
        // Another expression that has no type yet fails where it is planned.
        if compares {
            let mut sides = [&mut expr.left, &mut expr.right];
            if sides.iter().all(|e| e.type_of(schema).is_ok()) {
                meet(&mut sides, schema)?;
            }
        }
        Ok(PlannerResult::Original(expr))
    }
}

/// Whether `plan` has a `UUID`, or a cast to one.
fn mentions(plan: &LogicalPlan) -> Result<bool> {
    let mut found = false;
    plan.apply_with_subqueries(|node| {
        let mut schemas = vec![Arc::clone(node.schema())];
        if let LogicalPlan::TableScan(scan) = node {
            found |= scan
                .source
                .schema()
                .fields()
                .iter()
                .any(|f| is_uuid(f.data_type()));
        }
        schemas.extend(node.inputs().iter().map(|i| Arc::clone(i.schema())));
        found |= schemas
            .iter()
            .any(|s| s.fields().iter().any(|f| is_uuid(f.data_type())));
        node.apply_expressions(|expr| {
            found |= expr.exists(|e| {
                Ok(matches!(e, Expr::ScalarFunction(f)
                    if [CAST, TRY_CAST, TEXT].contains(&f.func.name())))
            })?;
            Ok(TreeNodeRecursion::Continue)
        })?;
        Ok(if found {
            TreeNodeRecursion::Stop
        } else {
            TreeNodeRecursion::Continue
        })
    })?;
    Ok(found)
}

/// The name of the function that converts to `to`, as `001007` names it, and
/// the type as it writes it.
fn target(to: &DataType) -> Option<(&'static str, String)> {
    let function = match to {
        DataType::Decimal128(..) => "TO_NUMBER",
        DataType::Float64 => "TO_DOUBLE",
        DataType::Boolean => "TO_BOOLEAN",
        DataType::Date32 => "TO_DATE",
        DataType::Time64(_) => "TO_TIME",
        _ => return None,
    };
    let ty = crate::sf_type_of(to).ok()?.to_string();
    Some((function, ty))
}

/// `001007`: a cast of the `UUID` `value` to `ty`, which `function` makes.
fn no_cast(value: &Expr, function: &str, ty: &str) -> DataFusionError {
    sf(SfError::new(
        "001007",
        "22023",
        format!(
            "SQL compilation error:\ninvalid type [CAST({} AS {ty})] for parameter '{function}'",
            written(value)
        ),
    ))
}

/// [`no_cast`] by the engine's type.
fn no_cast_from(value: &Expr, to: &DataType) -> DataFusionError {
    match target(to) {
        Some((function, ty)) => no_cast(value, function, &ty),
        None => refused("a cast of a UUID to this type"),
    }
}

/// Reads the text of `x IN (SELECT y …)` as `UUID`s where the other side has
/// them. Whether it changed.
fn in_subquery(e: &mut InSubquery, schema: &DFSchema) -> Result<bool> {
    let inner = e.subquery.subquery.schema();
    let (1, Some((qualifier, field))) = (inner.fields().len(), inner.iter().next()) else {
        return Ok(false);
    };
    let (x, y) = (e.expr.type_of(schema)?, field.data_type());
    if is_text(&x) && is_uuid(y) {
        *e.expr = call(CAST, std::mem::take(e.expr.as_mut()));
        return Ok(true);
    }
    if is_uuid(&x) && is_text(y) {
        let value = call(CAST, Expr::Column(Column::from((qualifier, field))));
        let plan = LogicalPlanBuilder::from(e.subquery.subquery.as_ref().clone())
            .project([value.alias(field.name().clone())])?
            .build()?;
        e.subquery = e.subquery.with_plan(Arc::new(plan));
        return Ok(true);
    }
    Ok(false)
}

/// `expr` with what it does to a `UUID` done as Snowflake does.
fn resolve(mut expr: Expr, schema: &DFSchema) -> Result<Transformed<Expr>> {
    let of = |e: &Expr| e.type_of(schema).map(|ty| is_uuid(&ty));
    let changed = match &mut expr {
        Expr::ScalarFunction(f) if [CAST, TRY_CAST].contains(&f.func.name()) => {
            if let [value] = f.args.as_slice() {
                let ty = value.type_of(schema)?;
                if !(is_text(&ty) || ty.is_null() || is_uuid(&ty)) {
                    return Err(match f.func.name() {
                        _ if crate::variant::Kind::of(&ty).is_some() => {
                            refused("a cast of this type to UUID")
                        }
                        CAST => no_cast_to(&format!("CAST({} AS UUID)", written(value))),
                        _ => no_cast_to(&format!("TRY_CAST({})", written(value))),
                    });
                }
            }
            false
        }
        Expr::ScalarFunction(f) if f.func.name() == "snowmock_cast_varchar" => {
            match f.args.first() {
                Some(value) if of(value)? => {
                    let value = f.args.swap_remove(0);
                    return Ok(Transformed::yes(call(TEXT, value)));
                }
                _ => false,
            }
        }
        Expr::ScalarFunction(f) if f.func.name() == "snowmock_cast_binary" => {
            match f.args.first() {
                Some(value) if of(value)? => {
                    return Err(no_cast(value, "TO_BINARY", "BINARY(67108864)"));
                }
                _ => false,
            }
        }
        Expr::Cast(c) if of(&c.expr)? => {
            let to = c.field.data_type();
            if !is_text(to) {
                return Err(no_cast_from(&c.expr, to));
            }
            // It stays above the text, for the engine's other string types.
            let same = *to == DataType::Utf8;
            let text = call(TEXT, std::mem::take(c.expr.as_mut()));
            if same {
                return Ok(Transformed::yes(text));
            }
            *c.expr = text;
            true
        }
        Expr::InList(list) => {
            let mut values: Vec<&mut Expr> = vec![list.expr.as_mut()];
            values.extend(list.list.iter_mut());
            meet(&mut values, schema)?
        }
        Expr::InSubquery(e) => in_subquery(e, schema)?,
        Expr::Between(b) => meet(
            &mut [b.expr.as_mut(), b.low.as_mut(), b.high.as_mut()],
            schema,
        )?,
        _ => false,
    };
    Ok(Transformed::new_transformed(expr, changed))
}

/// Functions that give one of their arguments back, or only ask for NULL.
const PASS: [&str; 10] = [
    CAST,
    TRY_CAST,
    TEXT,
    "coalesce",
    "nvl",
    "nullif",
    "snowmock_nullable",
    "snowmock_width",
    crate::variant::CELL,
    crate::type_of::NAME,
];

/// `002016` and `001044`: the aggregates that Snowflake refuses for a `UUID`.
fn no_aggregate(name: &str) -> DataFusionError {
    let name = name.to_ascii_uppercase();
    match name.as_str() {
        "MIN" | "MAX" | "MODE" => sf(SfError::new(
            "002016",
            "22000",
            format!("SQL compilation error:\nFunction {name} does not support UUID argument type"),
        )),
        "SUM" | "AVG" => crate::mixed_bytes::invalid_arguments("SUM", "UUID"),
        _ => refused(format!("{name} of a UUID")),
    }
}

/// Whether `op` compares two values.
const fn compares(op: Operator) -> bool {
    matches!(
        op,
        Operator::Eq
            | Operator::NotEq
            | Operator::Lt
            | Operator::LtEq
            | Operator::Gt
            | Operator::GtEq
            | Operator::IsDistinctFrom
            | Operator::IsNotDistinctFrom
    )
}

/// Fails if an expression of `expr` uses a `UUID` in a way that isn't known to
/// give Snowflake's answer.
fn check(expr: &Expr, schema: &DFSchema) -> Result<()> {
    expr.apply(|e| {
        let of = |e: &Expr| e.type_of(schema).map(|ty| is_uuid(&ty));
        let any = |exprs: &[Expr]| {
            exprs
                .iter()
                .try_fold(false, |found, e| Ok::<_, DataFusionError>(found || of(e)?))
        };
        match e {
            Expr::Column(_)
            | Expr::OuterReferenceColumn(..)
            | Expr::Literal(..)
            | Expr::Alias(_)
            | Expr::IsNull(_)
            | Expr::IsNotNull(_)
            | Expr::InList(_)
            | Expr::Between(_)
            | Expr::Exists(_)
            | Expr::ScalarSubquery(_)
            | Expr::GroupingSet(_) => {}
            Expr::BinaryExpr(b) if compares(b.op) => {}
            Expr::InSubquery(s)
                if s.subquery
                    .subquery
                    .schema()
                    .fields()
                    .iter()
                    .all(|f| is_uuid(f.data_type())) => {}
            Expr::ScalarFunction(f) if PASS.contains(&f.func.name()) => {
                let types = f
                    .args
                    .iter()
                    .map(|a| a.type_of(schema))
                    .collect::<Result<Vec<_>>>()?;
                let one = types.iter().all(|ty| is_uuid(ty) || ty.is_null());
                // The others have arguments that are no values.
                let mixes = matches!(f.func.name(), "coalesce" | "nvl" | "nullif");
                if mixes && types.iter().any(is_uuid) && !one {
                    return Err(refused(format!(
                        "{} of a UUID and another type",
                        f.func.name()
                    )));
                }
            }
            Expr::Case(case) => {
                let mut branches = case.when_then_expr.iter().map(|(_, then)| then.as_ref());
                let mut types = branches
                    .by_ref()
                    .chain(case.else_expr.as_deref())
                    .map(|b| b.type_of(schema))
                    .collect::<Result<Vec<_>>>()?;
                types.retain(|ty| !ty.is_null());
                if types.iter().any(is_uuid) && !types.iter().all(is_uuid) {
                    return Err(refused("a conditional of a UUID and another type"));
                }
            }
            Expr::AggregateFunction(f) => {
                if f.func.name() != "count" && any(&f.params.args)? {
                    return Err(no_aggregate(f.func.name()));
                }
            }
            Expr::WindowFunction(w) => {
                let values = ["count", "lag", "lead", "first_value", "last_value"];
                if !values.contains(&w.fun.name()) && any(&w.params.args)? {
                    return Err(no_aggregate(w.fun.name()));
                }
                // The engine has no frame by the values of a struct.
                if w.params.window_frame.units == WindowFrameUnits::Range {
                    for key in &w.params.order_by {
                        if of(&key.expr)? {
                            return Err(refused("a window ordered by a UUID"));
                        }
                    }
                }
            }
            other => {
                let mut found = false;
                other.apply_children(|child| {
                    found |= of(child)?;
                    Ok(TreeNodeRecursion::Continue)
                })?;
                if found {
                    let what = match other {
                        Expr::ScalarFunction(f) => format!("{} of a UUID", f.func.name()),
                        _ => "this use of a UUID".to_string(),
                    };
                    return Err(refused(what));
                }
            }
        }
        Ok(TreeNodeRecursion::Continue)
    })
    .map(|_| ())
}

/// `plan` with its casts and comparisons of `UUID`s, and Snowflake's error or
/// `SNOWMOCK-0001` for what else it does with one.
pub(crate) fn rewrite(plan: LogicalPlan) -> Result<LogicalPlan> {
    if !mentions(&plan)? {
        return Ok(plan);
    }
    let plan = plan.transform_up_with_subqueries(|node| {
        let schema = input_schema(&node)?;
        let node = map_named(node, |e| e.transform_up(|e| resolve(e, &schema)))?;
        node.data.apply_expressions(|e| {
            check(e, &schema)?;
            Ok(TreeNodeRecursion::Continue)
        })?;
        if node.transformed {
            Ok(Transformed::yes(node.data.recompute_schema()?))
        } else {
            Ok(node)
        }
    })?;
    Ok(plan.data)
}

/// The values of `from` as a column of `UUID`s stores them.
pub(crate) fn stored(from: &ArrayRef) -> SfResult<Option<ArrayRef>> {
    let ty = from.data_type();
    if is_uuid(ty) {
        return Ok(Some(Arc::clone(from)));
    }
    if is_text(ty) || ty.is_null() {
        return from_texts(from, Bad::FailsEmpty)
            .map(Some)
            .map_err(|e| crate::engine_error(&e));
    }
    Ok(None)
}
