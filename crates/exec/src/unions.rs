//! The length and scale of a `UNION`'s columns.
//!
//! A string or binary column's length, and a `TIME` or `TIMESTAMP_LTZ`
//! column's scale, ride in field metadata ([`crate::sized`], [`crate::now`]).
//! The engine builds a `UNION`'s fields from its branches by position and
//! keeps the metadata of only one of them, so the result would take one
//! branch's length or scale. Snowflake takes the longest length and the
//! largest scale of all the branches, in either order (recorded in #191):
//! `t2 UNION ALL t5` over `TIME(2)` and `TIME(5)` columns is `TIME(5)`.
//!
//! [`widest`] gives each `UNION` column the widest of its branches' types. A
//! branch without metadata counts as its type's default (`TIME(9)`, an
//! unsized `VARCHAR`), the type it is reported as on its own.

use std::collections::HashMap;
use std::sync::Arc;

use arrow::datatypes::Field;
use datafusion::common::DFSchema;
use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::error::Result;
use datafusion::logical_expr::{LogicalPlan, Union};
use snowmock_core::SfType;

use crate::{now, sized};

/// `plan` with each `UNION`'s columns as wide as its widest branch. Parents
/// rebuild their schemas from their inputs, so the types reach the result.
pub(crate) fn widest(plan: LogicalPlan) -> Result<LogicalPlan> {
    if !plan.exists(|node| Ok(matches!(node, LogicalPlan::Union(_))))? {
        return Ok(plan);
    }
    plan.transform_up(|node| {
        Ok(Transformed::yes(match node.recompute_schema()? {
            LogicalPlan::Union(union) => LogicalPlan::Union(widened(union)?),
            other => other,
        }))
    })
    .map(|t| t.data)
}

/// `union` with each column's metadata set to its widest branch's.
fn widened(union: Union) -> Result<Union> {
    let fields = union
        .schema
        .iter()
        .enumerate()
        .map(|(i, (qualifier, field))| {
            let widths: Option<Vec<_>> = union
                .inputs
                .iter()
                .map(|input| width(input.schema().field(i)))
                .collect();
            let mut metadata = field.metadata().clone();
            if let Some((key, value)) = widths.and_then(|w| widest_of(&w)) {
                metadata.insert(key.to_string(), value.to_string());
            }
            (
                qualifier.cloned(),
                Arc::new(field.as_ref().clone().with_metadata(metadata)),
            )
        })
        .collect();
    let schema = DFSchema::new_with_metadata(fields, union.schema.metadata().clone())?;
    Ok(Union {
        inputs: union.inputs,
        schema: Arc::new(schema),
    })
}

/// The metadata key and value giving `field`'s length or scale, as its type is
/// reported; `None` for a type with neither.
fn width(field: &Field) -> Option<(&'static str, u64)> {
    let ty = crate::sf_type_of(field.data_type()).ok()?;
    match sized::with_length(now::with_scale(ty, field), field) {
        SfType::Varchar { length } | SfType::Binary { length } => {
            Some((sized::LENGTH, u64::from(length)))
        }
        SfType::Time { scale } | SfType::TimestampLtz { scale } => {
            Some((now::SCALE, u64::from(scale)))
        }
        _ => None,
    }
}

/// The largest value, when every branch has one under the same key.
fn widest_of(widths: &[(&'static str, u64)]) -> Option<(&'static str, u64)> {
    let key = widths.first()?.0;
    widths
        .iter()
        .all(|(k, _)| *k == key)
        .then(|| widths.iter().map(|(_, v)| *v).max())
        .flatten()
        .map(|v| (key, v))
}

/// Field metadata recording a table column's declared length or scale, so
/// expressions and unions over it see the type it was declared with.
pub(crate) fn declared(ty: SfType) -> HashMap<String, String> {
    match ty {
        SfType::Varchar { length } | SfType::Binary { length } => {
            HashMap::from([(sized::LENGTH.to_string(), length.to_string())])
        }
        SfType::Time { scale } | SfType::TimestampLtz { scale } => {
            HashMap::from([(now::SCALE.to_string(), scale.to_string())])
        }
        _ => HashMap::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_widest_needs_one_key_for_every_branch() {
        assert_eq!(
            widest_of(&[(now::SCALE, 2), (now::SCALE, 5), (now::SCALE, 0)]),
            Some((now::SCALE, 5))
        );
        assert_eq!(widest_of(&[(now::SCALE, 2), (sized::LENGTH, 5)]), None);
        assert_eq!(widest_of(&[]), None);
    }
}
