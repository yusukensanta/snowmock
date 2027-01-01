//! The lengths and nullability of a recursive CTE's columns, as Snowflake
//! has them.
//!
//! A column is as long as the longest of its anchor and its recursive step,
//! worked out with the column as long as the anchor: `select 'a' s union all
//! select 'bcd' …` is `VARCHAR(3)`, and a step that makes the string longer
//! than that (`s || 'b'`, which the next row could lengthen again) makes it
//! `VARCHAR(134217728)` (recorded in #165). A column is nullable when the
//! anchor's or the step's may be, the step worked out with the column as
//! nullable as the anchor's, and then as nullable as the result, until nothing
//! changes: `select 1 n union all select n + 1 …` is `NOT NULL`, and adding a
//! `NULL` step makes it nullable.
//!
//! The engine instead makes every self-reference nullable, so that the step
//! can't treat a value from an earlier row as not null, and it has no lengths
//! for the columns (a step may grow past the anchor's, and it requires both
//! terms' fields, metadata included, to be the same). [`typed`] sets the
//! result's lengths on both terms and the nullability on the CTE's output,
//! which is all the plan's parents read; the terms keep the engine's.

use std::sync::Arc;

use arrow::datatypes::{DataType, Field, FieldRef, Schema};
use datafusion::common::internal_err;
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{Column, DFSchema};
use datafusion::datasource::cte_worktable::CteWorkTable;
use datafusion::datasource::{provider_as_source, source_as_provider};
use datafusion::error::Result;
use datafusion::logical_expr::{
    ColumnarValue, Expr, LogicalPlan, Projection, RecursiveQuery, ReturnFieldArgs,
    ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, TableScan, TableScanBuilder,
    Volatility,
};
use snowmock_core::types::MAX_BINARY_LENGTH;

use crate::sized;
use crate::text_lengths;
use crate::widths::{self, Rule, Width};

/// `query` with its columns' lengths and nullability as Snowflake has them.
pub(crate) fn typed(tag: &Arc<ScalarUDF>, query: RecursiveQuery) -> Result<RecursiveQuery> {
    let query = RecursiveQuery {
        recursive_term: as_anchor(
            &query.recursive_term,
            &query.name,
            query.static_term.schema(),
        )?,
        ..query
    };
    let columns = settle(&query)?;
    let widths: Vec<Option<Width>> = columns.iter().map(|c| c.width).collect();
    let schema = query.schema.clone();
    let step = read_anew(&tagged(tag, query.recursive_term, &widths)?, &query.name)?;
    let mut typed = RecursiveQuery::try_new(
        query.name,
        tagged(tag, query.static_term, &widths)?,
        step,
        query.is_distinct,
    )?;
    let fields = typed
        .schema
        .iter()
        .zip(&columns)
        .map(|((qualifier, field), column)| {
            (
                qualifier.cloned(),
                Arc::new(field.as_ref().clone().with_nullable(column.nullable)),
            )
        })
        .collect();
    typed.schema = Arc::new(DFSchema::new_with_metadata(
        fields,
        schema.metadata().clone(),
    )?);
    Ok(typed)
}

/// `step` with each read of the CTE `name` declaring the anchor's types, which
/// are those of the rows it reads. The engine made its work table when it
/// planned the SQL, and the anchor may have been typed again since (a set
/// operation of integers is a decimal, say): an array of another type than
/// declared panics (#1669).
fn as_anchor(step: &Arc<LogicalPlan>, name: &str, anchor: &DFSchema) -> Result<Arc<LogicalPlan>> {
    // The work table itself: the step may read a table of that name too.
    let reads = |scan: &TableScan| {
        scan.table_name.table().eq_ignore_ascii_case(name)
            && source_as_provider(&scan.source)
                .is_ok_and(|p| p.downcast_ref::<CteWorkTable>().is_some())
    };
    let retyped = step.as_ref().clone().transform_up(|node| match node {
        LogicalPlan::TableScan(scan) if reads(&scan) => {
            let declared = scan.source.schema();
            let differs = declared
                .fields()
                .iter()
                .zip(anchor.fields())
                .any(|(d, a)| d.data_type() != a.data_type());
            if !differs {
                return Ok(Transformed::no(LogicalPlan::TableScan(scan)));
            }
            let fields: Vec<FieldRef> = declared
                .fields()
                .iter()
                .zip(anchor.fields())
                .map(|(d, a)| Arc::new(d.as_ref().clone().with_data_type(a.data_type().clone())))
                .collect();
            let schema = Schema::new_with_metadata(fields, declared.metadata().clone());
            let source = provider_as_source(Arc::new(CteWorkTable::new(name, Arc::new(schema))));
            let scan = TableScanBuilder::new(scan.table_name, source)
                .with_projection(scan.projection)
                .with_filters(scan.filters)
                .with_fetch(scan.fetch)
                .build()?;
            Ok(Transformed::yes(LogicalPlan::TableScan(scan)))
        }
        other => Ok(Transformed::no(other)),
    })?;
    if !retyped.transformed {
        return Ok(Arc::clone(step));
    }
    // Only what reads the CTE: a set operation beside it keeps its widths.
    let typed = retyped.data.transform_up(|node| {
        if node.exists(|n| Ok(matches!(n, LogicalPlan::TableScan(scan) if reads(scan))))? {
            node.recompute_schema().map(Transformed::yes)
        } else {
            Ok(Transformed::no(node))
        }
    })?;
    Ok(Arc::new(typed.data))
}

/// `step` with a projection over each read of the CTE `name`, so that what it
/// reads has the schema it is planned with. The rows fed back carry the
/// lengths and nullability of the result, and a join that collects them, such
/// as one by `OR`, refuses rows of another schema (#1269).
fn read_anew(step: &Arc<LogicalPlan>, name: &str) -> Result<Arc<LogicalPlan>> {
    let udf = Arc::new(ScalarUDF::from(AsRead {
        signature: Signature::any(1, Volatility::Immutable),
    }));
    let step = step.as_ref().clone().transform_up(|node| match node {
        LogicalPlan::TableScan(scan) if scan.table_name.table().eq_ignore_ascii_case(name) => {
            let exprs = scan
                .projected_schema
                .iter()
                .map(|(qualifier, field)| {
                    let column = Expr::Column(Column::new(qualifier.cloned(), field.name()));
                    udf.call(vec![column])
                        .alias_qualified(qualifier.cloned(), field.name())
                })
                .collect();
            let scan = Arc::new(LogicalPlan::TableScan(scan));
            let projection = Projection::try_new(exprs, scan)?;
            Ok(Transformed::yes(LogicalPlan::Projection(projection)))
        }
        other => Ok(Transformed::no(other)),
    })?;
    Ok(Arc::new(step.data))
}

pub(crate) const AS_READ: &str = "snowmock_as_read";

/// Gives its argument, under the schema of the plan that reads it.
#[derive(Debug, PartialEq, Eq, Hash)]
struct AsRead {
    signature: Signature,
}

impl ScalarUDFImpl for AsRead {
    fn name(&self) -> &'static str {
        AS_READ
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        if let Some(field) = args.arg_fields.first() {
            Ok(Arc::clone(field))
        } else {
            internal_err!("{AS_READ} takes one value")
        }
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        if let Some(value) = args.args.into_iter().next() {
            Ok(value)
        } else {
            internal_err!("{AS_READ} takes one value")
        }
    }
}

/// What a CTE column is, to its step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CteColumn {
    width: Option<Width>,
    nullable: bool,
}

/// How many times the step is typed before a column that keeps growing is
/// taken to grow without end.
const ROUNDS: usize = 4;

/// The columns of the CTE: each starts as the anchor's, and takes the step's
/// when the step, typed with the columns as they are, is wider or may be
/// `NULL`, until the step adds nothing. A string or binary column that is
/// still growing then (`s || 'b'`) is as long as it can be.
fn settle(query: &RecursiveQuery) -> Result<Vec<CteColumn>> {
    let anchor = query.static_term.schema();
    let mut columns: Vec<CteColumn> = anchor
        .fields()
        .iter()
        .map(|f| CteColumn {
            width: Some(Width::of_field(f)),
            nullable: f.is_nullable(),
        })
        .collect();
    let mut rounds = ROUNDS;
    loop {
        let step = as_if(&query.recursive_term, &query.name, anchor, &columns)?;
        // So that `LEFT(s, 2)` and the like have a length of their own. Not
        // with `LOWER`, which can be longer than its argument (`'İ'`).
        let step = if lowers(&step)? {
            step
        } else {
            // A plan with a recursive CTE has no lengths of `VALUES` lists elsewhere either.
            text_lengths::with_lengths(step, false, false)?
        };
        let next: Vec<CteColumn> = columns
            .iter()
            .zip(step.schema().fields())
            .enumerate()
            .map(|(i, (c, f))| CteColumn {
                width: c.width.and_then(|w| match (w, of_step(f)) {
                    // Only `NULL`s, which Snowflake types `VARCHAR(0)`.
                    (Width::Null, Width::Null) => Some(Width::Text(0)),
                    (w, _) if null_step(&query.recursive_term, i) => {
                        widths::widest(&[w, Width::Null], Rule::Union)
                    }
                    (w, step) => widths::widest(&[w, step], Rule::Union),
                }),
                nullable: c.nullable || f.is_nullable(),
            })
            .collect();
        if next == columns {
            return Ok(columns);
        }
        rounds = rounds.saturating_sub(1);
        columns = if rounds == 0 {
            next.iter()
                .zip(&columns)
                .map(|(n, c)| CteColumn {
                    width: if n.width == c.width {
                        n.width
                    } else {
                        longest(n.width)
                    },
                    nullable: n.nullable,
                })
                .collect()
        } else {
            next
        };
    }
}

/// Whether `step` calls `LOWER` anywhere.
fn lowers(step: &LogicalPlan) -> Result<bool> {
    let lower = |e: &Expr| Ok(matches!(e, Expr::ScalarFunction(f) if f.name() == "lower"));
    step.exists(|node| {
        let mut found = false;
        node.apply_expressions(|e| {
            found |= e.exists(lower)?;
            Ok(TreeNodeRecursion::Continue)
        })?;
        Ok(found)
    })
}

/// Whether column `i` of the step is `NULL` itself (the engine gives it the
/// anchor's type).
fn null_step(step: &LogicalPlan, i: usize) -> bool {
    let LogicalPlan::Projection(p) = step else {
        return false;
    };
    let mut expr = p.expr.get(i);
    while let Some(e) = expr {
        match e {
            Expr::Alias(a) => expr = Some(&a.expr),
            Expr::Cast(c) => expr = Some(&c.expr),
            Expr::Literal(value, _) => return value.is_null(),
            _ => return false,
        }
    }
    false
}

/// The width of a step's column. A string or binary one with no recorded
/// length is the result of something that has none yet (a function of the
/// column, say), whose length may grow with it: as long as it can be.
fn of_step(field: &Field) -> Width {
    let width = Width::of_field(field);
    match width {
        Width::Text(_) | Width::Binary(_) if !field.metadata().contains_key(sized::LENGTH) => {
            longest(Some(width)).unwrap_or(width)
        }
        other => other,
    }
}

/// `width` as long as its kind can be.
fn longest(width: Option<Width>) -> Option<Width> {
    match width {
        Some(Width::Text(_)) => Some(Width::Text(snowmock_sql::CAST_VARCHAR_LENGTH)),
        Some(Width::Binary(_)) => Some(Width::Binary(MAX_BINARY_LENGTH)),
        other => other,
    }
}

/// `step` with the CTE's columns as `columns` say (the engine made them
/// before the anchor had its lengths, and nullable).
fn as_if(
    step: &Arc<LogicalPlan>,
    name: &str,
    anchor: &DFSchema,
    columns: &[CteColumn],
) -> Result<LogicalPlan> {
    step.as_ref()
        .clone()
        .transform_up(|node| match node {
            LogicalPlan::TableScan(scan) if scan.table_name.table().eq_ignore_ascii_case(name) => {
                let fields = scan
                    .projected_schema
                    .iter()
                    .zip(anchor.fields().iter().zip(columns))
                    .map(|((qualifier, field), (anchor, column))| {
                        let field = widths::field_with(anchor, column.width)
                            .with_name(field.name().clone())
                            .with_nullable(column.nullable);
                        (qualifier.cloned(), Arc::new(field))
                    })
                    .collect();
                let projected_schema = Arc::new(DFSchema::new_with_metadata(
                    fields,
                    scan.projected_schema.metadata().clone(),
                )?);
                Ok(Transformed::yes(LogicalPlan::TableScan(TableScan {
                    projected_schema,
                    ..scan
                })))
            }
            other => Ok(Transformed::yes(other.recompute_schema()?)),
        })
        .map(|t| t.data)
}

/// `term` with its columns' lengths set to `widths`.
fn tagged(
    tag: &Arc<ScalarUDF>,
    term: Arc<LogicalPlan>,
    widths: &[Option<Width>],
) -> Result<Arc<LogicalPlan>> {
    let exprs = term
        .schema()
        .iter()
        .zip(widths)
        .map(|((qualifier, field), width)| {
            let column = Expr::Column(Column::new(qualifier.cloned(), field.name()));
            widths::tag(tag, column, *width).alias_qualified(qualifier.cloned(), field.name())
        })
        .collect();
    Ok(Arc::new(LogicalPlan::Projection(Projection::try_new(
        exprs, term,
    )?)))
}
