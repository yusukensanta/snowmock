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
//! The engine builds strings of up to 2 GB, so [`OperatorPlanner`] and
//! [`Planner`] plan each such call as a function that adds up each row's lengths
//! before it builds the result. A row with a NULL argument gives NULL and doesn't
//! fail, also when the strings of a chain before the NULL are too long together
//! (recorded 2026-12-26).
//!
//! `CONCAT` runs the registered function (the engine's, made to return NULL
//! for a NULL argument by [`crate::strict_nulls`]) after the check. `||` has
//! no engine function to wrap: it is planned as [`ConcatOperator`], which
//! joins strings the way the engine's operator does (NULL if one is
//! NULL). A number, a boolean, a date or a time is cast to a string first, so that
//! it doesn't divide a chain (#398). Binary values, arrays and other types keep the
//! engine's behaviour.
//!
//! A chain `a || b || c` is planned as a call in a call. To give one a type the
//! engine writes out its arguments, at each level again, and the planners and the
//! passes over a plan ask at each level too: their time grew with the third power
//! of the chain's length (#342). So the planners don't ask for the type of a
//! chain ([`is_chain`]), and [`joined`] makes one call with all its strings, once
//! the engine has found what a `GROUP BY` has in the select list: that can be the
//! beginning of a chain (`GROUP BY a || '-'` and `a || '-' || MAX(b)`).
//!
//! `REPLACE` has the same limit, and its error quotes no text (recorded, #384).

use crate::typing::TypeOf as _;
use std::fmt::Write as _;
use std::sync::Arc;

use arrow::array::{ArrayRef, AsArray, GenericStringArray, OffsetSizeTrait};
use arrow::compute::kernels::concat_elements::concat_elements_utf8_many;
use arrow::datatypes::DataType;
use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::common::{DFSchema, ScalarValue, internal_err, plan_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::expr::ScalarFunction;
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawBinaryExpr, RawScalarExpr};
use datafusion::logical_expr::{
    Cast, ColumnarValue, Expr, LogicalPlan, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl,
    Signature, Volatility,
};
use datafusion::prelude::lit;
use datafusion::sql::sqlparser::ast::BinaryOperator;
use snowmock_core::SfError;

use crate::args::{Texts, text_type};
use crate::int_args::{MAX_STRING, lengths, sf};
use crate::ltz::map_named;
use crate::null_args;

/// The engine name of `||` between two strings.
const OPERATOR: &str = "snowmock_concat";

const REPLACE: &str = "replace";

/// How many characters of the result the error quotes.
const QUOTED: usize = 200;

/// Plans `||` with the length check. It comes before the engine's planner of
/// arrays, which asks for the types of both sides of a `||`.
#[derive(Debug)]
pub(crate) struct OperatorPlanner {
    operator: Arc<ScalarUDF>,
}

impl OperatorPlanner {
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

/// `side` of a `||` as a string: a number, a boolean, a date or a time is read as
/// `::VARCHAR` writes it. `Err` with `side` for a type that `||` leaves to the engine.
fn read(side: Expr, schema: &DFSchema) -> std::result::Result<Expr, Expr> {
    // A chain gives a string. Asking for its type takes time for all of it.
    if is_chain(&side) {
        return Ok(side);
    }
    match side.type_of(schema) {
        Ok(ty) if is_text(&ty) => Ok(side),
        Ok(ty) if text_type(&ty).is_some() || matches!(ty, DataType::Timestamp(..)) => {
            Ok(Expr::Cast(Cast::new(Box::new(side), DataType::Utf8)))
        }
        _ => Err(side),
    }
}

impl ExprPlanner for OperatorPlanner {
    fn plan_binary_op(
        &self,
        expr: RawBinaryExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawBinaryExpr>> {
        if expr.op != BinaryOperator::StringConcat {
            return Ok(PlannerResult::Original(expr));
        }
        let RawBinaryExpr { op, left, right } = expr;
        let (left, right) = match (read(left, schema), read(right, schema)) {
            (Ok(left), Ok(right)) => (left, right),
            (left, right) => {
                let (Ok(left) | Err(left), Ok(right) | Err(right)) = (left, right);
                return Ok(PlannerResult::Original(RawBinaryExpr { op, left, right }));
            }
        };
        Ok(PlannerResult::Planned(Expr::ScalarFunction(
            ScalarFunction::new_udf(self.operator.clone(), vec![left, right]),
        )))
    }
}

/// Plans `CONCAT` and `REPLACE` with the length check. It comes after the planner of
/// [`crate::strict_nulls`].
#[derive(Debug)]
pub(crate) struct Planner;

impl ExprPlanner for Planner {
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
        let mut expr = expr;
        // Without a replacement, `REPLACE` removes what it finds.
        if expr.func.name() == REPLACE && expr.args.len() == 2 {
            expr.args.push(lit(""));
        }
        let udf = ScalarUDF::from(Checked::new(expr.func));
        Ok(PlannerResult::Planned(Expr::ScalarFunction(
            ScalarFunction::new_udf(Arc::new(udf), expr.args),
        )))
    }
}

/// Whether `expr` is a planned `||`, which gives a string.
pub(crate) fn is_chain(expr: &Expr) -> bool {
    matches!(expr, Expr::ScalarFunction(f) if f.func.name() == OPERATOR)
}

/// The strings of a chain whose last call has `args`, in order: `a`, `b` and `c`
/// for `(a || b) || c`.
fn strings(mut args: &[Expr]) -> Vec<&Expr> {
    let mut all = Vec::new();
    while let [first, rest @ ..] = args {
        all.extend(rest.iter().rev());
        match first {
            Expr::ScalarFunction(f) if f.func.name() == OPERATOR => args = &f.args,
            _ => {
                all.push(first);
                break;
            }
        }
    }
    all.reverse();
    all
}

/// `plan` with each chain of `||` as one call. The result is the same: `||` is
/// associative, and NULL if one of the strings is. So is the name of the call, by
/// which the nodes above know it. The name of a window function has its keys as
/// they print, so that one is kept with an alias.
pub(crate) fn joined(plan: LogicalPlan) -> Result<LogicalPlan> {
    plan.transform_up_with_subqueries(|node| {
        map_named(node, |e| e.transform_down(|e| Ok(one_call(e))))
    })
    .map(|t| t.data)
}

/// `expr`, if it is a chain, as one call.
fn one_call(expr: Expr) -> Transformed<Expr> {
    match expr {
        Expr::ScalarFunction(f)
            if f.func.name() == OPERATOR && f.args.first().is_some_and(is_chain) =>
        {
            let all = strings(&f.args).into_iter().cloned().collect();
            Transformed::yes(Expr::ScalarFunction(ScalarFunction::new_udf(f.func, all)))
        }
        other => Transformed::no(other),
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
    let is_other = pattern.type_of(schema).is_ok_and(|ty| !is_text(&ty));
    if is_other {
        return Ok(PlannerResult::Planned(pattern));
    }
    let replace = null_args::wrap(datafusion::functions::string::replace());
    let replace = ScalarUDF::from(Checked::new(Arc::new(replace)));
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

/// Fails if a row of `strings` joined would be longer than the longest string.
/// A row with a NULL is NULL and doesn't fail.
fn check_length(strings: &[ArrayRef], rows: usize) -> Result<()> {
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
            return Err(too_long(row, strings));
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
    signature: Signature,
}

impl Checked {
    fn new(inner: Arc<ScalarUDF>) -> Self {
        let signature = if inner.name() == REPLACE {
            Signature::user_defined(Volatility::Immutable)
        } else {
            inner.signature().clone()
        };
        Self { inner, signature }
    }
}

impl ScalarUDFImpl for Checked {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn coerce_types(&self, arg_types: &[DataType]) -> Result<Vec<DataType>> {
        if self.inner.name() != REPLACE {
            return self.inner.coerce_types(arg_types);
        }
        // `REPLACE` takes numbers, booleans, dates and times as `::VARCHAR`
        // writes them.
        let texts = arg_types
            .iter()
            .all(|ty| crate::args::text_type(ty).is_some());
        if arg_types.len() != 3 || !texts {
            return plan_err!("REPLACE of {arg_types:?}");
        }
        Ok(vec![DataType::Utf8; 3])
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
        if self.name() == REPLACE {
            check_replaced(&args.args, args.number_rows)?;
        } else {
            let strings = args
                .args
                .iter()
                .map(|a| a.to_array(args.number_rows))
                .collect::<Result<Vec<_>>>()?;
            check_length(&strings, args.number_rows)?;
        }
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
    let strings: Vec<_> = strings.iter().map(AsArray::as_string::<O>).collect();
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

    /// The name of a call in a call, `snowmock_concat(snowmock_concat(a,b),c)`,
    /// for one call with all strings too, so that [`joined`] keeps names. It is
    /// written in one pass, where the default writes the name of each call into
    /// the next one's.
    fn schema_name(&self, args: &[Expr]) -> Result<String> {
        let strings = strings(args);
        let mut name = format!("{OPERATOR}(").repeat(strings.len().saturating_sub(1));
        for (i, string) in strings.iter().enumerate() {
            if i == 0 {
                write!(name, "{}", string.schema_name())?;
            } else {
                write!(name, ",{})", string.schema_name())?;
            }
        }
        Ok(name)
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
        check_length(&strings, rows)?;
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

    fn rows(sql: &str) -> Vec<Vec<Value>> {
        let engine = crate::Engine::new(snowmock_storage::PartitionStore::in_memory());
        let sql = sql.replace(
            "FROM t",
            "FROM (SELECT 'a' AS a, 'b' AS b UNION ALL SELECT 'a', 'c' UNION ALL SELECT 'd', NULL) AS t",
        );
        let result = engine.query(&sql, vec![], T0);
        result.unwrap_or_else(|e| panic!("{sql}: {e:?}")).rows
    }

    #[test]
    fn a_group_by_has_the_beginning_of_a_chain() {
        // The engine finds a key in the select list by its form, so a chain
        // must have its beginning as a part when it does.
        for sql in [
            "SELECT a || '-' || max(b) AS k FROM t GROUP BY a || '-' ORDER BY k",
            "SELECT (a || '-') || max(b) AS k FROM t GROUP BY (a || '-') ORDER BY k",
            "SELECT a || '-' || max(b) AS k FROM t GROUP BY a || '-' ORDER BY a || '-' || max(b)",
            "SELECT k || max(b) AS j FROM (SELECT a || '-' AS k, b FROM t) AS s GROUP BY k ORDER BY j",
        ] {
            assert_eq!(rows(sql), [[text("a-c")], [Value::Null]], "{sql}");
        }
        assert_eq!(
            rows("SELECT a || '-' FROM t GROUP BY a || '-' HAVING a || '-' || max(b) = 'a-c'"),
            [[text("a-")]]
        );
        assert_eq!(
            rows(
                "SELECT a || '-' || row_number() OVER (ORDER BY a || '-') AS k FROM t
                 GROUP BY a || '-' ORDER BY k"
            ),
            [[text("a-1")], [text("d-2")]]
        );
        // The engine names a window function by its keys as they print.
        assert_eq!(
            rows(
                "SELECT max(b) OVER (PARTITION BY a || '-' || a ORDER BY a || '-' || b) AS k
                 FROM t ORDER BY k NULLS LAST"
            ),
            [[text("b")], [text("c")], [Value::Null]]
        );
    }

    #[test]
    fn a_subtotal_has_no_key_in_a_chain() {
        // A subtotal's row has NULL for the key `a || '-'`, so for a chain that
        // begins with it, though it has a value for `a`.
        assert_eq!(
            rows(
                "SELECT a, a || '-', a || '-' || 'k' FROM t
                 GROUP BY ROLLUP (a, a || '-') ORDER BY 1 NULLS LAST, 2 NULLS LAST"
            ),
            [
                [text("a"), text("a-"), text("a-k")],
                [text("a"), Value::Null, Value::Null],
                [text("d"), text("d-"), text("d-k")],
                [text("d"), Value::Null, Value::Null],
                [Value::Null, Value::Null, Value::Null],
            ]
        );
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

    #[test]
    fn a_chain_too_long_before_a_null_is_null() {
        // Recorded on Snowflake 2026-12-26: NULL for both, `100078` without one.
        let n = MAX_STRING;
        for chain in ["'b' || NULL", "NULL || 'b'"] {
            let chain = format!("repeat('a', {n}) || {chain}");
            assert_eq!(query(&chain).unwrap(), Value::Null, "{chain}");
        }
        let e = query(&format!("repeat('a', {n}) || 'b' || 'c'")).unwrap_err();
        assert_eq!(e.code, "100078");
    }

    #[test]
    fn other_types_are_joined_as_their_text() {
        // Recorded on Snowflake 2026-12-27.
        for (expr, expected) in [
            ("7::number(38,0) || 1.5::number(5,2)", "71.50"),
            ("1 || 2", "12"),
            ("'x' || 1.50", "x1.5"),
            ("'x' || true || '2020-01-02'::date", "xtrue2020-01-02"),
            ("'2020-01-02'::date || 7", "2020-01-027"),
            (
                "'x' || '2020-01-02 03:04:05.678'::timestamp_ntz(3)",
                "x2020-01-02 03:04:05.678",
            ),
        ] {
            assert_eq!(query(expr).unwrap(), text(expected), "{expr}");
        }
        assert_eq!(query("7 || NULL").unwrap(), Value::Null);
        let n = MAX_STRING;
        let e = query(&format!("length(repeat('a', {n}) || 1::number(38,0))")).unwrap_err();
        assert_eq!((e.code.as_str(), e.sqlstate.as_str()), ("100078", "22000"));
    }
}
