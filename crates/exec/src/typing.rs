//! The type of an expression, without the names that the engine writes on the
//! way to it.
//!
//! `Expr::get_type` of a function call also writes the name of every call
//! inside it. Asked at each node of a chain such as `a + b + …`, that took
//! time with the cube of its length (#868). A call of fixed-point arithmetic
//! says its type itself, so it is read from there.
//!
//! And whether a type is one of a `BINARY` ([`IsBytes`]), and which types a
//! statement can't name ([`Refused`]).

use std::sync::Arc;

use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::ExprSchema;
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::planner::TypePlanner;
use datafusion::logical_expr::sqlparser::ast::{self, TimezoneInfo};
use datafusion::logical_expr::{Expr, ExprSchemable};
use snowmock_core::SfError;

use crate::arith;
use crate::instants::ntz_type;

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

pub(crate) trait IsBytes {
    /// Whether the engine holds a `BINARY` as this type. Use it in place of
    /// `is_binary`, which clippy forbids: that one takes bytes of a fixed size
    /// for a `BINARY` too, and they are to be a timestamp (ADR 0016).
    fn is_bytes(&self) -> bool;
}

impl IsBytes for DataType {
    fn is_bytes(&self) -> bool {
        matches!(self, Self::Binary | Self::LargeBinary | Self::BinaryView)
    }
}

/// Refuses the type `UUID`, wherever the engine reads its name. It would hold one
/// as 16 bytes, which are to be a timestamp (ADR 0016), and make one of a
/// `BINARY`, which Snowflake doesn't (recorded 2026-12-27).
#[derive(Debug)]
pub(crate) struct Refused;

impl TypePlanner for Refused {
    fn plan_type_field(&self, sql_type: &ast::DataType) -> Result<Option<FieldRef>> {
        match sql_type {
            ast::DataType::Uuid => Err(DataFusionError::External(Box::new(
                SfError::not_supported("the type UUID"),
            ))),
            // Not the one that the engine would count in 64 bits.
            ast::DataType::Timestamp(_, TimezoneInfo::None | TimezoneInfo::WithoutTimeZone) => {
                Ok(Some(Arc::new(Field::new("", ntz_type(), true))))
            }
            _ => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_of_a_fixed_size_are_no_binary() {
        for ty in [
            DataType::Binary,
            DataType::LargeBinary,
            DataType::BinaryView,
        ] {
            assert!(ty.is_bytes(), "{ty}");
        }
        for ty in [
            DataType::FixedSizeBinary(16),
            DataType::FixedSizeBinary(17),
            DataType::Utf8,
        ] {
            assert!(!ty.is_bytes(), "{ty}");
        }
    }
}
