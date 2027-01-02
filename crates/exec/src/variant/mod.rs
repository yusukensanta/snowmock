//! `VARIANT`, `OBJECT` and `ARRAY` values in the engine (ADR 0012).
//!
//! The engine has no such types, so a semi-structured value is a struct with
//! one string field that holds the value's canonical JSON text
//! ([`json::Json::stored`]). The field's name says which of the three types
//! it is (`variant`, `object`, `array`), so the engine's type checks tell them
//! apart from each other and from a string, and a function that doesn't know
//! them fails instead of reading the text. SQL NULL is a NULL struct; JSON
//! `null` is the text `null`.
//!
//! - [`functions`] has `PARSE_JSON`, `TO_JSON`, `TO_VARIANT`, `TO_OBJECT` and
//!   `TO_ARRAY`. The query rewrite (`snowmock_sql`) turns `x::VARIANT`,
//!   `x::OBJECT` and `x::ARRAY` into the last three.
//! - [`rewrite`] makes the casts *from* a semi-structured value, and refuses
//!   every other use of one that the engine would answer in its own way.
//! - [`store`] is the conversion an `INSERT` or `UPDATE` applies to a value
//!   written to a column of these types.
//! - The result conversion (`crate::value_at`) hands a driver the pretty text.

mod array_union;
mod arrays;
mod as_number;
mod cells;
mod compare;
mod construct;
mod extreme;
mod flatten;
mod functions;
pub(crate) mod implicit;
mod ip;
pub mod json;
#[cfg(test)]
mod json_recorded;
mod lateral;
mod object_agg;
mod path;
mod printed;
mod rewrite;
mod split_to_table;
pub(crate) mod typed;
pub(crate) mod unread;
mod url;
mod xml;

use crate::typing::TypeOf as _;
pub(crate) use arrays::invalid_types;
pub(crate) use functions::{
    CELL, SCALAR, convert, scalar_call, to_call, to_variant_call, values, values_of_scale,
};
pub(crate) use implicit::{VARIANT_TEXT, columns_for_stars, is_kept, unkept};
use std::sync::Arc;

use arrow::array::timezone::Tz;
use arrow::array::{Array, ArrayRef, AsArray, StringArray, StructArray};
use arrow::datatypes::{DataType, Field, Fields, Float64Type};
use datafusion::common::{DFSchema, ScalarValue};
use datafusion::error::DataFusionError;
use datafusion::logical_expr::AggregateUDF;
use datafusion::logical_expr::planner::ExprPlanner;
use datafusion::logical_expr::{Expr, ScalarUDF};
use datafusion::prelude::{DataFrame, SessionContext};
use snowmock_core::{SfError, SfResult, SfType};

use crate::session_formats::Storing;

pub(crate) use array_union::{NAME as ARRAY_UNION_AGG, function as array_union_agg};
pub(crate) use construct::{ARRAY_AGG, array_agg_distinct};
pub(crate) use rewrite::rewrite;

/// `function`, an aggregate that makes an array or an object, as a correlated scalar
/// subquery has it: NULL for an outer row without a match (recorded 2026-12-26).
/// `expr` as it is before it is read as a function takes it.
pub(crate) fn unread(expr: &datafusion::logical_expr::Expr) -> &datafusion::logical_expr::Expr {
    implicit::unmarked(expr)
}

pub(crate) fn alone(function: &AggregateUDF) -> Option<AggregateUDF> {
    match function.name() {
        ARRAY_UNION_AGG => Some(array_union_agg(true)),
        object_agg::OBJECT_AGG => Some(object_agg::function(true)),
        _ => construct::array_agg_alone(function),
    }
}

/// Whether `name` is an engine function that gives the lists of a table function
/// in a `FROM` clause.
fn gives_lists(name: &str) -> bool {
    name == flatten::FLATTEN || split_to_table::is_ours(name)
}

/// The function `name`, one of those, with a counter of its own: `SEQ` numbers
/// the input rows of each call from 1 (recorded 2026-12-26).
fn counting(name: &str) -> ScalarUDF {
    if name == flatten::FLATTEN {
        flatten::function()
    } else {
        split_to_table::function(name)
    }
}

use json::Json;

/// Registers the functions in an engine session. After the wrappers that
/// derive a result's nullability from the arguments: `PARSE_JSON('')` is NULL
/// though its argument is not.
pub(crate) fn register(ctx: &SessionContext) {
    // The functions that take a lambda over an array.
    crate::higher_order::register(ctx);
    let scalars = functions::functions()
        .into_iter()
        .chain(path::functions())
        .chain(construct::functions())
        .chain(arrays::functions())
        .chain(as_number::functions())
        .chain(split_to_table::functions())
        .chain(compare::functions())
        .chain([
            flatten::function(),
            url::function(),
            ip::function(),
            xml::function(),
        ])
        .chain(implicit::markers())
        .chain([implicit::ordered_function()]);
    for f in [
        construct::array_agg(),
        object_agg::function(false),
        array_union::function(false),
    ] {
        ctx.register_udaf(f);
    }
    for f in scalars {
        ctx.register_udf(f);
    }
}

/// The planner of what Snowflake converts by itself, which comes before every
/// other one, and the switch of its second try ([`plan_again`]).
pub(crate) fn planner() -> (Arc<dyn ExprPlanner>, Arc<implicit::Arguments>) {
    let arguments = Arc::new(implicit::Arguments::default());
    let planner = implicit::Planner {
        arguments: Arc::clone(&arguments),
    };
    (Arc::new(planner), arguments)
}

/// Whether `error` names the engine type of a semi-structured value. A
/// `TIMESTAMP_TZ` is a struct too.
fn about_value(error: &DataFusionError) -> bool {
    let text = error.to_string();
    text.contains("Struct(")
        && Kind::ALL
            .iter()
            .any(|kind| text.contains(&format!("\"{}\"", kind.field())))
}

/// Plans `sql` once more if it failed over a struct with `error`: this time
/// the planner says what an aggregate reads a `VARIANT` as.
pub(crate) async fn plan_again(
    ctx: &SessionContext,
    sql: &str,
    error: DataFusionError,
) -> Result<DataFrame, DataFusionError> {
    let arguments = ctx
        .state_ref()
        .read()
        .config()
        .get_extension::<implicit::Arguments>();
    let again = about_value(&error) || crate::boolean_text::about(&error);
    let Some(arguments) = arguments.filter(|_| again) else {
        return Err(error);
    };
    arguments.set(true);
    let text = implicit::second_text(sql);
    let planned = crate::order_by_all::sql(ctx, text.as_deref().unwrap_or(sql)).await;
    arguments.set(false);
    // What is still about a struct says less than the first error.
    planned.map_err(|e| if about_value(&e) { error } else { e })
}

/// Which of the three semi-structured types a value has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Kind {
    Variant,
    Object,
    Array,
}

impl Kind {
    const ALL: [Self; 3] = [Self::Variant, Self::Object, Self::Array];

    /// The name of the struct's field, which is what tells the types apart.
    const fn field(self) -> &'static str {
        match self {
            Self::Variant => "variant",
            Self::Object => "object",
            Self::Array => "array",
        }
    }

    fn fields(self) -> Fields {
        Fields::from(vec![Field::new(self.field(), DataType::Utf8, true)])
    }

    /// The Snowflake type.
    pub(crate) const fn sf_type(self) -> SfType {
        match self {
            Self::Variant => SfType::Variant,
            Self::Object => SfType::Object,
            Self::Array => SfType::Array,
        }
    }

    /// The type a value of this kind has in the engine and in a partition.
    pub(crate) fn data_type(self) -> DataType {
        DataType::Struct(self.fields())
    }

    /// The kind `t` is the engine type of, if any.
    pub(crate) fn of(t: &DataType) -> Option<Self> {
        let DataType::Struct(fields) = t else {
            return None;
        };
        let [field] = fields.iter().as_slice() else {
            return None;
        };
        Self::ALL
            .into_iter()
            .find(|k| field.name() == k.field() && *field.data_type() == DataType::Utf8)
    }

    /// The kind of a column declared as `ty`, if it is semi-structured.
    pub(crate) const fn of_sf(ty: SfType) -> Option<Self> {
        match ty {
            SfType::Variant => Some(Self::Variant),
            SfType::Object => Some(Self::Object),
            SfType::Array => Some(Self::Array),
            _ => None,
        }
    }

    /// A column of this kind from each row's canonical text (`None`: NULL).
    pub(crate) fn column(self, texts: StringArray) -> ArrayRef {
        let nulls = texts.nulls().cloned();
        Arc::new(StructArray::new(
            self.fields(),
            vec![Arc::new(texts) as ArrayRef],
            nulls,
        ))
    }
}

/// The canonical text of row `i` of a semi-structured column, `None` for NULL.
fn text_at(column: &StructArray, i: usize) -> Option<&str> {
    let texts = column.column(0).as_string::<i32>();
    // A NULL struct's child is arbitrary.
    (column.is_valid(i) && texts.is_valid(i)).then(|| texts.value(i))
}

/// The text a driver receives for row `i` of a semi-structured column, in a
/// session with the time zone `zone`; without one, as the value was written.
pub(crate) fn display_at(
    column: &ArrayRef,
    i: usize,
    zone: Option<Tz>,
) -> SfResult<Option<String>> {
    let Some(text) = text_at(column.as_struct(), i) else {
        return Ok(None);
    };
    let mut value = json::read(text)?;
    if let Some(zone) = zone {
        value.show_in(zone);
    }
    Ok(Some(value.pretty()))
}

/// The type of [`comparable`] for a column of the type `ty`.
pub(crate) fn key_type(ty: &DataType) -> DataType {
    if Kind::of(ty).is_some() || crate::timestamp_tz::is_timestamp_tz(ty) {
        DataType::Binary
    } else {
        ty.clone()
    }
}

/// `column`, or bytes that order like its values where the engine can't order
/// them itself.
pub(crate) fn comparable(column: &ArrayRef) -> Result<ArrayRef, DataFusionError> {
    // `-0` equals `0`.
    if *column.data_type() == DataType::Float64 {
        let values = column.as_primitive::<Float64Type>();
        let values = values.unary::<_, Float64Type>(|v| if v == 0.0 { 0.0 } else { v });
        return Ok(Arc::new(values));
    }
    if key_type(column.data_type()) == *column.data_type() {
        return Ok(Arc::clone(column));
    }
    compare::keys(column).map_err(|e| DataFusionError::External(Box::new(e)))
}

/// The text of `value`, a `TIMESTAMP_TZ`, which the engine can't cast.
pub(crate) fn text_of(value: Expr) -> Expr {
    functions::scalar_call(functions::to_variant_call(value), "VARCHAR")
}

/// `001044` for an `ARRAY_UNION_AGG` of `args` if they aren't arrays.
pub(crate) fn check_array_union(args: &[Expr], schema: &DFSchema) -> Result<(), DataFusionError> {
    for arg in args {
        let ty = arg.type_of(schema)?;
        if !ty.is_null() && !matches!(Kind::of(&ty), Some(Kind::Array | Kind::Variant)) {
            let name = "ARRAY_UNION_AGG";
            return Err(crate::mixed_bytes::no_such_arguments(name, args, schema)?);
        }
    }
    Ok(())
}

/// An `ARRAY` of the values of `column`.
pub(crate) fn array_of(column: &ArrayRef) -> Result<ScalarValue, DataFusionError> {
    let items = functions::values(column).map_err(|e| DataFusionError::External(Box::new(e)))?;
    let items = items.into_iter().map(|v| v.unwrap_or(Json::Undefined));
    let text = Json::Array(items.collect()).stored();
    ScalarValue::try_from_array(&Kind::Array.column(StringArray::from(vec![Some(text)])), 0)
}

/// `100071`: a value whose kind does not convert to `target`.
fn failed_cast(value: &Json, target: &str) -> SfError {
    SfError::new(
        "100071",
        "22000",
        format!(
            "Failed to cast variant value {} to {target}",
            value.compact()
        ),
    )
}

/// `002023`: a value of the type `got` for the column `name`.
pub(crate) fn mismatch(name: &str, column: SfType, got: &str) -> SfError {
    SfError::new(
        "002023",
        "22000",
        format!(
            "SQL compilation error:\nExpression type does not match column data type, expecting {column} but got {got} for column {name}"
        ),
    )
}

/// `from` as a column of `kind`, the way an `INSERT` or `UPDATE` writes a
/// value to a column declared with that type (recorded 2026-12-25). `None`
/// for a type that such a column doesn't take, whatever the rows hold.
///
/// A `VARIANT` column takes any semi-structured value, a number and a boolean,
/// an `OBJECT` or `ARRAY` column a value of its own type or a `VARIANT`, which
/// is cast. A `VARIANT` column takes a `UUID` too (recorded 2026-12-31). A string is no `VARIANT` value here, though `TO_VARIANT` makes one
/// of it; a constant one in an `UPDATE` or a `MERGE` (`constant`) is read as `PARSE_JSON` reads it.
pub(crate) fn store(kind: Kind, from: &ArrayRef, constant: bool) -> SfResult<Option<ArrayRef>> {
    let ty = from.data_type();
    let takes = match (kind, Kind::of(ty)) {
        (Kind::Variant, Some(_)) | (_, Some(Kind::Variant)) => true,
        (kind, Some(own)) => own == kind,
        (Kind::Variant, None) => {
            ty.is_numeric()
                || matches!(ty, DataType::Null | DataType::Boolean)
                || crate::uuid_type::is_uuid(ty)
        }
        (_, None) => *ty == DataType::Null,
    };
    if takes {
        return functions::convert(kind, from).map(Some);
    }
    if constant
        && matches!(
            ty,
            DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
        )
    {
        // An OBJECT or ARRAY column takes JSON of any kind this way.
        return functions::parse_column(from, kind, json::Duplicates::Reject).map(Some);
    }
    Ok(None)
}

pub(crate) use functions::{reads, set_format};
pub(crate) use printed::{print_arguments, printed_column};

/// The values of a `VARIANT` column as text for a column of the type `ty`,
/// which the engine then converts like a string written to it. `to` is its
/// engine type.
pub(crate) fn read_as(
    from: &ArrayRef,
    to: &DataType,
    ty: SfType,
    storing: &Storing,
) -> SfResult<ArrayRef> {
    // The column reads the text's offset.
    let zoned = crate::timestamp_tz::is_timestamp_tz(to).then_some("TIMESTAMP_TZ");
    let uuid = (ty == SfType::Uuid).then_some("UUID");
    let Some(target) = zoned.or(uuid).or_else(|| rewrite::target(to)) else {
        return Err(SfError::not_supported(format!(
            "writing a VARIANT to a {ty} column without a cast"
        )));
    };
    functions::read_as(from, target, ty, storing)
}
