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
//! - [`rewrite`] makes text of one for a cast to `VARCHAR`, and refuses every use of one that
//!   isn't known to give Snowflake's answer.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};

use arrow::array::{
    Array, ArrayRef, AsArray, Decimal128Array, FixedSizeBinaryArray, FixedSizeBinaryBuilder,
    StringArray, StructArray,
};
use arrow::buffer::NullBuffer;
use arrow::datatypes::{DataType, Field, FieldRef, Fields};
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{Column, DFSchema, JoinType, NullEquality, ScalarValue, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::expr::{Cast, InSubquery, Like, ScalarFunction};
use datafusion::logical_expr::planner::{
    ExprPlanner, PlannerResult, RawAggregateExpr, RawBinaryExpr, RawScalarExpr, RawWindowExpr,
};
use datafusion::logical_expr::{
    ColumnarValue, Expr, LogicalPlan, LogicalPlanBuilder, Operator, ReturnFieldArgs,
    ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, Volatility, WindowFrameUnits,
};
use snowmock_core::{SfError, SfResult};
use uuid::Uuid;

use crate::ltz::{input_schema, is_text, map_named};
use crate::mixed_bytes::written;
use crate::sized;
use crate::typing::TypeOf as _;
use crate::variant::{self, Kind};
use crate::{apart, concat, uuid_v7};

/// The field of the struct.
const FIELD: &str = "uuid";
/// The length of the text of a value.
pub(crate) const TEXT_LENGTH: usize = 36;

const CAST: &str = "snowmock_uuid";
const TRY_CAST: &str = "snowmock_try_uuid";
const TEXT: &str = "snowmock_uuid_text";
/// [`CAST`] of a text beside a `UUID` in a `VALUES` list, where an empty text
/// fails too (recorded 2026-12-31).
const LISTED: &str = "snowmock_uuid_cell";
/// The functions of a statement, which convert as the casts do.
const TO: &str = "to_uuid";
const TRY_TO: &str = "try_to_uuid";
/// The milliseconds of a version 7 value, for `EXTRACT`.
const MILLIS: &str = "snowmock_uuid_millis";
const ALL: [&str; 7] = [CAST, TRY_CAST, TEXT, LISTED, TO, TRY_TO, MILLIS];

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
pub(crate) fn parse(text: &str) -> Option<[u8; 16]> {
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

/// The text of the 16 bytes that are written as `hex`; `None` for another number of them.
pub(crate) fn of_hex(hex: &str) -> Option<String> {
    let bytes = (hex.len() == 32).then(|| Uuid::try_parse(hex).ok())??;
    Some(bytes.hyphenated().to_string())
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

/// The column of `bytes`, none of which is NULL, as `UUID`s.
pub(crate) fn column(bytes: FixedSizeBinaryArray) -> Result<ArrayRef> {
    let column = StructArray::try_new(FIELDS.clone(), vec![Arc::new(bytes)], None)?;
    Ok(Arc::new(column))
}

/// The texts of a column of `UUID`s.
pub(crate) fn texts(values: &ArrayRef) -> ArrayRef {
    let texts = (0..values.len()).map(|row| text_at(values, row));
    Arc::new(texts.collect::<StringArray>())
}

/// The bytes of the value in `row` of a column of `UUID`s; `None` for NULL.
pub(crate) fn bytes_at(values: &ArrayRef, row: usize) -> Option<[u8; 16]> {
    let values = values.as_struct();
    let bytes = values.column(0).as_fixed_size_binary_opt()?;
    if values.is_null(row) || bytes.is_null(row) {
        return None;
    }
    bytes.value(row).try_into().ok()
}

/// The text of that value.
pub(crate) fn text_at(values: &ArrayRef, row: usize) -> Option<String> {
    bytes_at(values, row).map(|bytes| Uuid::from_bytes(bytes).hyphenated().to_string())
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
    ALL.into_iter().map(function)
}

fn function(name: &'static str) -> ScalarUDF {
    ScalarUDF::from(Convert {
        name,
        signature: Signature::user_defined(Volatility::Immutable),
    })
}

/// `001007`: the conversion `value`, which `function` makes, isn't there.
fn invalid_type(value: &str, function: &str) -> DataFusionError {
    sf(SfError::new(
        "001007",
        "22023",
        format!("SQL compilation error:\ninvalid type [{value}] for parameter '{function}'"),
    ))
}

/// Whether the cast function's `try` argument is set.
fn tries(f: &ScalarFunction) -> bool {
    matches!(
        f.args.get(2),
        Some(Expr::Literal(ScalarValue::Boolean(Some(true)), _))
    )
}

/// `001065`: `TRY_CAST` takes only text.
fn no_try_cast(from: &str, to: &str) -> DataFusionError {
    sf(SfError::new(
        "001065",
        "22023",
        format!(
            "SQL compilation error:\nFunction TRY_CAST cannot be used with arguments of types \
             {from} and {to}"
        ),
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
        internal_err!("return_field_from_args is used instead")
    }

    fn coerce_types(&self, types: &[DataType]) -> Result<Vec<DataType>> {
        Ok(types.to_vec())
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        if args.arg_fields.len() != 1 {
            let name = self.name.to_ascii_uppercase();
            return Err(sf(crate::args::arity(&name, 1, args.arg_fields.len())));
        }
        Ok(Arc::new(match self.name {
            MILLIS => Field::new(self.name, DataType::Decimal128(38, 0), true),
            TEXT => sized::longest(Field::new(self.name, DataType::Utf8, true)),
            _ => Field::new(self.name, struct_type(), true),
        }))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let [value] = args.args.as_slice() else {
            return Err(refused(self.name));
        };
        let array = value.to_array(1)?;
        let result: ArrayRef = match (self.name, array.data_type()) {
            (TEXT, ty) if is_uuid(ty) => texts(&array),
            (MILLIS, ty) if is_uuid(ty) => {
                let millis = (0..array.len()).map(|row| {
                    bytes_at(&array, row)
                        .and_then(uuid_v7::millis)
                        .map(i128::from)
                });
                Arc::new(
                    millis
                        .collect::<Decimal128Array>()
                        .with_precision_and_scale(38, 0)?,
                )
            }
            (CAST | TRY_CAST | LISTED | TO | TRY_TO, ty) if is_uuid(ty) => array,
            (LISTED, ty) if is_text(ty) || ty.is_null() => from_texts(&array, Bad::FailsEmpty)?,
            (CAST | TO, ty) if is_text(ty) || ty.is_null() => from_texts(&array, Bad::Fails)?,
            (TRY_CAST | TRY_TO, ty) if is_text(ty) || ty.is_null() => {
                from_texts(&array, Bad::Null)?
            }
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
    static CALLS: LazyLock<[Arc<ScalarUDF>; 7]> =
        LazyLock::new(|| ALL.map(|name| Arc::new(function(name))));
    let at = ALL.iter().position(|n| *n == name);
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
    // Beside a `VARIANT` all are one (recorded 2026-12-31).
    if types.iter().any(|ty| Kind::of(ty) == Some(Kind::Variant)) {
        for (value, ty) in values.iter_mut().zip(&types) {
            if is_uuid(ty) {
                **value = variant::to_variant_call(std::mem::take(*value));
            } else if Kind::of(ty) != Some(Kind::Variant) {
                return Err(refused(
                    "a comparison of a UUID, a VARIANT and another type",
                ));
            }
        }
        return Ok(true);
    }
    for (value, ty) in values.iter_mut().zip(&types) {
        if is_text(ty) || ty.is_null() {
            **value = call(CAST, std::mem::take(*value));
        } else if Kind::of(ty).is_some() {
            return Err(refused("a comparison of a UUID and an OBJECT or ARRAY"));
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
pub(crate) struct Planner {
    /// Set for a statement with an argument that was written twice, whose two copies are one
    /// written call ([`apart`]).
    pub(crate) copies: Arc<AtomicBool>,
}

/// The part of a `DATE_PART`, a word or a string, as it is written.
fn part_name(part: &Expr) -> Option<String> {
    match part {
        Expr::Column(c) => Some(c.name.clone()),
        Expr::Literal(value, _) => value.try_as_str().flatten().map(str::to_string),
        _ => None,
    }
}

/// `EXTRACT(part FROM value)` of a `UUID`, which has the milliseconds alone:
/// `001008` for another part (recorded 2026-12-31).
fn time_of(part: &str, value: &Expr) -> Result<Expr> {
    let known = ["epoch_millisecond", "epoch_milliseconds"];
    if known.iter().any(|k| part.eq_ignore_ascii_case(k)) {
        return Ok(call(MILLIS, value.clone()));
    }
    Err(sf(SfError::new(
        "001008",
        "22023",
        format!(
            "SQL compilation error:\ninvalid value [{part}] for parameter 'EXTRACT date/time part'"
        ),
    )))
}

/// Whether Snowflake takes a `UUID` for the scalar function `name`, or this
/// module or the function itself says what is wrong with one.
fn takes(name: &str) -> bool {
    let known = [
        "iff",
        "nvl2",
        "ifnull",
        "decode",
        "equal_null",
        "greatest",
        "least",
        "hash",
        "zeroifnull",
    ];
    PASS.contains(&name)
        || HOLD.contains(&name)
        || known.contains(&name)
        || ["snowmock_", "to_", "try_to_"]
            .iter()
            .any(|start| name.starts_with(start))
}

/// The text functions that take a `UUID` as its text, as `x::VARCHAR` gives it (recorded
/// 2026-12-31, #1447), by the name the planner sees, each with the arguments that are
/// texts: an empty list for all of them. A `UUID` in another argument is refused as before.
fn text_arguments(name: &str) -> Option<&'static [usize]> {
    let at: &[usize] = match name {
        "upper" | "lower" | "character_length" | "concat" | "concat_ws" | "replace"
        | "contains" | "startswith" | "endswith" | "reverse" | "initcap" | "translate" | "md5"
        | "md5_binary" | "sha1" | "hex_encode" | "base64_encode" | "regexp_like"
        | "regexp_replace" | "octet_length" | "bit_length" | "ascii" | "soundex"
        | "editdistance" => &[],
        "left" | "right" | "repeat" | "sha2" | "substr" => &[0],
        "split_part" | "split" | "strtok" | "strtok_to_array" | "regexp_substr"
        | "regexp_count" | "regexp_instr" | "ltrim" | "rtrim" | "btrim" | "position" => &[0, 1],
        "lpad" | "rpad" => &[0, 2],
        "insert" => &[0, 3],
        _ => return None,
    };
    Some(at)
}

/// Whether `arg` reads a parameter of a lambda, whose declared type no pass has checked
/// against the elements: it stays refused.
fn of_lambda(arg: &Expr) -> bool {
    arg.exists(|e| Ok(matches!(e, Expr::LambdaVariable(_))))
        .unwrap_or(true)
}

/// Makes each `UUID` among the text arguments `at` of `args` its text.
fn as_texts(args: &mut [Expr], at: &[usize], schema: &DFSchema) -> bool {
    let mut changed = false;
    for (i, arg) in args.iter_mut().enumerate() {
        // A chain of `||` is a text, and its type takes long to find.
        if (at.is_empty() || at.contains(&i))
            && !concat::is_chain(arg)
            && !of_lambda(arg)
            && arg.type_of(schema).is_ok_and(|ty| is_uuid(&ty))
        {
            *arg = call(TEXT, std::mem::take(arg));
            changed = true;
        }
    }
    changed
}

/// Reads the texts among `values`, which are results of one conditional, as `UUID`s when
/// another of them is one: Snowflake's result is then a `UUID` (recorded 2026-12-31,
/// #1447). Nothing changes beside another type, which [`check`] refuses.
fn read_beside(mut values: Vec<&mut Expr>, schema: &DFSchema) -> Result<bool> {
    let mut types = Vec::with_capacity(values.len());
    for value in &values {
        // A chain of `||` is a text, and its type takes long to find.
        types.push(if concat::is_chain(value) {
            DataType::Utf8
        } else {
            value.type_of(schema)?
        });
    }
    let taken = |ty: &DataType| is_uuid(ty) || is_text(ty) || ty.is_null();
    if !types.iter().any(is_uuid) || !types.iter().all(taken) {
        return Ok(false);
    }
    let mut changed = false;
    for (value, ty) in values.iter_mut().zip(&types) {
        if is_text(ty) {
            **value = call(CAST, std::mem::take(*value));
            changed = true;
        }
    }
    Ok(changed)
}

/// The arguments of the conditional `name` that it may return, read by [`read_beside`].
fn conditional_texts(name: &str, args: &mut [Expr], schema: &DFSchema) -> Result<()> {
    let skip = match name {
        "coalesce"
        | "nvl"
        | "ifnull"
        | "greatest"
        | "least"
        | "greatest_ignore_nulls"
        | "least_ignore_nulls" => 0,
        "iff" | "nvl2" => 1,
        // `NULLIF` returns its first argument, so only the second is read for it.
        "nullif"
            if args
                .first()
                .is_some_and(|a| a.type_of(schema).is_ok_and(|ty| is_uuid(&ty))) =>
        {
            0
        }
        crate::branches::CASE => {
            if let Some(Expr::Case(case)) = args.first_mut() {
                let thens = case
                    .when_then_expr
                    .iter_mut()
                    .map(|(_, then)| then.as_mut());
                read_beside(thens.chain(case.else_expr.as_deref_mut()).collect(), schema)?;
            }
            return Ok(());
        }
        _ => return Ok(()),
    };
    read_beside(args.iter_mut().skip(skip).collect(), schema)?;
    Ok(())
}

impl Planner {
    fn apart(&self, args: &mut [Expr]) -> Result<()> {
        apart::apart(args, self.copies.load(Ordering::Relaxed))
    }
}

impl ExprPlanner for Planner {
    /// Other functions have errors of their own for the engine's type.
    /// `EXTRACT` is a call of `DATE_PART` here.
    fn plan_scalar(
        &self,
        expr: RawScalarExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawScalarExpr>> {
        let mut expr = expr;
        if let Some(at) = text_arguments(expr.func.name()) {
            as_texts(&mut expr.args, at, schema);
        }
        conditional_texts(expr.func.name(), &mut expr.args, schema)?;
        let name = expr.func.name();
        let is_one = |e: &Expr| e.type_of(schema).is_ok_and(|ty| is_uuid(&ty));
        if let ("date_part", [part, value]) = (name, expr.args.as_slice())
            && is_one(value)
            && let Some(part) = part_name(part)
        {
            return Ok(PlannerResult::Planned(time_of(&part, value)?));
        }
        let any = expr.args.iter().any(is_one);
        if any && !takes(name) {
            return Err(refused(format!("{} of a UUID", name.to_ascii_uppercase())));
        }
        // One of these makes a `VARIANT` of both, but `EQUAL_NULL` compares.
        let is_variant = |e: &Expr| {
            e.type_of(schema)
                .is_ok_and(|ty| Kind::of(&ty) == Some(Kind::Variant))
        };
        let joins = !HOLD.contains(&name) && !name.starts_with("snowmock_") && name != "equal_null";
        if any && joins && expr.args.iter().any(is_variant) {
            return Err(refused(format!(
                "{} of a UUID and a VARIANT",
                name.to_ascii_uppercase()
            )));
        }
        Ok(PlannerResult::Original(expr))
    }

    fn plan_aggregate(
        &self,
        mut expr: RawAggregateExpr,
    ) -> Result<PlannerResult<RawAggregateExpr>> {
        self.apart(&mut expr.args)?;
        Ok(PlannerResult::Original(expr))
    }

    fn plan_window(&self, mut expr: RawWindowExpr) -> Result<PlannerResult<RawWindowExpr>> {
        self.apart(&mut expr.args)?;
        Ok(PlannerResult::Original(expr))
    }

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
        if matches!(expr.op, B::StringConcat) {
            as_texts(std::slice::from_mut(&mut expr.left), &[], schema);
            as_texts(std::slice::from_mut(&mut expr.right), &[], schema);
        }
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
                    if ALL.contains(&f.func.name()) || uuid_v7::is_one(&f.func)))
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

/// `001007`: a cast of the `UUID` `value` to the engine's type `to`.
fn no_cast_from(value: &Expr, to: &DataType) -> DataFusionError {
    match target(to) {
        Some((function, ty)) => {
            invalid_type(&format!("CAST({} AS {ty})", written(value)), function)
        }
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
        Expr::ScalarFunction(f) if [CAST, TRY_CAST, TO, TRY_TO].contains(&f.func.name()) => {
            let name = f.func.name().to_string();
            if let [value] = f.args.as_mut_slice() {
                let ty = value.type_of(schema)?;
                // The function takes no `NULL` without a type, but `TRY_CAST` does.
                if name == TRY_TO && ty.is_null() {
                    return Err(no_try_cast("NULL", "UUID"));
                }
                if Kind::of(&ty) == Some(Kind::Variant) {
                    if [TRY_CAST, TRY_TO].contains(&&*name) {
                        return Err(no_try_cast("VARIANT", "UUID"));
                    }
                    *value = variant::scalar_call(std::mem::take(value), "UUID");
                    return Ok(Transformed::yes(expr));
                }
                if !(is_text(&ty) || ty.is_null() || is_uuid(&ty)) {
                    let value = written(value);
                    let shown = match name.as_str() {
                        CAST => format!("CAST({value} AS UUID)"),
                        TRY_CAST => format!("TRY_CAST({value})"),
                        _ => format!("{}({value})", name.to_ascii_uppercase()),
                    };
                    return Err(invalid_type(&shown, "TO_UUID"));
                }
            }
            false
        }
        Expr::ScalarFunction(f) if f.func.name() == "snowmock_cast_varchar" => {
            match f.args.first() {
                Some(value) if of(value)? => {
                    let length = match f.args.get(1) {
                        Some(Expr::Literal(ScalarValue::Int64(Some(n)), _)) => *n,
                        _ => 0,
                    };
                    if tries(f) {
                        return Err(no_try_cast("UUID", &format!("VARCHAR({length})")));
                    }
                    // Of a constant, Snowflake keeps all 36 characters in the
                    // shorter type; of a column it is `100078`.
                    if length < 36 && !f.args[0].any_column_refs() {
                        return Err(refused(
                            "a cast of a constant UUID to a VARCHAR under 36 characters",
                        ));
                    }
                    f.args[0] = call(TEXT, std::mem::take(&mut f.args[0]));
                    true
                }
                _ => false,
            }
        }
        Expr::ScalarFunction(f) if f.func.name() == "snowmock_cast_binary" => {
            match f.args.first() {
                Some(value) if of(value)? => {
                    let value = if tries(f) {
                        format!("TRY_CAST({})", written(value))
                    } else {
                        format!("CAST({} AS BINARY(67108864))", written(value))
                    };
                    return Err(invalid_type(&value, "TO_BINARY"));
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
        // `SUBSTR` and `TRIM` are built without a call of `plan_scalar`.
        Expr::ScalarFunction(f) if ["substr", "btrim"].contains(&f.func.name()) => {
            match text_arguments(f.func.name()) {
                Some(at) => as_texts(&mut f.args, at, schema),
                None => false,
            }
        }
        Expr::Like(like) | Expr::SimilarTo(like) => like_texts(like, schema),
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

/// The text of the `UUID` side of a `LIKE`, whose pattern is a text too.
fn like_texts(like: &mut Like, schema: &DFSchema) -> bool {
    let mut changed = false;
    for side in [&mut like.expr, &mut like.pattern] {
        if !of_lambda(side) && side.type_of(schema).is_ok_and(|ty| is_uuid(&ty)) {
            **side = call(TEXT, std::mem::take(side.as_mut()));
            changed = true;
        }
    }
    changed
}

/// Functions that give one of their arguments back, or only ask for NULL.
const PASS: [&str; 19] = [
    "greatest",
    "least",
    "greatest_ignore_nulls",
    "least_ignore_nulls",
    "nvl2",
    CAST,
    TO,
    TRY_TO,
    MILLIS,
    LISTED,
    TRY_CAST,
    TEXT,
    "coalesce",
    "nvl",
    "nullif",
    "snowmock_nullable",
    "snowmock_width",
    variant::CELL,
    crate::type_of::NAME,
];

/// The functions that put a value in a `VARIANT`, an `OBJECT` or an `ARRAY`, or
/// look for one there, with a recorded answer for a `UUID`.
const HOLD: [&str; 13] = [
    "to_variant",
    "to_json",
    "typeof",
    "array_construct",
    "array_append",
    "array_prepend",
    "array_insert",
    "array_remove",
    "array_contains",
    "array_position",
    "object_construct",
    "object_construct_keep_null",
    "object_insert",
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

/// Refuses a function of [`PASS`] that may return one of several values, of which some are
/// `UUID`s and others not.
fn pass(f: &ScalarFunction, schema: &DFSchema) -> Result<()> {
    let types = f
        .args
        .iter()
        .map(|a| a.type_of(schema))
        .collect::<Result<Vec<_>>>()?;
    let one = types.iter().all(|ty| is_uuid(ty) || ty.is_null());
    // The others have arguments that are no values.
    let mixes = matches!(
        f.func.name(),
        "coalesce"
            | "nvl"
            | "nullif"
            | "greatest"
            | "least"
            | "greatest_ignore_nulls"
            | "least_ignore_nulls"
    );
    if mixes && types.iter().any(is_uuid) && !one {
        return Err(refused(format!(
            "{} of a UUID and another type",
            f.func.name()
        )));
    }
    Ok(())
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
            Expr::ScalarFunction(f) if PASS.contains(&f.func.name()) => pass(f, schema)?,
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
            Expr::ScalarFunction(f) if HOLD.contains(&f.func.name()) => {}
            Expr::AggregateFunction(f) => {
                let name = f.func.name();
                let takes = name == "count" || variant::ARRAY_AGG == name || name == "object_agg";
                if !takes && any(&f.params.args)? {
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

/// Refuses a column of a set operation or a join's keys of a `UUID` and another
/// type. Snowflake makes a `VARIANT` or a `UUID` of both.
fn one_type<'a>(types: impl Iterator<Item = &'a DataType>) -> Result<()> {
    let types: Vec<&DataType> = types.filter(|ty| !ty.is_null()).collect();
    if types.iter().any(|ty| is_uuid(ty)) && !types.iter().all(|ty| is_uuid(ty)) {
        return Err(refused(
            "a set operation or a join key of a UUID and another type",
        ));
    }
    Ok(())
}

/// `010003`: an `ASOF` join can't match by a `UUID` (recorded 2026-12-31).
fn no_match_condition() -> DataFusionError {
    sf(SfError::new(
        "010003",
        "42601",
        "SQL compilation error:\nMATCH_CONDITION clause is invalid: The left and right side \
         expressions must be numeric or timestamp expressions.",
    ))
}

/// Reads the texts beside a `UUID` in a column of an `INSERT`'s `VALUES` as
/// `UUID`s, whatever the table's column is (recorded 2026-12-31). The cells of
/// that list are text already, a `UUID`'s by the engine's own cast. Whether it
/// changed.
fn listed(rows: &mut [Vec<Expr>]) -> bool {
    fn is_one(cell: &Expr) -> bool {
        match cell {
            Expr::Alias(a) => is_one(&a.expr),
            Expr::Cast(c) => is_one(&c.expr),
            Expr::ScalarFunction(f) if f.func.name() == snowmock_sql::LIST_CELL => {
                f.args.first().is_some_and(is_one)
            }
            Expr::ScalarFunction(f) => f.func.name() == TEXT,
            _ => false,
        }
    }
    let mut changed = false;
    for at in 0..rows.first().map_or(0, Vec::len) {
        if !rows.iter().any(|row| is_one(&row[at])) {
            continue;
        }
        for cell in rows.iter_mut().map(|row| &mut row[at]) {
            let null = matches!(&*cell, Expr::Literal(value, _) if value.is_null());
            if !null && !is_one(cell) {
                let value = std::mem::take(cell);
                *cell = match value.type_of(&DFSchema::empty()) {
                    Ok(ty) if ty != DataType::Utf8 => {
                        let text = Expr::Cast(Cast::new(Box::new(value), DataType::Utf8));
                        let read = call(TEXT, call(LISTED, text));
                        Expr::Cast(Cast::new(Box::new(read), ty))
                    }
                    _ => call(TEXT, call(LISTED, value)),
                };
                changed = true;
            }
        }
    }
    changed
}

/// `plan` with its casts and comparisons of `UUID`s, and Snowflake's error or
/// `SNOWMOCK-0001` for what else it does with one.
pub(crate) fn rewrite(plan: LogicalPlan) -> Result<LogicalPlan> {
    let plan = apart::subqueries_apart(plan)?;
    if !mentions(&plan)? {
        return Ok(plan);
    }
    let plan = plan.transform_up_with_subqueries(|node| {
        let mut schema = input_schema(&node)?;
        let mut node = map_named(node, |e| e.transform_up(|e| resolve(e, &schema)))?;
        if let LogicalPlan::Values(values) = &mut node.data {
            node.transformed |= listed(&mut values.values);
        }
        match &mut node.data {
            LogicalPlan::Union(union) => {
                node.transformed |= inputs_beside(&mut union.inputs)?;
            }
            // An `EXCEPT` and an `INTERSECT` are joins that take a NULL for a NULL.
            LogicalPlan::Join(join)
                if matches!(join.join_type, JoinType::LeftSemi | JoinType::LeftAnti)
                    && join.null_equality == NullEquality::NullEqualsNull =>
            {
                let mut inputs = [Arc::clone(&join.left), Arc::clone(&join.right)];
                if inputs_beside(&mut inputs)? {
                    [join.left, join.right] = inputs;
                    node.transformed = true;
                    // Its keys are read by the columns as they are now.
                    schema = input_schema(&node.data)?;
                }
            }
            _ => {}
        }
        match &node.data {
            LogicalPlan::Union(union) => {
                for at in 0..union.schema.fields().len() {
                    let types = union
                        .inputs
                        .iter()
                        .map(|i| i.schema().field(at).data_type());
                    one_type(types)?;
                }
            }
            // An `EXCEPT` and an `INTERSECT` are joins too.
            LogicalPlan::Join(join) => {
                for (left, right) in &join.on {
                    let types = [left.type_of(&schema)?, right.type_of(&schema)?];
                    one_type(types.iter())?;
                }
            }
            _ => {}
        }
        if let LogicalPlan::AsOfJoin(join) = &node.data {
            let matched = &join.match_condition;
            for side in [&matched.left, &matched.right] {
                if is_uuid(&side.type_of(&schema)?) {
                    return Err(no_match_condition());
                }
            }
        }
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

/// Reads the text columns of the inputs of a set operation as `UUID`s where another input
/// has them (recorded 2026-12-31, #1447). Whether it changed.
fn inputs_beside(inputs: &mut [Arc<LogicalPlan>]) -> Result<bool> {
    let columns = inputs.first().map_or(0, |i| i.schema().fields().len());
    let mut read = vec![false; columns];
    for (at, read) in read.iter_mut().enumerate() {
        let types = inputs.iter().map(|i| i.schema().field(at).data_type());
        let types: Vec<&DataType> = types.filter(|ty| !ty.is_null()).collect();
        let taken = |ty: &&DataType| is_uuid(ty) || is_text(ty);
        *read = types.iter().any(|ty| is_uuid(ty))
            && types.iter().any(|ty| is_text(ty))
            && types.iter().all(taken);
    }
    if !read.contains(&true) {
        return Ok(false);
    }
    for input in inputs {
        let schema = Arc::clone(input.schema());
        let exprs = schema.iter().enumerate().map(|(at, (qualifier, field))| {
            let column = Expr::Column(Column::from((qualifier, field)));
            if read[at] && is_text(field.data_type()) {
                call(CAST, column).alias_qualified(qualifier.cloned(), field.name())
            } else {
                column
            }
        });
        let exprs: Vec<Expr> = exprs.collect();
        let plan = LogicalPlanBuilder::from(input.as_ref().clone())
            .project(exprs)?
            .build()?;
        *input = Arc::new(plan);
    }
    Ok(true)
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
