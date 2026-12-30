//! A number where an engine function reads a text (#1271).
//!
//! Snowflake casts it to `VARCHAR` (recorded 2026-12-29,
//! `crates/service/tests/it/text_numbers_recorded.txt`). Some of the engine's
//! functions take strings alone, so their coercion is given a text for a
//! number; [`crate::as_text`] then writes the cast as `::VARCHAR` does. Any
//! other call is coerced as before.

use std::sync::Arc;

use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::ScalarValue;
use datafusion::error::Result;
use datafusion::logical_expr::simplify::{ExprSimplifyResult, SimplifyContext};
use datafusion::logical_expr::sort_properties::{ExprProperties, SortProperties};
use datafusion::logical_expr::type_coercion::functions::fields_with_udf;
use datafusion::logical_expr::{
    ColumnarValue, Documentation, Expr, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF,
    ScalarUDFImpl, Signature, Volatility,
};
use datafusion::prelude::SessionContext;

/// The functions, and the positions at which they read a text. `SUBSTR` has
/// this in [`crate::byte_funcs`].
const FUNCTIONS: &[(&str, &[usize])] = &[
    ("upper", &[0]),
    ("lower", &[0]),
    ("btrim", &[0, 1]),
    ("ltrim", &[0, 1]),
    ("rtrim", &[0, 1]),
    ("split_part", &[0, 1]),
    ("octet_length", &[0]),
    ("bit_length", &[0]),
];

/// Wraps each of [`FUNCTIONS`] as it is registered in `ctx`.
pub(crate) fn register(ctx: &SessionContext) {
    let functions = ctx.state().scalar_functions().clone();
    for (name, texts) in FUNCTIONS {
        if let Some(inner) = functions.get(*name) {
            ctx.register_udf(ScalarUDF::new_from_impl(NumberTexts {
                inner: inner.clone(),
                texts,
                aliases: inner.aliases().to_vec(),
                signature: Signature::user_defined(Volatility::Immutable),
            }));
        }
    }
}

/// `types` as `inner` takes them, with a text for each number at `texts`.
pub(crate) fn coerced(
    inner: &ScalarUDF,
    texts: &[usize],
    types: &[DataType],
) -> Result<Vec<DataType>> {
    let fields: Vec<FieldRef> = types
        .iter()
        .enumerate()
        .map(|(at, ty)| {
            let read = if ty.is_numeric() && texts.contains(&at) {
                DataType::Utf8
            } else {
                ty.clone()
            };
            Arc::new(Field::new("", read, true))
        })
        .collect();
    Ok(fields_with_udf(&fields, inner)?
        .iter()
        .map(|f| f.data_type().clone())
        .collect())
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct NumberTexts {
    inner: Arc<ScalarUDF>,
    texts: &'static [usize],
    aliases: Vec<String>,
    signature: Signature,
}

impl ScalarUDFImpl for NumberTexts {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn aliases(&self) -> &[String] {
        &self.aliases
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn coerce_types(&self, types: &[DataType]) -> Result<Vec<DataType>> {
        coerced(&self.inner, self.texts, types)
    }

    fn return_type(&self, types: &[DataType]) -> Result<DataType> {
        self.inner.return_type(types)
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        self.inner.return_field_from_args(args)
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        self.inner.invoke_with_args(args)
    }

    fn is_strict(&self) -> bool {
        self.inner.is_strict()
    }

    fn should_evaluate_const(&self, args: &[&ScalarValue]) -> bool {
        self.inner.should_evaluate_const(args)
    }

    fn simplify(&self, args: Vec<Expr>, info: &SimplifyContext) -> Result<ExprSimplifyResult> {
        self.inner.simplify(args, info)
    }

    fn short_circuits(&self) -> bool {
        self.inner.short_circuits()
    }

    fn conditional_arguments<'a>(
        &self,
        args: &'a [Expr],
    ) -> Option<(Vec<&'a Expr>, Vec<&'a Expr>)> {
        self.inner.conditional_arguments(args)
    }

    fn output_ordering(&self, inputs: &[ExprProperties]) -> Result<SortProperties> {
        self.inner.output_ordering(inputs)
    }

    fn preserves_lex_ordering(&self, inputs: &[ExprProperties]) -> Result<bool> {
        self.inner.preserves_lex_ordering(inputs)
    }

    fn documentation(&self) -> Option<&Documentation> {
        self.inner.documentation()
    }
}
