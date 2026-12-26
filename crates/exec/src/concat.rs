//! `||` and `CONCAT` fail when their result is longer than Snowflake's
//! longest string.
//!
//! Snowflake fails a concatenation of more than 134217728 characters with
//! `100078` (`22000`), and the message names the function even for `||`
//! (recorded on Snowflake, #202):
//!
//! ```text
//! String 'aaaa…' is too long and would be truncated in 'CONCAT'
//! ```
//!
//! The quoted text is the first 200 characters of the result, then `...`.
//! The engine builds strings of up to 2 GB, so [`Planner`] plans each such
//! call as a function that adds up each row's lengths before it builds the
//! result. A row with a NULL argument gives NULL and doesn't fail.
//!
//! `CONCAT` runs the registered function (the engine's, made to return NULL
//! for a NULL argument by [`crate::strict_nulls`]) after the check. `||` has
//! no engine function to wrap: it is planned as [`ConcatOperator`], which
//! joins two strings the way the engine's operator does (NULL if either is
//! NULL) and only when both are strings or NULL, so other operand types keep
//! the engine's behaviour.
//!
//! `REPLACE` has the same limit, and its error quotes no text (recorded, #384).

use std::sync::Arc;

use arrow::array::{ArrayRef, AsArray, GenericStringArray, OffsetSizeTrait};
use arrow::compute::kernels::concat_elements::concat_elements_utf8;
use arrow::datatypes::DataType;
use datafusion::common::{DFSchema, ScalarValue, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::expr::ScalarFunction;
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawBinaryExpr, RawScalarExpr};
use datafusion::logical_expr::{
    ColumnarValue, Expr, ExprSchemable, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    Volatility,
};
use datafusion::prelude::lit;
use datafusion::sql::sqlparser::ast::BinaryOperator;
use snowmock_core::SfError;

use crate::args::Texts;
use crate::int_args::{MAX_STRING, lengths, sf};
use crate::null_args;

/// The engine name of `||` between two strings.
const OPERATOR: &str = "snowmock_concat";

const REPLACE: &str = "replace";

/// How many characters of the result the error quotes.
const QUOTED: usize = 200;

/// Plans `||`, `CONCAT` and `REPLACE` with the length check.
#[derive(Debug)]
pub(crate) struct Planner {
    operator: Arc<ScalarUDF>,
}

impl Planner {
    pub(crate) fn new() -> Self {
        Self {
            operator: Arc::new(ScalarUDF::from(ConcatOperator::new())),
        }
    }
}

/// Whether `ty` is a type of string `||` joins here.
fn is_text(ty: &DataType) -> bool {
    matches!(
        ty,
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View | DataType::Null
    )
}

impl ExprPlanner for Planner {
    fn plan_binary_op(
        &self,
        expr: RawBinaryExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawBinaryExpr>> {
        let text = |e: &Expr| e.get_type(schema).is_ok_and(|ty| is_text(&ty));
        if expr.op != BinaryOperator::StringConcat || !text(&expr.left) || !text(&expr.right) {
            return Ok(PlannerResult::Original(expr));
        }
        Ok(PlannerResult::Planned(Expr::ScalarFunction(
            ScalarFunction::new_udf(self.operator.clone(), vec![expr.left, expr.right]),
        )))
    }

    fn plan_scalar(
        &self,
        expr: RawScalarExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawScalarExpr>> {
        if expr.func.name() == snowmock_sql::LIKE_PATTERN {
            return like_pattern(expr, schema);
        }
        if !matches!(expr.func.name(), "concat" | REPLACE) {
            return Ok(PlannerResult::Original(expr));
        }
        let udf = ScalarUDF::from(Checked { inner: expr.func });
        Ok(PlannerResult::Planned(Expr::ScalarFunction(
            ScalarFunction::new_udf(Arc::new(udf), expr.args),
        )))
    }
}

/// Plans [`snowmock_sql::LIKE_PATTERN`]. Of another type than a string the pattern stays:
/// it has no backslashes, and `LIKE` refuses it or not.
fn like_pattern(
    mut expr: RawScalarExpr,
    schema: &DFSchema,
) -> Result<PlannerResult<RawScalarExpr>> {
    let (Some(pattern), true) = (expr.args.pop(), expr.args.is_empty()) else {
        return internal_err!("{} takes one argument", snowmock_sql::LIKE_PATTERN);
    };
    let is_other = pattern.get_type(schema).is_ok_and(|ty| !is_text(&ty));
    if is_other {
        return Ok(PlannerResult::Planned(pattern));
    }
    let replace = null_args::wrap(datafusion::functions::string::replace());
    let replace = ScalarUDF::from(Checked {
        inner: Arc::new(replace),
    });
    let args = vec![pattern, lit(r"\"), lit(r"\\")];
    Ok(PlannerResult::Planned(replace.call(args)))
}

/// The pattern of a `LIKE` as the statement has it, without the `REPLACE` of
/// [`like_pattern`] and the length that [`crate::text_lengths`] gives that.
pub(crate) fn written_pattern(pattern: &Expr) -> &Expr {
    let text = |e: &Expr, text: &str| crate::arith::string_literal(e) == Some(text);
    match pattern {
        Expr::ScalarFunction(call) if call.func.name() == "snowmock_width" => {
            call.args.first().map_or(pattern, written_pattern)
        }
        Expr::ScalarFunction(call) if call.func.name() == REPLACE => match call.args.as_slice() {
            [pattern, from, to] if text(from, r"\") && text(to, r"\\") => pattern,
            _ => pattern,
        },
        _ => pattern,
    }
}

/// Stands for the pattern of a `LIKE` until [`Planner`] has planned it.
#[derive(Debug, PartialEq, Eq, Hash)]
pub(crate) struct LikePattern {
    signature: Signature,
}

pub(crate) fn like_pattern_function() -> ScalarUDF {
    ScalarUDF::from(LikePattern {
        signature: Signature::any(1, Volatility::Immutable),
    })
}

impl ScalarUDFImpl for LikePattern {
    fn name(&self) -> &'static str {
        snowmock_sql::LIKE_PATTERN
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        internal_err!("{} is gone once it is planned", self.name())
    }

    fn invoke_with_args(&self, _: ScalarFunctionArgs) -> Result<ColumnarValue> {
        internal_err!("{} is gone once it is planned", self.name())
    }
}

/// The error for a result of more than the longest string, quoting the
/// start of the row's strings.
fn too_long(row: usize, strings: &[ArrayRef]) -> DataFusionError {
    let mut quoted = String::new();
    'row: for array in strings {
        let text = arrow::compute::cast(array, &DataType::Utf8)
            .ok()
            .map(|a| a.as_string::<i32>().value(row).to_string())
            .unwrap_or_default();
        for c in text.chars() {
            if quoted.chars().count() == QUOTED {
                break 'row;
            }
            quoted.push(c);
        }
    }
    DataFusionError::External(Box::new(SfError::new(
        "100078",
        "22000",
        format!("String '{quoted}...' is too long and would be truncated in 'CONCAT'"),
    )))
}

/// Fails if a row of `args` joined would be longer than the longest string.
/// A row with a NULL argument is NULL and doesn't fail.
fn check_length(args: &[ColumnarValue], rows: usize) -> Result<()> {
    let strings = args
        .iter()
        .map(|a| a.to_array(rows))
        .collect::<Result<Vec<_>>>()?;
    let lens = strings
        .iter()
        .map(lengths)
        .collect::<Option<Vec<_>>>()
        .unwrap_or_default();
    if lens.len() != strings.len() {
        return Ok(());
    }
    for row in 0..rows {
        let total = lens
            .iter()
            .map(|l| l.get(row).copied().flatten())
            .sum::<Option<usize>>();
        if total.is_some_and(|t| t > MAX_STRING as usize) {
            return Err(too_long(row, &strings));
        }
    }
    Ok(())
}

/// Fails if `REPLACE(text, from, to)` would be longer than the longest string on a row.
fn check_replaced(args: &[ColumnarValue], rows: usize) -> Result<()> {
    let [text, from, to] = args else {
        return Ok(());
    };
    let (text, from, to) = (Texts::new(text)?, Texts::new(from)?, Texts::new(to)?);
    let longest = MAX_STRING as usize;
    for row in 0..rows {
        let (Some(text), Some(from), Some(to)) = (text.get(row), from.get(row), to.get(row)) else {
            continue;
        };
        // The engine replaces nothing then.
        if from.is_empty() {
            continue;
        }
        // The bytes tell that most results are short.
        let most = text.len() / from.len() + 1;
        if most.saturating_mul(to.len()).saturating_add(text.len()) <= longest {
            continue;
        }
        let chars = |text: &str| text.chars().count();
        let found = text.matches(from).count();
        let kept = chars(text) - found * chars(from);
        if found.saturating_mul(chars(to)).saturating_add(kept) > longest {
            let message = "String '(REPLACE result)' is too long and would be truncated";
            return Err(sf(SfError::new("100078", "22000", message)));
        }
    }
    Ok(())
}

/// The engine's `concat` or `replace`, after the length check.
#[derive(Debug, PartialEq, Eq, Hash)]
struct Checked {
    inner: Arc<ScalarUDF>,
}

impl ScalarUDFImpl for Checked {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn signature(&self) -> &Signature {
        self.inner.signature()
    }

    fn coerce_types(&self, arg_types: &[DataType]) -> Result<Vec<DataType>> {
        self.inner.coerce_types(arg_types)
    }

    fn return_type(&self, arg_types: &[DataType]) -> Result<DataType> {
        self.inner.return_type(arg_types)
    }

    fn return_field_from_args(
        &self,
        args: datafusion::logical_expr::ReturnFieldArgs,
    ) -> Result<arrow::datatypes::FieldRef> {
        self.inner.return_field_from_args(args)
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let check = if self.name() == REPLACE {
            check_replaced
        } else {
            check_length
        };
        check(&args.args, args.number_rows)?;
        self.inner.invoke_with_args(args)
    }
}

/// `snowmock_concat(l, r)`: `l || r` for two strings, NULL if either is.
#[derive(Debug, PartialEq, Eq, Hash)]
struct ConcatOperator {
    signature: Signature,
}

impl ConcatOperator {
    fn new() -> Self {
        Self {
            signature: Signature::any(2, Volatility::Immutable),
        }
    }
}

/// `l || r` over two arrays of the same string type.
fn join<O: OffsetSizeTrait>(l: &ArrayRef, r: &ArrayRef) -> Result<ArrayRef> {
    let (l, r) = (l.as_string::<O>(), r.as_string::<O>());
    let out: GenericStringArray<O> = concat_elements_utf8(l, r)?;
    Ok(Arc::new(out))
}

impl ScalarUDFImpl for ConcatOperator {
    fn name(&self) -> &str {
        OPERATOR
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, arg_types: &[DataType]) -> Result<DataType> {
        Ok(if arg_types.contains(&DataType::LargeUtf8) {
            DataType::LargeUtf8
        } else {
            DataType::Utf8
        })
    }

    /// NULL when either operand may be, so that a column built from
    /// `||` over `NOT NULL` ones is `NOT NULL` (#165).
    fn return_field_from_args(
        &self,
        args: datafusion::logical_expr::ReturnFieldArgs,
    ) -> Result<arrow::datatypes::FieldRef> {
        let types: Vec<DataType> = args
            .arg_fields
            .iter()
            .map(|f| f.data_type().clone())
            .collect();
        let nullable = args.arg_fields.iter().any(|f| f.is_nullable());
        Ok(Arc::new(arrow::datatypes::Field::new(
            self.name(),
            self.return_type(&types)?,
            nullable,
        )))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        check_length(&args.args, args.number_rows)?;
        let [l, r] = args.args.as_slice() else {
            return internal_err!("snowmock_concat takes two arguments");
        };
        let is_scalar = matches!((l, r), (ColumnarValue::Scalar(_), ColumnarValue::Scalar(_)));
        let ty = self.return_type(&[l.data_type(), r.data_type()])?;
        let rows = args.number_rows;
        let cast = |v: &ColumnarValue| -> Result<ArrayRef> {
            Ok(arrow::compute::cast(&v.to_array(rows)?, &ty)?)
        };
        let (l, r) = (cast(l)?, cast(r)?);
        let out = if ty == DataType::LargeUtf8 {
            join::<i64>(&l, &r)?
        } else {
            join::<i32>(&l, &r)?
        };
        Ok(if is_scalar {
            ColumnarValue::Scalar(ScalarValue::try_from_array(&out, 0)?)
        } else {
            ColumnarValue::Array(out)
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use snowmock_core::{SfError, Value};

    use super::*;

    /// Any fixed statement start time; these tests do not read the clock.
    const T0: snowmock_core::Timestamp =
        snowmock_core::Timestamp::from_micros(1_709_296_496_789_012);

    fn query(sql: &str) -> Result<Value, SfError> {
        let engine = crate::Engine::new(snowmock_storage::PartitionStore::in_memory());
        engine
            .query(&format!(r#"SELECT {sql} AS "X""#), vec![], T0)
            .map(|r| r.rows[0][0].clone())
    }

    fn text(s: &str) -> Value {
        Value::Text(s.into())
    }

    #[test]
    fn joins_strings_as_before() {
        for (expr, want) in [
            ("'a' || 'b'", text("ab")),
            ("'a' || NULL", Value::Null),
            ("NULL || 'b'", Value::Null),
            ("NULL || NULL", Value::Null),
            ("'a' || 'b' || 'c'", text("abc")),
            ("1 || 'a'", text("1a")),
            ("concat('a', 'b', 'c')", text("abc")),
            ("'é' || '😀'", text("é😀")),
        ] {
            assert_eq!(query(expr).unwrap(), want, "{expr}");
        }
    }

    #[test]
    fn the_longest_string_is_allowed() {
        // Recorded on Snowflake (#202): 134217728 characters is the longest
        // string, one more fails.
        let n = MAX_STRING - 1;
        for expr in [
            format!("length(repeat('a', {n}) || 'b')"),
            format!("length(concat(repeat('a', {n}), 'b'))"),
            format!("length(concat('b', repeat('a', {n})))"),
        ] {
            assert_eq!(
                query(&expr).unwrap(),
                Value::Number {
                    unscaled: i128::from(MAX_STRING),
                    scale: 0
                },
                "{expr}"
            );
        }
    }

    #[test]
    fn a_longer_string_fails_with_its_start_quoted() {
        // Recorded on Snowflake (#202): the message quotes the first 200
        // characters of the result, and names `CONCAT` for `||` too.
        let n = MAX_STRING;
        for (expr, start) in [
            (format!("length(repeat('a', {n}) || 'b')"), "a".repeat(200)),
            (
                format!("length(concat(repeat('a', {n}), 'b'))"),
                "a".repeat(200),
            ),
            (
                format!("length(concat('b', repeat('a', {n})))"),
                format!("b{}", "a".repeat(199)),
            ),
        ] {
            let e = query(&expr).unwrap_err();
            assert_eq!((e.code.as_str(), e.sqlstate.as_str()), ("100078", "22000"));
            assert_eq!(
                e.message,
                format!("String '{start}...' is too long and would be truncated in 'CONCAT'"),
                "{expr}"
            );
        }
    }

    #[test]
    fn replace_has_the_same_limit() {
        // Recorded for `REPLACE` and `REGEXP_REPLACE` (#384): two characters more fail.
        let n = MAX_STRING / 2;
        let part = "repeat('a', 1024)";
        for (expr, length) in [
            (
                format!("replace(repeat('a', {n}), {part}, repeat('é', 2048))"),
                MAX_STRING,
            ),
            (
                format!("replace(repeat('a', 1000000), '', {part})"),
                1_000_000,
            ),
        ] {
            let length = Value::Number {
                unscaled: length.into(),
                scale: 0,
            };
            assert_eq!(query(&format!("length({expr})")).unwrap(), length, "{expr}");
        }
        assert_eq!(query("replace('abc', 'b', '')").unwrap(), text("ac"));
        assert_eq!(query("replace('abc', 'b', NULL)").unwrap(), Value::Null);
        for expr in [
            format!("replace(repeat('a', {n}) || 'b', {part}, repeat('x', 2048))"),
            "replace(repeat('a', 1000000), 'a', repeat('x', 500))".into(),
        ] {
            let e = query(&format!("length({expr})")).unwrap_err();
            assert_eq!((e.code.as_str(), e.sqlstate.as_str()), ("100078", "22000"));
            assert_eq!(
                e.message,
                "String '(REPLACE result)' is too long and would be truncated"
            );
        }
    }

    #[test]
    fn a_null_result_doesnt_fail() {
        let n = MAX_STRING;
        assert_eq!(
            query(&format!("repeat('a', {n}) || NULL")).unwrap(),
            Value::Null
        );
        assert_eq!(
            query(&format!("NULL || repeat('a', {n})")).unwrap(),
            Value::Null
        );
    }
}
