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
//! joins strings the way the engine's operator does (NULL if one is
//! NULL) and only when they are strings or NULL, so other operand types keep
//! the engine's behaviour.
//!
//! A chain `a || b || c` is one call with all its strings and not a call in a
//! call: the engine writes out the arguments of a call to name its type, at
//! each level again, so that planning a chain of nested ones took time with the
//! third power of its length (#342). The result is the same, since `||` is
//! associative and NULL if any string is.

use std::sync::Arc;

use arrow::array::{ArrayRef, AsArray, GenericStringArray, OffsetSizeTrait};
use arrow::compute::kernels::concat_elements::concat_elements_utf8_many;
use arrow::datatypes::DataType;
use datafusion::common::{DFSchema, ScalarValue, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::expr::ScalarFunction;
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawBinaryExpr, RawScalarExpr};
use datafusion::logical_expr::{
    ColumnarValue, Expr, ExprSchemable, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    Volatility,
};
use datafusion::sql::sqlparser::ast::BinaryOperator;
use snowmock_core::SfError;

use crate::int_args::{MAX_STRING, lengths};

/// The engine name of `||` between two strings.
const OPERATOR: &str = "snowmock_concat";

/// How many characters of the result the error quotes.
const QUOTED: usize = 200;

/// Plans `||` and `CONCAT` with the length check.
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
        if expr.op != BinaryOperator::StringConcat {
            return Ok(PlannerResult::Original(expr));
        }
        let text = |e: &Expr| e.get_type(schema).is_ok_and(|ty| is_text(&ty));
        let RawBinaryExpr { op, left, right } = expr;
        let mut args = match left {
            // It gives a string, so its type needn't be asked for.
            Expr::ScalarFunction(f) if f.func.name() == OPERATOR && text(&right) => f.args,
            left if text(&left) && text(&right) => vec![left],
            left => return Ok(PlannerResult::Original(RawBinaryExpr { op, left, right })),
        };
        args.push(right);
        Ok(PlannerResult::Planned(Expr::ScalarFunction(
            ScalarFunction::new_udf(self.operator.clone(), args),
        )))
    }

    fn plan_scalar(
        &self,
        expr: RawScalarExpr,
        _schema: &DFSchema,
    ) -> Result<PlannerResult<RawScalarExpr>> {
        if expr.func.name() != "concat" {
            return Ok(PlannerResult::Original(expr));
        }
        let udf = ScalarUDF::from(CheckedConcat { inner: expr.func });
        Ok(PlannerResult::Planned(Expr::ScalarFunction(
            ScalarFunction::new_udf(Arc::new(udf), expr.args),
        )))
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

/// The engine's `concat`, after the length check.
#[derive(Debug, PartialEq, Eq, Hash)]
struct CheckedConcat {
    inner: Arc<ScalarUDF>,
}

impl ScalarUDFImpl for CheckedConcat {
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
        check_length(&args.args, args.number_rows)?;
        self.inner.invoke_with_args(args)
    }
}

/// `snowmock_concat(a, b, …)`: `a || b || …` for strings, NULL if one is.
#[derive(Debug, PartialEq, Eq, Hash)]
struct ConcatOperator {
    signature: Signature,
}

impl ConcatOperator {
    fn new() -> Self {
        Self {
            signature: Signature::variadic_any(Volatility::Immutable),
        }
    }
}

/// `a || b || …` over arrays of the same string type.
fn join<O: OffsetSizeTrait>(strings: &[ArrayRef]) -> Result<ArrayRef> {
    let strings: Vec<_> = strings.iter().map(|a| a.as_string::<O>()).collect();
    let out: GenericStringArray<O> = concat_elements_utf8_many(&strings)?;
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

    /// NULL when one of the operands may be, so that a column built from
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
        if args.args.is_empty() {
            return internal_err!("snowmock_concat takes arguments");
        }
        let is_scalar = args
            .args
            .iter()
            .all(|a| matches!(a, ColumnarValue::Scalar(_)));
        let types: Vec<_> = args.args.iter().map(ColumnarValue::data_type).collect();
        let ty = self.return_type(&types)?;
        // One row is enough for constants.
        let rows = if is_scalar { 1 } else { args.number_rows };
        let strings = args
            .args
            .iter()
            .map(|v| Ok(arrow::compute::cast(&v.to_array(rows)?, &ty)?))
            .collect::<Result<Vec<_>>>()?;
        let out = if ty == DataType::LargeUtf8 {
            join::<i64>(&strings)?
        } else {
            join::<i32>(&strings)?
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
            ("'a' || ('b' || 'c') || 'd'", text("abcd")),
            ("'a' || 'b' || NULL || 'd'", Value::Null),
            ("NULL || 'b' || 'c'", Value::Null),
            ("1 || 'a' || 2 || 'b'", text("1a2b")),
            ("1 || 'a'", text("1a")),
            ("concat('a', 'b', 'c')", text("abc")),
            ("'é' || '😀'", text("é😀")),
        ] {
            assert_eq!(query(expr).unwrap(), want, "{expr}");
        }
    }

    #[test]
    fn a_long_chain_is_one_call() {
        // As nested calls this took minutes to plan (#342).
        let n = 200;
        let chain = vec!["coalesce('a'::varchar, '')"; n].join(" || '-' || ");
        let want = vec!["a"; n].join("-");
        assert_eq!(query(&chain).unwrap(), text(&want));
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
