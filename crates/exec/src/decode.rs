//! `DECODE` with fewer than three arguments.
//!
//! Snowflake's `DECODE(expr, search, result, …[, default])` is a conditional,
//! which the query rewrite (`snowmock-sql`) turns into a `CASE` typed like any
//! other. The name is also the engine's own two-argument decoding function
//! (`decode(binary, 'hex')`), which Snowflake doesn't have under that name.
//! This replaces it, so a call with fewer than three arguments fails with
//! `000938` as it does on Snowflake (#193).
//!
//! That `CASE` writes `expr` once for each search value. Where it holds a
//! conditional itself, such as another `DECODE`, the statement would grow with
//! each level (#377), and a volatile one would be drawn again. The rewrite
//! then writes `snowmock_decode(expr, search, result, …)` instead, which
//! [`Planner`] plans as `snowmock_let(expr, CASE …)`: the `CASE` compares
//! [`Subject`], which stands for the value of `expr`. Before the plan becomes a
//! physical one, `lazy::bind` puts a column in its place and evaluates `expr`
//! once for each row.

use std::sync::Arc;

use datafusion::arrow::datatypes::{DataType, FieldRef};
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{DFSchema, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::expr::Case;
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawScalarExpr};
use datafusion::logical_expr::simplify::{ExprSimplifyResult, SimplifyContext};
use datafusion::logical_expr::{
    ColumnarValue, Expr, ExprSchemable, Operator, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF,
    ScalarUDFImpl, Signature, Volatility, binary_expr, lit,
};
use snowmock_core::SfError;

use crate::boolean_numbers;
use crate::branches;
use crate::comparisons;
use crate::variant::implicit;

/// The engine name of `DECODE`.
const NAME: &str = "decode";
/// The call the query rewrite makes of a `DECODE` whose value it can't repeat.
const ONCE: &str = "snowmock_decode";
/// The engine name of [`Let`].
pub(crate) const LET: &str = "snowmock_let";

/// The engine name of [`Subject`].
pub(crate) const SUBJECT: &str = "snowmock_subject";

/// The functions to register in every engine session.
pub(crate) fn functions() -> Vec<ScalarUDF> {
    vec![ScalarUDF::from(Unplanned {
        signature: Signature::variadic_any(Volatility::Immutable),
    })]
}

/// Plans [`ONCE`], and fails a call to the engine's `decode` the way Snowflake
/// fails `DECODE`.
#[derive(Debug)]
pub(crate) struct Planner {
    case: branches::Planner,
    time_zone: String,
}

impl Planner {
    pub(crate) fn new(time_zone: &str) -> Self {
        Self {
            time_zone: time_zone.to_string(),
            case: branches::Planner::new(time_zone),
        }
    }

    /// `snowmock_decode(expr, search1, result1, …[, default])`.
    fn once(&self, mut args: Vec<Expr>, schema: &DFSchema) -> Result<Expr> {
        let subject = args.remove(0);
        let (_, field) = subject.to_field(schema)?;
        let value = ScalarUDF::from(Subject {
            field,
            signature: Signature::nullary(Volatility::Immutable),
        })
        .call(Vec::new());
        let otherwise = if args.len() % 2 == 1 {
            args.pop().map(Box::new)
        } else {
            None
        };
        // One `BOOLEAN` among the value and the searched makes all of them one.
        let mut subject_read = value.clone();
        let searches = args.iter_mut().step_by(2);
        boolean_numbers::list(std::iter::once(&mut subject_read).chain(searches), schema)?;
        let mut whens = Vec::with_capacity(args.len() / 2);
        let mut pairs = args.into_iter();
        while let (Some(mut search), Some(result)) = (pairs.next(), pairs.next()) {
            let (mut value, op) = (subject_read.clone(), Operator::IsNotDistinctFrom);
            comparisons::meet(&mut value, op, &mut search, schema, &self.time_zone)?;
            let matches = binary_expr(value, op, search);
            whens.push((Box::new(matches), Box::new(result)));
        }
        // Mixed results are made one kind, as the planner of `VARIANT`s, which comes
        // before this one, does for a `CASE` that the statement writes.
        let case = Case::new(None, whens, otherwise);
        let case = Expr::Case(implicit::case(case, schema)?);
        // Typed as any other `CASE`.
        let marker = Arc::new(branches::marker());
        let call = RawScalarExpr {
            func: marker,
            // Marked as `DECODE`'s, which is not typed from the right.
            args: vec![case, lit(false)],
        };
        let body = match self.case.plan_scalar(call, schema)? {
            PlannerResult::Planned(body) => body,
            PlannerResult::Original(_) => return internal_err!("a CASE that isn't planned"),
        };
        Ok(ScalarUDF::from(Let {
            signature: Signature::any(2, Volatility::Immutable),
        })
        .call(vec![subject, body]))
    }
}

impl ExprPlanner for Planner {
    fn plan_scalar(
        &self,
        expr: RawScalarExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawScalarExpr>> {
        if expr.func.name() == ONCE {
            return Ok(PlannerResult::Planned(self.once(expr.args, schema)?));
        }
        if expr.func.name() != NAME {
            return Ok(PlannerResult::Original(expr));
        }
        Err(DataFusionError::External(Box::new(SfError::new(
            "000938",
            "22023",
            format!(
                "SQL compilation error: error line 0 at position 0\nnot enough arguments for function [DECODE], expected 3, got {}",
                expr.args.len()
            ),
        ))))
    }
}

/// Stands in the `CASE` of [`Let`] for the value of its first argument.
#[derive(Debug, PartialEq, Eq, Hash)]
pub(crate) struct Subject {
    pub(crate) field: FieldRef,
    signature: Signature,
}

impl ScalarUDFImpl for Subject {
    fn name(&self) -> &'static str {
        SUBJECT
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        Ok(self.field.data_type().clone())
    }

    fn return_field_from_args(&self, _args: ReturnFieldArgs) -> Result<FieldRef> {
        Ok(Arc::clone(&self.field))
    }

    /// It has no value of its own, so the engine leaves it where it is.
    fn invoke_with_args(&self, _args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        internal_err!("the subject of a DECODE that isn't bound")
    }
}

/// `body` of a [`Let`] with `subject` in the place of [`Subject`].
fn substituted(body: Expr, subject: &Expr) -> Result<Expr> {
    let body = body.transform_down(|e| match e {
        // One inside has its own.
        Expr::ScalarFunction(f) if f.func.name() == LET => Ok(Transformed::new(
            Expr::ScalarFunction(f),
            false,
            TreeNodeRecursion::Jump,
        )),
        Expr::ScalarFunction(f) if f.func.name() == SUBJECT => {
            Ok(Transformed::yes(subject.clone()))
        }
        e => Ok(Transformed::no(e)),
    })?;
    Ok(body.data)
}

/// `expr`, or if it is a [`Let`], the `CASE` of its `DECODE` as one that repeats the
/// first argument. The second is `None` if `expr` is no `Let`, and false if the `CASE`
/// would have more than `most` nodes, not counting constants: `expr` then stays.
pub(crate) fn written_out(expr: Expr, most: usize) -> (Result<Expr>, Option<bool>) {
    let Expr::ScalarFunction(f) = &expr else {
        return (Ok(expr), None);
    };
    let [subject, body] = f.args.as_slice() else {
        return (Ok(expr), None);
    };
    if f.func.name() != LET {
        return (Ok(expr), None);
    }
    let (mut length, mut subjects, mut nodes) = (0_usize, 0_usize, 0_usize);
    // The closures never fail.
    let _ = subject.apply(|e| {
        length += usize::from(e.as_literal().is_none());
        Ok(TreeNodeRecursion::Continue)
    });
    let _ = body.apply(|e| {
        let stands = matches!(e, Expr::ScalarFunction(f) if f.func.name() == SUBJECT);
        subjects += usize::from(stands);
        nodes += usize::from(!stands && e.as_literal().is_none());
        Ok(TreeNodeRecursion::Continue)
    });
    // Counted before it is built.
    if nodes.saturating_add(length.saturating_mul(subjects)) > most {
        return (Ok(expr), Some(false));
    }
    (substituted(body.clone(), subject), Some(true))
}

/// `snowmock_let(expr, body)`: `body`, in which [`Subject`] is `expr`, evaluated
/// once. `lazy::bind` replaces each call.
#[derive(Debug, PartialEq, Eq, Hash)]
struct Let {
    signature: Signature,
}

impl ScalarUDFImpl for Let {
    fn name(&self) -> &'static str {
        LET
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, arg_types: &[DataType]) -> Result<DataType> {
        arg_types
            .last()
            .cloned()
            .map_or_else(|| internal_err!("{LET} takes two arguments"), Ok)
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        args.arg_fields
            .last()
            .cloned()
            .map_or_else(|| internal_err!("{LET} takes two arguments"), Ok)
    }

    /// Both are evaluated for every row, but the engine must not take a part of
    /// `body` out of it, where [`Subject`] stands for nothing.
    fn short_circuits(&self) -> bool {
        true
    }

    fn conditional_arguments<'a>(
        &self,
        args: &'a [Expr],
    ) -> Option<(Vec<&'a Expr>, Vec<&'a Expr>)> {
        Some((args.iter().take(1).collect(), args.iter().skip(1).collect()))
    }

    /// A first argument that is a constant by now takes the place of
    /// [`Subject`] again, so that the engine folds the `CASE` as it would have.
    /// That repeats only the constant.
    fn simplify(&self, args: Vec<Expr>, _info: &SimplifyContext) -> Result<ExprSimplifyResult> {
        match <[Expr; 2]>::try_from(args) {
            Ok([subject @ Expr::Literal(..), body]) => {
                Ok(ExprSimplifyResult::Simplified(substituted(body, &subject)?))
            }
            Ok(args) => Ok(ExprSimplifyResult::Original(args.into())),
            Err(args) => Ok(ExprSimplifyResult::Original(args)),
        }
    }

    fn invoke_with_args(&self, _args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        internal_err!("a {LET} that isn't bound")
    }
}

/// The call of the query rewrite, which [`Planner`] always replaces.
#[derive(Debug, PartialEq, Eq, Hash)]
struct Unplanned {
    signature: Signature,
}

impl ScalarUDFImpl for Unplanned {
    fn name(&self) -> &'static str {
        ONCE
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        Ok(DataType::Null)
    }

    fn invoke_with_args(&self, _args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        internal_err!("a {ONCE} that isn't planned")
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use datafusion::common::tree_node::{TreeNode, TreeNodeRecursion};
    use snowmock_core::{Timestamp, Value};
    use snowmock_sql::{Compiled, ObjName};
    use snowmock_storage::PartitionStore;

    use crate::lazy::tests::work;

    const T0: Timestamp = Timestamp::from_micros(0);
    const T: &str = "(select column1 id, column2 q from (values (1, 1), (2, 2), (3, null))) t";

    fn rewritten(sql: &str) -> String {
        let Compiled::Query(query) = snowmock_sql::compile(sql).unwrap() else {
            panic!("not a query: {sql}")
        };
        query.render(&ObjName::clone)
    }

    /// `DECODE` nested `levels` deep in its first argument.
    fn nested(levels: usize) -> String {
        (0..levels).fold("q".into(), |inner: String, _| {
            format!("decode({inner}, 1, 2, 2, id, q)")
        })
    }

    fn rows(sql: &str) -> Result<Vec<Vec<Value>>, String> {
        let engine = crate::Engine::new(PartitionStore::in_memory());
        let result = engine.query(&rewritten(sql), vec![], T0);
        result.map(|r| r.rows).map_err(|e| e.code)
    }

    /// By the nodes of the plan: the time would be hours if this broke.
    #[test]
    fn plans_grow_with_the_length_of_the_statement() {
        let run = || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            runtime.block_on(async {
                for sql in [
                    format!("select @ v from {T}"),
                    format!("select id from {T} where @ > 1"),
                ] {
                    let mut nodes = Vec::new();
                    for levels in [8, 12, 16] {
                        nodes.push(work(&sql.replace('@', &nested(levels))).await.0);
                    }
                    assert!(
                        nodes[2] - nodes[1] <= nodes[1] - nodes[0] + 8,
                        "{sql}: {nodes:?}"
                    );
                }
            });
        };
        let thread = std::thread::Builder::new().stack_size(64 << 20);
        thread.spawn(run).unwrap().join().unwrap();
    }

    #[test]
    fn a_nested_decode_keeps_its_values() {
        let number = |unscaled| Value::Number { unscaled, scale: 0 };
        for levels in 1..=8 {
            // At each level 1 becomes 2, 2 becomes the id, and a NULL stays.
            let got = rows(&format!("select {} from {T} order by id", nested(levels)));
            let first = if levels % 2 == 1 { 2 } else { 1 };
            let expected =
                [first, 2, 0].map(|v| vec![if v == 0 { Value::Null } else { number(v) }]);
            assert_eq!(got, Ok(expected.to_vec()), "{levels} levels");
        }
    }

    /// Only the result that is taken is evaluated.
    #[test]
    fn a_nested_decode_evaluates_only_what_it_takes() {
        let got = rows(&format!(
            "select decode({}, 2, 'two', 7, (1 / 0)::varchar) from {T} where q is not null",
            nested(7)
        ));
        let two = vec![Value::Text("two".into())];
        assert_eq!(got, Ok(vec![two.clone(), two]));
    }

    /// A copy of the condition that can't fail runs below the join, so the join
    /// doesn't divide by zero on a row that the condition removes.
    #[test]
    fn a_nested_decode_is_still_copied_below_a_join() {
        let subject = (0..3).fold("a.q".into(), |inner: String, _| {
            format!("decode({inner}, 101, 2, 102, 3, a.q)")
        });
        let got = rows(&format!(
            "select a.id from (values (1, 1), (4, 4)) a(id, q) \
             join (values (1), (4)) b(k) on a.id = b.k and 10 / (a.q - 4) < 100 \
             where decode({subject}, null, false, 4, false, 10 / a.q > 0)"
        ));
        assert_eq!(
            got,
            Ok(vec![vec![Value::Number {
                unscaled: 1,
                scale: 0
            }]])
        );
    }

    /// A volatile value is drawn once for each row, whatever the search values.
    #[test]
    fn a_volatile_value_is_drawn_once() {
        let sql = "select decode(mod(abs(random()), 2), 0, 'even', 1, 'odd', null, 'none', 'twice') v \
                   from (select column1 from (values (1), (2), (3), (4), (5), (6), (7), (8))) t";
        let got = rows(sql).unwrap();
        assert!(
            got.iter()
                .all(|row| row[0] == Value::Text("even".into())
                    || row[0] == Value::Text("odd".into())),
            "{got:?}"
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let ctx = crate::tests::empty_context();
            let plan = crate::plan(&ctx, &rewritten(sql), &crate::tests::utc(), &[])
                .await
                .unwrap()
                .into_optimized_plan()
                .unwrap();
            let mut calls = 0;
            plan.apply_expressions(|e| {
                e.apply(|e| {
                    calls += usize::from(format!("{e}").starts_with("random("));
                    Ok(TreeNodeRecursion::Continue)
                })
            })
            .unwrap();
            assert_eq!(calls, 1, "{}", plan.display_indent());
        });
    }
}
