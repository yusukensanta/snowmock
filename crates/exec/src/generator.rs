//! `TABLE(GENERATOR(ROWCOUNT => n))`: `n` rows without a column (recorded
//! 2026-12-26).
//!
//! `ROWCOUNT` is an expression of constants. A fraction is cut off, and NULL or
//! no `ROWCOUNT` gives no row. With a `TIMELIMIT` and no `ROWCOUNT`, Snowflake
//! makes rows for that long, and how many is chance: snowmock refuses it.

use std::any::Any;
use std::fmt;
use std::sync::Arc;

use arrow::array::{RecordBatch, RecordBatchOptions};
use arrow::datatypes::{Schema, SchemaRef};
use async_trait::async_trait;
use datafusion::catalog::{Session, TableProvider};
use datafusion::common::{DFSchema, ScalarValue};
use datafusion::datasource::provider_as_source;
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::planner::{
    PlannedRelation, RelationPlanner, RelationPlannerContext, RelationPlanning,
};
use datafusion::logical_expr::simplify::SimplifyContext;
use datafusion::logical_expr::{Expr, LogicalPlanBuilder, TableType};
use datafusion::optimizer::simplify_expressions::ExprSimplifier;
use datafusion::physical_plan::ExecutionPlan;
use datafusion::physical_plan::memory::{LazyBatchGenerator, LazyMemoryExec};
use datafusion::sql::sqlparser::ast::{
    Expr as SqlExpr, FunctionArg, FunctionArgExpr, FunctionArguments, TableFactor,
};
use snowmock_core::SfError;

use crate::mixed_bytes;

/// Rows in a batch.
const BATCH: u64 = 8192;

/// Plans `TABLE(GENERATOR(…))` in a `FROM` clause.
#[derive(Debug)]
pub(crate) struct Planner;

impl RelationPlanner for Planner {
    fn plan_relation(
        &self,
        relation: TableFactor,
        context: &mut dyn RelationPlannerContext,
    ) -> Result<RelationPlanning> {
        let TableFactor::TableFunction { expr, alias } = relation else {
            return Ok(RelationPlanning::Original(Box::new(relation)));
        };
        let Some((count, time)) = limits(&expr) else {
            let relation = TableFactor::TableFunction { expr, alias };
            return Ok(RelationPlanning::Original(Box::new(relation)));
        };
        let rows = match count {
            Some(count) => {
                let count = context.sql_to_expr(count, &DFSchema::empty())?;
                rows_of(count)?
            }
            None => None,
        };
        if rows.is_none()
            && let Some(time) = time
        {
            let time = context.sql_to_expr(time, &DFSchema::empty())?;
            let time = folded(time)?;
            if !matches!(&time, Expr::Literal(value, _) if value.is_null()) {
                let what = "GENERATOR with a TIMELIMIT and no ROWCOUNT";
                return Err(DataFusionError::External(Box::new(SfError::not_supported(
                    what,
                ))));
            }
        }
        let rows = rows.unwrap_or(0);
        let table = provider_as_source(Arc::new(Rows(rows)));
        let plan = LogicalPlanBuilder::scan("generator", table, None)?.build()?;
        Ok(RelationPlanning::Planned(Box::new(PlannedRelation::new(
            plan, alias,
        ))))
    }
}

/// The last `ROWCOUNT` and `TIMELIMIT` of a `GENERATOR`, each if it has one;
/// `None` if `expr` is something else.
fn limits(expr: &SqlExpr) -> Option<(Option<SqlExpr>, Option<SqlExpr>)> {
    let SqlExpr::Function(f) = expr else {
        return None;
    };
    if !f.name.to_string().eq_ignore_ascii_case("generator") {
        return None;
    }
    let FunctionArguments::List(list) = &f.args else {
        return Some((None, None));
    };
    let named = |wanted: &str| {
        list.args.iter().rev().find_map(|arg| match arg {
            FunctionArg::Named {
                name,
                arg: FunctionArgExpr::Expr(value),
                ..
            } if name.value.eq_ignore_ascii_case(wanted) => Some(value.clone()),
            _ => None,
        })
    };
    Some((named("rowcount"), named("timelimit")))
}

/// `expr` with its constants computed, over arguments of the types that the
/// engine's functions expect.
fn folded(expr: Expr) -> Result<Expr> {
    let simplifier = ExprSimplifier::new(SimplifyContext::default());
    simplifier.simplify(simplifier.coerce(expr, &DFSchema::empty())?)
}

/// The number of rows that `count` asks for, or `None` if it is NULL.
fn rows_of(count: Expr) -> Result<Option<u64>> {
    let failed = |code: &str, what: String| {
        let message = format!("SQL compilation error:\n{what}");
        DataFusionError::External(Box::new(SfError::new(code, "22023", message)))
    };
    let count = folded(count)?;
    let Expr::Literal(value, _) = &count else {
        let shown = mixed_bytes::written(&count);
        let what =
            format!("argument 1 to function GENERATOR needs to be constant, found '{shown}'");
        return Err(failed("001015", what));
    };
    if value.is_null() {
        return Ok(None);
    }
    if !value.data_type().is_numeric() {
        let name = mixed_bytes::type_name(&count, &DFSchema::empty())?;
        let what = format!("invalid type [{name}] for parameter 'rowcount'");
        return Err(failed("001007", what));
    }
    let whole = match value {
        ScalarValue::Decimal128(Some(v), _, scale) => {
            let unit = 10_i128.checked_pow(u32::from(scale.unsigned_abs()));
            unit.map_or(0, |unit| v / unit)
        }
        other => match other.cast_to(&arrow::datatypes::DataType::Int64)? {
            ScalarValue::Int64(Some(v)) => v.into(),
            _ => 0,
        },
    };
    u64::try_from(whole).map(Some).map_err(|_| {
        let what = format!(
            "Invalid value [{whole}] for function 'GENERATOR', parameter rowcount:  must be non-negative."
        );
        failed("001046", what)
    })
}

/// A table of this many rows without a column.
#[derive(Debug)]
struct Rows(u64);

#[async_trait]
impl TableProvider for Rows {
    fn schema(&self) -> SchemaRef {
        Arc::new(Schema::empty())
    }

    fn table_type(&self) -> TableType {
        TableType::Temporary
    }

    async fn scan(
        &self,
        _state: &dyn Session,
        _projection: Option<&[usize]>,
        _filters: &[Expr],
        _limit: Option<usize>,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        let batches = Batches {
            rows: self.0,
            left: self.0,
        };
        let batches: Arc<parking_lot::RwLock<dyn LazyBatchGenerator>> =
            Arc::new(parking_lot::RwLock::new(batches));
        Ok(Arc::new(LazyMemoryExec::try_new(
            self.schema(),
            vec![batches],
        )?))
    }
}

#[derive(Debug)]
struct Batches {
    rows: u64,
    left: u64,
}

impl fmt::Display for Batches {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "GENERATOR: rows={}", self.rows)
    }
}

impl LazyBatchGenerator for Batches {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn generate_next_batch(&mut self) -> Result<Option<RecordBatch>> {
        let rows = self.left.min(BATCH);
        if rows == 0 {
            return Ok(None);
        }
        self.left -= rows;
        let options = RecordBatchOptions::new().with_row_count(usize::try_from(rows).ok());
        let batch =
            RecordBatch::try_new_with_options(Arc::new(Schema::empty()), Vec::new(), &options)?;
        Ok(Some(batch))
    }

    fn reset_state(&self) -> Arc<parking_lot::RwLock<dyn LazyBatchGenerator>> {
        Arc::new(parking_lot::RwLock::new(Self {
            rows: self.rows,
            left: self.rows,
        }))
    }
}
