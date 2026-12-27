//! The type of an expression, without the names that the engine writes on the
//! way to it.
//!
//! `Expr::get_type` of a function call also writes the name of every call
//! inside it. Asked at each node of a chain such as `a + b + …`, that took
//! time with the cube of its length (#868). A call of fixed-point arithmetic
//! says its type itself, so it is read from there.
//!
//! And whether a type is one of a `BINARY` ([`IsBytes`]).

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
