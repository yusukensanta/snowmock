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

mod construct;
mod flatten;
mod functions;
pub mod json;
mod lateral;
mod path;
mod rewrite;

use std::sync::Arc;

use arrow::array::{Array, ArrayRef, AsArray, StringArray, StructArray};
use arrow::datatypes::{DataType, Field, Fields};
use snowmock_core::{SfError, SfResult, SfType};

pub(crate) use rewrite::rewrite;

use json::Json;

/// Registers the functions in an engine session. After the wrappers that
/// derive a result's nullability from the arguments: `PARSE_JSON('')` is NULL
/// though its argument is not.
pub(crate) fn register(ctx: &mut datafusion::prelude::SessionContext) -> SfResult<()> {
    use datafusion::execution::FunctionRegistry as _;
    let scalars = functions::functions()
        .into_iter()
        .chain(path::functions())
        .chain(construct::functions())
        .chain([flatten::function()]);
    ctx.register_udaf(std::sync::Arc::new(construct::array_agg()))
        .map_err(|e| SfError::internal(format!("register aggregate: {e}")))?;
    for f in scalars {
        datafusion::prelude::SessionContext::register_udf(ctx, f);
    }
    ctx.register_expr_planner(std::sync::Arc::new(rewrite::Planner))
        .map_err(|e| SfError::internal(format!("register planner: {e}")))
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

/// The text a driver receives for row `i` of a semi-structured column.
pub(crate) fn display_at(column: &ArrayRef, i: usize) -> SfResult<Option<String>> {
    text_at(column.as_struct(), i)
        .map(|text| json::read(text).map(|v| v.pretty()))
        .transpose()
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

/// `from` as a column of `kind`, the way an `INSERT` or `UPDATE` writes a
/// value to a column declared with that type: what `TO_VARIANT`, `TO_OBJECT`
/// or `TO_ARRAY` gives.
///
/// A column takes less than the cast of the same name does. An `OBJECT` or
/// `ARRAY` column takes a value of its own type or a `VARIANT` that holds one.
/// `TO_ARRAY` would wrap anything else in an array and `TO_OBJECT` would fail;
/// what an `INSERT` does with it is not known, so it is refused.
pub(crate) fn store(kind: Kind, from: &ArrayRef) -> SfResult<ArrayRef> {
    let refused = || {
        SfError::not_supported(format!(
            "writing a value that is not an {0} to an {0} column without a cast",
            kind.sf_type()
        ))
    };
    if kind != Kind::Variant {
        match Kind::of(from.data_type()) {
            Some(own) if own == kind => {}
            Some(Kind::Variant) => {
                let fits = functions::values(from)?.iter().all(|v| match v {
                    None | Some(Json::Null) => true,
                    Some(Json::Array(_)) => kind == Kind::Array,
                    Some(Json::Object(_)) => kind == Kind::Object,
                    Some(_) => false,
                });
                if !fits {
                    return Err(refused());
                }
            }
            // A bare NULL has no type; any other type is refused whatever
            // its rows hold.
            None if *from.data_type() == arrow::datatypes::DataType::Null => {}
            _ => return Err(refused()),
        }
    }
    functions::convert(kind, from)
}
