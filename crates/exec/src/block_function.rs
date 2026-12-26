//! Functions of the user whose body is a block of Snowflake Scripting, as an engine
//! function.
//!
//! The service puts `snowmock_block_function('<function>', '<type>', <arguments>…)` in
//! place of each call. The engine knows no blocks, so it hands the rows to a
//! [`BlockFunctions`] that the service gave it, and gets a value for each. The first
//! argument is for that one alone.
//!
//! The function is volatile: it can have an error for a row that the query doesn't ask
//! for, and `RANDOM()` in a body gives a new value for each.

use std::hash::{Hash, Hasher};
use std::sync::Arc;

use arrow::array::timezone::Tz;
use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::{ScalarValue, exec_err, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::execution::context::SessionContext;
use datafusion::logical_expr::{
    ColumnarValue, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    Volatility,
};
use snowmock_core::{SfError, SfResult, SfType, Value};
use snowmock_sql::{BLOCK_FUNCTION, CHANGING_BLOCK_FUNCTION};

use crate::variant::printed_column;
use crate::{ColumnSpec, SessionFormats, StatementTime, column_type, held, ltz, value_at};

/// Runs functions whose body is a block.
pub trait BlockFunctions: Send + Sync + std::fmt::Debug {
    /// What `function` returns for each of `rows`, its arguments. It is the text that the
    /// call has. The values are of the type that the call names.
    ///
    /// # Errors
    /// Those of the block.
    fn call(&self, function: &str, rows: Vec<Vec<Value>>) -> SfResult<Vec<Value>>;
}

pub(crate) fn register(
    ctx: &SessionContext,
    blocks: &Arc<dyn BlockFunctions>,
    time: &StatementTime,
) -> SfResult<()> {
    let zone = ltz::zone(&time.time_zone).map_err(|e| crate::engine_error(&e))?;
    for name in NAMES {
        ctx.register_udf(ScalarUDF::from(BlockFunction {
            name,
            blocks: Arc::clone(blocks),
            zone,
            formats: time.formats.clone(),
            signature: Signature::variadic_any(Volatility::Volatile),
        }));
    }
    Ok(())
}

const NAMES: [&str; 2] = [BLOCK_FUNCTION, CHANGING_BLOCK_FUNCTION];

pub(crate) fn is_ours(name: &str) -> bool {
    NAMES.contains(&name)
}

#[derive(Debug)]
struct BlockFunction {
    name: &'static str,
    blocks: Arc<dyn BlockFunctions>,
    zone: Tz,
    formats: SessionFormats,
    signature: Signature,
}

impl PartialEq for BlockFunction {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name && Arc::ptr_eq(&self.blocks, &other.blocks)
    }
}

impl Eq for BlockFunction {}

impl Hash for BlockFunction {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.name.hash(state);
    }
}

fn failed(error: SfError) -> DataFusionError {
    DataFusionError::External(Box::new(error))
}

/// The type that the second argument names.
fn returned(arg: Option<&ScalarValue>) -> Result<SfType> {
    let Some(Some(name)) = arg.and_then(ScalarValue::try_as_str) else {
        return internal_err!("{BLOCK_FUNCTION} takes the name of a type");
    };
    snowmock_sql::type_of(name).map_err(failed)
}

impl ScalarUDFImpl for BlockFunction {
    fn name(&self) -> &'static str {
        self.name
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        internal_err!("the type of {BLOCK_FUNCTION} is one of its arguments")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let ty = returned(args.scalar_arguments.get(1).copied().flatten())?;
        let ty = column_type(ty).map_err(failed)?;
        Ok(Arc::new(Field::new(BLOCK_FUNCTION, ty, true)))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let [
            ColumnarValue::Scalar(function),
            ColumnarValue::Scalar(ty),
            given @ ..,
        ] = args.args.as_slice()
        else {
            return internal_err!("{BLOCK_FUNCTION} takes a constant function and type");
        };
        let ty = returned(Some(ty))?;
        let Some(Some(function)) = function.try_as_str() else {
            return internal_err!("{BLOCK_FUNCTION} takes the text of a function");
        };
        let columns = given
            .iter()
            .map(|arg| {
                let column = arg.to_array(args.number_rows)?;
                printed_column(&column, &self.formats, self.zone).map_err(failed)
            })
            .collect::<Result<Vec<_>>>()?;
        let rows = (0..args.number_rows).map(|row| {
            let columns = columns.iter();
            columns.map(|c| value_at(c, row, self.zone)).collect()
        });
        let rows = rows.collect::<SfResult<Vec<Vec<Value>>>>();
        let rows = rows.map_err(failed)?;
        // It can take long, and the engine has few threads: others go on meanwhile.
        let values = tokio::task::block_in_place(|| self.blocks.call(function, rows));
        let values = values.map_err(failed)?;
        if values.len() != args.number_rows {
            return exec_err!("{BLOCK_FUNCTION} gave {} values", values.len());
        }
        let column = ColumnSpec {
            id: 0,
            name: BLOCK_FUNCTION.to_string(),
            ty,
            nullable: true,
            fill: None,
        };
        let column = held::array(&column, values.iter()).map_err(failed)?;
        Ok(ColumnarValue::Array(column))
    }
}
