//! `CONCAT`, `CONCAT_WS`, `GREATEST` and `LEAST` return NULL for a NULL
//! argument, and fail with `000938` for too few (#286), as `COALESCE` does.
//!
//! The engine's functions of these names skip NULL arguments, where Snowflake
//! returns NULL (recorded on Snowflake, #286). [`wrap_all`] replaces each with
//! a wrapper that runs it and then puts NULL in every row that has a NULL
//! argument. `CONCAT_WS` with one value is the exception: its separator is
//! never used, so the result is the value, even under a NULL separator. The
//! result is nullable only when an argument that can make it NULL is.
//!
//! The wrapper keeps the engine's name, which the rules for result types and
//! lengths look for ([`crate::text_lengths`], [`crate::branches`]). It doesn't
//! forward the engine's `simplify`, which drops NULL literals.

use std::sync::Arc;

use arrow::array::{Array, BooleanArray};
use arrow::buffer::NullBuffer;
use arrow::datatypes::{DataType, FieldRef};
use datafusion::common::{DFSchema, ScalarValue};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawScalarExpr};
use datafusion::logical_expr::{
    ColumnarValue, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
};
use datafusion::prelude::SessionContext;
use snowmock_core::SfError;

const CONCAT_WS: &str = "concat_ws";

/// Each function with the fewest arguments it takes.
const FUNCTIONS: [(&str, usize); 4] =
    [("concat", 1), (CONCAT_WS, 2), ("greatest", 1), ("least", 1)];

/// `COALESCE` takes two or more (recorded 2027-01-01, #1716). It isn't wrapped: a
/// NULL argument doesn't make its result NULL.
const COALESCE: (&str, usize) = ("coalesce", 2);

/// Replaces each of the functions in `ctx` with its NULL-returning wrapper.
pub(crate) fn wrap_all(ctx: &SessionContext) {
    let funcs = ctx.state().scalar_functions().clone();
    for (name, _) in FUNCTIONS {
        if let Some(inner) = funcs.get(name) {
            ctx.register_udf(ScalarUDF::new_from_impl(StrictNulls {
                inner: Arc::clone(inner),
            }));
        }
    }
}

/// Fails a call with too few arguments as Snowflake does.
#[derive(Debug)]
pub(crate) struct Planner;

impl ExprPlanner for Planner {
    fn plan_scalar(
        &self,
        expr: RawScalarExpr,
        _schema: &DFSchema,
    ) -> Result<PlannerResult<RawScalarExpr>> {
        let got = expr.args.len();
        if let Some((name, expected)) = FUNCTIONS
            .iter()
            .chain([&COALESCE])
            .find(|(name, min)| *name == expr.func.name() && got < *min)
        {
            return Err(DataFusionError::External(Box::new(SfError::new(
                "000938",
                "22023",
                format!(
                    "SQL compilation error: error line 0 at position 0\nnot enough arguments for function [{}], expected {expected}, got {got}",
                    name.to_uppercase()
                ),
            ))));
        }
        Ok(PlannerResult::Original(expr))
    }
}

/// Where the arguments that make the result NULL start: `CONCAT_WS` with one
/// value doesn't read its separator.
fn first_strict(name: &str, args: usize) -> usize {
    usize::from(name == CONCAT_WS && args == 2)
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct StrictNulls {
    inner: Arc<ScalarUDF>,
}

impl ScalarUDFImpl for StrictNulls {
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

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let first = first_strict(self.name(), args.arg_fields.len());
        let nullable = args.arg_fields.iter().skip(first).any(|f| f.is_nullable());
        let field = self.inner.return_field_from_args(args)?;
        Ok(Arc::new(field.as_ref().clone().with_nullable(nullable)))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let first = first_strict(self.name(), args.args.len());
        let strict = args.args.get(first..).unwrap_or_default();
        let ty = args.return_field.data_type().clone();
        // Nothing to run: the engine can't compare two untyped NULLs.
        if strict
            .iter()
            .any(|a| matches!(a, ColumnarValue::Scalar(s) if s.is_null()))
        {
            return Ok(ColumnarValue::Scalar(ScalarValue::try_from(&ty)?));
        }
        // One value: the engine would give NULL under a NULL separator.
        if first == 1
            && let [value] = strict
        {
            return value.cast_to(&ty, None);
        }
        let rows = args.number_rows;
        let mut valid: Option<NullBuffer> = None;
        for arg in strict {
            if let ColumnarValue::Array(a) = arg {
                valid = NullBuffer::union(valid.as_ref(), a.logical_nulls().as_ref());
            }
        }
        let out = self.inner.invoke_with_args(args)?;
        match valid.filter(|v| v.null_count() > 0) {
            Some(valid) => {
                let null = BooleanArray::new(!valid.inner(), None);
                let out = arrow::compute::nullif(&out.to_array(rows)?, &null)?;
                Ok(ColumnarValue::Array(out))
            }
            None => Ok(out),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use snowmock_core::{SfError, SfType, Timestamp, Value};
    use snowmock_storage::PartitionStore;

    use crate::{ColumnSpec, Engine, TableInput};

    /// Any fixed statement start time; these tests do not read the clock.
    const T0: Timestamp = Timestamp::from_micros(1_709_296_496_789_012);

    fn rows(sql: &str) -> Result<Vec<Vec<Value>>, SfError> {
        Engine::new(PartitionStore::in_memory())
            .query(sql, vec![], T0)
            .map(|r| r.rows)
    }

    fn text(s: &str) -> Value {
        Value::Text(s.into())
    }

    fn number(unscaled: i128, scale: u8) -> Value {
        Value::Number { unscaled, scale }
    }

    fn check(expr: &str, from: &str, want: &[Value]) {
        let got = rows(&format!(r#"SELECT {expr} AS "R" {from}"#));
        let got: Vec<Value> = got
            .unwrap_or_else(|e| panic!("{expr}: {e:?}"))
            .into_iter()
            .map(|mut r| r.swap_remove(0))
            .collect();
        assert_eq!(got, want, "{expr}");
    }

    // All recorded on Snowflake 2026-12-23 (#286).
    #[test]
    fn a_null_literal_argument_gives_null() {
        for expr in [
            "concat('a', NULL)",
            "concat(NULL)",
            "concat(1, NULL)",
            "greatest('a', NULL)",
            "least('a', NULL)",
            "greatest(1, NULL)",
            "least(NULL, 1)",
            "least(2.5, 1, NULL)",
            "greatest(NULL)",
            "greatest(NULL, NULL)",
            "greatest('2020-01-01'::DATE, NULL)",
            "greatest(TRUE, NULL)",
            "least(x'01', NULL)",
            "concat_ws(',', NULL)",
            "concat_ws(1, NULL)",
            "concat_ws(NULL, NULL)",
            "concat_ws(NULL, 'a', 'b')",
            "concat_ws(x'2c', x'01', NULL)",
        ] {
            check(expr, "", &[Value::Null]);
        }
    }

    #[test]
    fn a_null_separator_of_one_value_is_ignored() {
        check("concat_ws(NULL, 'a')", "", &[text("a")]);
        check("concat_ws(NULL, x'01')", "", &[Value::Binary(vec![1])]);
    }

    #[test]
    fn a_row_with_a_null_is_null() {
        let from = "FROM (VALUES (1, 'a', 'b', ','), (2, NULL, 'b', NULL), \
                    (3, 'a', NULL, ','), (4, 'c', 'd', NULL)) v(i, x, y, s) ORDER BY i";
        let n = Value::Null;
        for (expr, want) in [
            (
                "concat(x, y)",
                [text("ab"), n.clone(), n.clone(), text("cd")],
            ),
            ("concat(x)", [text("a"), n.clone(), text("a"), text("c")]),
            (
                "concat_ws(',', x, y)",
                [text("a,b"), n.clone(), n.clone(), text("c,d")],
            ),
            (
                "concat_ws(s, x, y)",
                [text("a,b"), n.clone(), n.clone(), n.clone()],
            ),
            (
                "concat_ws(s, x)",
                [text("a"), n.clone(), text("a"), text("c")],
            ),
            (
                "greatest(x, y)",
                [text("b"), n.clone(), n.clone(), text("d")],
            ),
            ("least(x, y)", [text("a"), n.clone(), n.clone(), text("c")]),
        ] {
            check(expr, from, &want);
        }
    }

    #[test]
    fn number_rows_with_a_null_are_null() {
        let from = "FROM (VALUES (1, 1, 2.5), (2, NULL, 1.5), (3, 3, NULL)) v(i, a, b) ORDER BY i";
        let n = Value::Null;
        check(
            "greatest(a, b)",
            from,
            &[number(25, 1), n.clone(), n.clone()],
        );
        check("least(a, b)", from, &[number(10, 1), n.clone(), n.clone()]);
        check(
            "greatest(a)",
            from,
            &[number(1, 0), n.clone(), number(3, 0)],
        );
        check("greatest(a, b, NULL)", from, &[n.clone(), n.clone(), n]);
    }

    #[test]
    fn too_few_arguments_fail() {
        for (expr, name, expected, got) in [
            ("concat()", "CONCAT", 1, 0),
            ("greatest()", "GREATEST", 1, 0),
            ("least()", "LEAST", 1, 0),
            ("concat_ws()", "CONCAT_WS", 2, 0),
            ("concat_ws(',')", "CONCAT_WS", 2, 1),
            ("coalesce()", "COALESCE", 2, 0),
            ("coalesce(1)", "COALESCE", 2, 1),
            ("coalesce(coalesce(1), 2)", "COALESCE", 2, 1),
        ] {
            let e = rows(&format!("SELECT {expr}")).unwrap_err();
            assert_eq!(
                (e.code.as_str(), e.sqlstate.as_str()),
                ("000938", "22023"),
                "{expr}: {}",
                e.message
            );
            assert!(
                e.message.ends_with(&format!(
                    "not enough arguments for function [{name}], expected {expected}, got {got}"
                )),
                "{}",
                e.message
            );
        }
    }

    #[test]
    fn nullability_follows_the_arguments() {
        let col = |name: &str, nullable| ColumnSpec {
            id: 0,
            name: name.into(),
            ty: SfType::Varchar { length: 5 },
            nullable,
            fill: None,
        };
        let input = TableInput {
            name: ["DB".into(), "S".into(), "T".into()],
            columns: vec![col("A", false), col("B", false), col("N", true)],
            partitions: vec![],
        };
        let engine = Engine::new(PartitionStore::in_memory());
        for (expr, nullable) in [
            (r#"concat("A", "B")"#, false),
            (r#"concat("A", "N")"#, true),
            (r#"concat_ws(',', "A", "B")"#, false),
            (r#"concat_ws("N", "A", "B")"#, true),
            // The separator of one value doesn't count.
            (r#"concat_ws("N", "A")"#, false),
            (r#"concat_ws(NULL, "A")"#, false),
            (r#"concat_ws(',', "N")"#, true),
            (r#"greatest("A", "B")"#, false),
            (r#"least("A", "N")"#, true),
        ] {
            let sql = format!(r#"SELECT {expr} AS "X" FROM "DB"."S"."T""#);
            let cols = engine.describe(&sql, vec![input.clone()], T0).unwrap();
            assert_eq!(cols[0].nullable, nullable, "{expr}");
        }
    }
}
