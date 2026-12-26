//! The type of an expression, without the names that the engine writes on the
//! way to it.
//!
//! `Expr::get_type` of a function call also writes the name of every call
//! inside it. Asked at each node of a chain such as `a + b + …`, that took
//! time with the cube of its length (#868). A call of fixed-point arithmetic
//! says its type itself, so it is read from there.

use arrow::datatypes::DataType;
use datafusion::common::ExprSchema;
use datafusion::error::Result;
use datafusion::logical_expr::{Expr, ExprSchemable};

use crate::arith;

pub(crate) trait TypeOf {
    /// As `get_type`.
    fn type_of(&self, schema: &dyn ExprSchema) -> Result<DataType>;
}

impl TypeOf for Expr {
    fn type_of(&self, schema: &dyn ExprSchema) -> Result<DataType> {
        match arith::fixed_type(self) {
            Some(ty) => Ok(ty),
            None => self.get_type(schema),
        }
    }
}
