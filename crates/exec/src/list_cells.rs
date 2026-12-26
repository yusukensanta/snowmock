//! The columns of a `VALUES` list.
//!
//! The engine wants the cells of a column to have the same field metadata, in
//! which snowmock keeps a length or a scale, and fails for a typed cell beside
//! a `NULL` or a literal (#300). Snowflake gives the column the longest length
//! or the largest scale of its cells, as a `UNION` has it, and makes it a
//! `TIMESTAMP_LTZ` if one of them is (recorded on 10.44 on 2026-12-25).
//!
//! `snowmock-sql` puts the cells of a column with other than literals into a
//! function, [`Cell`]. The first time a statement is planned, the function
//! hides the metadata, and [`typed`] finds each column's type. If one has a
//! length or a scale, the statement is planned again, and now the function
//! gives every cell the column's type. So whatever reads the column is planned
//! with it. [`typed`] takes the function out of the plan.

use crate::typing::TypeOf as _;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::tree_node::Transformed;
use datafusion::common::{DFSchema, ScalarValue, internal_err};
use datafusion::error::Result;
use datafusion::execution::FunctionRegistry;
use datafusion::logical_expr::expr::Cast;
use datafusion::logical_expr::{
    ColumnarValue, Expr, LogicalPlan, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF,
    ScalarUDFImpl, Signature, Values, Volatility,
};
use datafusion::prelude::SessionContext;
use snowmock_sql::LIST_CELL;

use crate::ltz;
use crate::widths::{self, Rule, Width};

/// The name of an `INSERT`'s source beside the columns that it leaves out.
const SOURCE: &str = "__SOURCE";

/// The types of a statement's columns, by the number of the column.
pub(crate) type Columns = HashMap<i64, Column>;

/// What the cells of a column have in common.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Column {
    /// Whether it is a `TIMESTAMP_LTZ`. The engine would make a zoneless one of
    /// it beside a `DATE`.
    zoned: bool,
    width: Option<Width>,
}

/// The function to register in every engine session.
pub(crate) fn function() -> ScalarUDF {
    ScalarUDF::from(Cell {
        columns: Arc::default(),
        signature: Signature::any(2, Volatility::Immutable),
    })
}

/// Has the function of the session `ctx` give cells the types of `columns`.
pub(crate) fn set(ctx: &SessionContext, columns: Columns) -> Result<()> {
    let function = ctx.udf(LIST_CELL)?;
    let Some(cell) = function.inner().downcast_ref::<Cell>() else {
        return internal_err!("{LIST_CELL} is another function");
    };
    let Ok(mut known) = cell.columns.lock() else {
        return internal_err!("the columns of a list are poisoned");
    };
    *known = columns;
    Ok(())
}

#[derive(Debug)]
struct Cell {
    columns: Arc<Mutex<Columns>>,
    signature: Signature,
}

impl PartialEq for Cell {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.columns, &other.columns)
    }
}

impl Eq for Cell {}

impl std::hash::Hash for Cell {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        LIST_CELL.hash(state);
    }
}

impl ScalarUDFImpl for Cell {
    fn name(&self) -> &'static str {
        LIST_CELL
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let number = args.scalar_arguments.get(1).copied().flatten();
        let (Some(input), Some(ScalarValue::Int64(Some(number)))) =
            (args.arg_fields.first(), number)
        else {
            return internal_err!("{LIST_CELL} takes a cell and a number");
        };
        let field = Field::new(LIST_CELL, input.data_type().clone(), input.is_nullable());
        let Ok(columns) = self.columns.lock() else {
            return internal_err!("the columns of a list are poisoned");
        };
        Ok(Arc::new(match columns.get(number) {
            Some(column) => {
                let field = if column.zoned && !input.data_type().is_null() {
                    field.with_data_type(ltz::ltz_type())
                } else {
                    field
                };
                widths::field_with(&field, column.width)
            }
            None => field,
        }))
    }

    fn invoke_with_args(&self, _args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        internal_err!("{LIST_CELL} is taken out of the plan")
    }
}

/// `plan` without [`Cell`], and the columns that have a length, a scale or a
/// zone. If the plan is `inserted` and is the `INSERT`'s own list, its cells
/// that are cast to text don't count: each goes to its table's column alone.
pub(crate) fn typed(plan: LogicalPlan, inserted: bool) -> Result<(LogicalPlan, Columns)> {
    let mut columns = Columns::new();
    let own_list = inserted && is_list(&plan);
    let plan = plan.transform_up_with_subqueries(|node| match node {
        LogicalPlan::Values(values) => {
            let list = list(values, own_list, &mut columns)?;
            Ok(Transformed::yes(LogicalPlan::Values(list)))
        }
        node => Ok(Transformed::no(node)),
    })?;
    Ok((plan.data, columns))
}

/// Whether `plan` is a `VALUES` list, perhaps with the columns of a table that
/// the statement leaves out. The service writes those beside the list, which it
/// names [`SOURCE`].
fn is_list(plan: &LogicalPlan) -> bool {
    let plan = match plan {
        LogicalPlan::Projection(p) => match p.input.as_ref() {
            LogicalPlan::SubqueryAlias(a) if a.alias.table() == SOURCE => a.input.as_ref(),
            _ => return false,
        },
        plan => plan,
    };
    matches!(plan, LogicalPlan::Values(_))
}

/// What a column's cells are so far.
#[derive(Default)]
struct Found {
    number: Option<i64>,
    zoned: bool,
    widths: Vec<Width>,
}

fn list(mut list: Values, own_list: bool, columns: &mut Columns) -> Result<Values> {
    let none = DFSchema::empty();
    let mut found: Vec<Found> = Vec::new();
    found.resize_with(list.schema.fields().len(), Found::default);
    for row in &mut list.values {
        for ((cell, field), found) in row.iter_mut().zip(list.schema.fields()).zip(&mut found) {
            let as_text = matches!(&*cell, Expr::Cast(c) if c.field.data_type().is_string());
            let mut own = |own: &Expr, number: i64| -> Result<()> {
                if own_list && as_text {
                    return Ok(());
                }
                let ty = own.type_of(&none)?;
                found.number = Some(number);
                found.zoned |= matches!(ty, DataType::Timestamp(_, Some(_)));
                // A string beside another type is read as that.
                let read = ty.is_string() && !field.data_type().is_string();
                found.widths.push(if read || ty.is_null() {
                    Width::Null
                } else {
                    Width::of_expr(own, &none)?
                });
                Ok(())
            };
            unwrap(cell, &none, &mut own)?;
        }
    }
    for found in found {
        let width = widths::widest(&found.widths, Rule::Union);
        let recorded = !matches!(width, None | Some(Width::Null | Width::Date | Width::Other));
        if let Some(number) = found.number
            && (found.zoned || recorded)
        {
            let zoned = found.zoned;
            columns.insert(number, Column { zoned, width });
        }
    }
    Ok(list)
}

/// `cell` with what is in a [`Cell`] in its place, after `seen` has looked at it.
fn unwrap(
    cell: &mut Expr,
    schema: &DFSchema,
    seen: &mut impl FnMut(&Expr, i64) -> Result<()>,
) -> Result<()> {
    match cell {
        Expr::Alias(a) => return unwrap(&mut a.expr, schema, seen),
        Expr::Cast(c) => return unwrap(&mut c.expr, schema, seen),
        Expr::ScalarFunction(f) if f.func.name() == LIST_CELL => {}
        // A cell for a VARIANT column.
        Expr::ScalarFunction(f) => {
            for arg in &mut f.args {
                unwrap(arg, schema, seen)?;
            }
            return Ok(());
        }
        _ => return Ok(()),
    }
    let ty = cell.type_of(schema)?;
    let Expr::ScalarFunction(mut function) = std::mem::take(cell) else {
        return internal_err!("the call just seen");
    };
    let Some(Expr::Literal(ScalarValue::Int64(Some(number)), _)) = function.args.pop() else {
        return internal_err!("{LIST_CELL} takes a number");
    };
    let Some(own) = function.args.pop() else {
        return internal_err!("{LIST_CELL} takes a cell");
    };
    seen(&own, number)?;
    *cell = if own.type_of(schema)? == ty {
        own
    } else {
        Expr::Cast(Cast::new(Box::new(own), ty))
    };
    Ok(())
}
