//! The values of an `INSERT … VALUES` that go to semi-structured columns.
//!
//! Snowflake gives each column of a `VALUES` list one type before it looks at
//! the table (recorded 2026-12-25): numbers beside strings make a number,
//! which a string has to be, and booleans beside numbers a boolean. A
//! `VARIANT` column then takes numbers and booleans and refuses strings, dates
//! and the like with `002023`; an `OBJECT` or `ARRAY` column refuses them all.
//!
//! The service writes each such value as `snowmock_cell(x, column, type,
//! table)`, and [`cells`] replaces the calls.

use datafusion::common::{DFSchema, ScalarValue};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::{Expr, ExprSchemable};
use datafusion::prelude::lit;
use snowmock_core::{SfError, SfType, Value};

use super::functions::{CELL, to_variant_call};
use super::mismatch;
use crate::{literal, now, sf_type_of, sized};

fn sf(e: SfError) -> DataFusionError {
    DataFusionError::External(Box::new(e))
}

/// `x`, the column's name, its type and the table's name, of a `snowmock_cell`.
fn parts(cell: &Expr) -> Option<(&Expr, &str, SfType, &str)> {
    let Expr::ScalarFunction(f) = cell else {
        return None;
    };
    let text = |e: &'_ Expr| match e {
        Expr::Literal(ScalarValue::Utf8(Some(t)), _) => Some(t.clone()),
        _ => None,
    };
    let [x, name, ty, table] = f.args.as_slice() else {
        return None;
    };
    if f.func.name() != CELL {
        return None;
    }
    let ty = match text(ty)?.as_str() {
        "OBJECT" => SfType::Object,
        "ARRAY" => SfType::Array,
        _ => SfType::Variant,
    };
    let (
        Expr::Literal(ScalarValue::Utf8(Some(name)), _),
        Expr::Literal(ScalarValue::Utf8(Some(table)), _),
    ) = (name, table)
    else {
        return None;
    };
    Some((x, name, ty, table))
}

/// The Snowflake type of `x`, with a string's length. `None` for a NULL.
fn type_of(x: &Expr, schema: &DFSchema) -> Result<Option<SfType>> {
    let field = x.to_field(schema)?.1;
    if field.data_type().is_null() {
        return Ok(None);
    }
    let ty = sized::with_length(
        now::with_scale(sf_type_of(field.data_type()).map_err(sf)?, &field),
        &field,
    );
    // A literal has its length only later (`crate::literal`).
    let length = match x {
        Expr::Literal(value, _) => literal::length(value).and_then(|n| u32::try_from(n).ok()),
        _ => None,
    };
    Ok(Some(match (ty, length, x) {
        (SfType::Varchar { .. }, Some(length), _) => SfType::Varchar { length },
        (_, _, Expr::Literal(ScalarValue::Int64(Some(n)), _)) => SfType::Number {
            precision: u8::try_from(n.unsigned_abs().to_string().len()).unwrap_or(38),
            scale: 0,
        },
        _ => ty,
    }))
}

/// `x`, a string beside numbers, as the number it has to be.
fn number(x: &Expr, table: &str, column: &str) -> Result<Expr> {
    let text = match x {
        Expr::Literal(value, _) => value.try_as_str().flatten(),
        _ => None,
    }
    .ok_or_else(|| {
        sf(SfError::not_supported(
            "a VALUES column of numbers and a string that is not a constant, for a VARIANT column",
        ))
    })?;
    let not_a_number = || {
        let error = crate::cast::numeric_not_recognized(text);
        sf(crate::assign::failed(table, column, error))
    };
    Ok(
        match Value::numeric_literal(text.trim()).ok_or_else(not_a_number)? {
            Value::Number { unscaled, scale } => lit(ScalarValue::Decimal128(
                Some(unscaled),
                38,
                i8::try_from(scale).unwrap_or_default(),
            )),
            Value::Float(v) => lit(v),
            _ => return Err(not_a_number()),
        },
    )
}

/// Replaces the `snowmock_cell`s of a `VALUES` list, column by column.
pub(super) fn cells(rows: &mut [Vec<Expr>], schema: &DFSchema) -> Result<bool> {
    let width = rows.first().map_or(0, Vec::len);
    let mut changed = false;
    for column in 0..width {
        let Some((name, to, table)) = rows
            .iter()
            .find_map(|row| row.get(column).and_then(parts))
            .map(|(_, name, to, table)| (name.to_string(), to, table.to_string()))
        else {
            continue;
        };
        let mut values = Vec::new();
        for row in rows.iter() {
            let x = row.get(column).and_then(parts).map(|(x, ..)| x.clone());
            let x = x.unwrap_or_else(|| lit(ScalarValue::Null));
            let ty = type_of(&x, schema)?;
            values.push((x, ty));
        }
        let types = || values.iter().filter_map(|(_, ty)| *ty);
        let is_number = |ty: SfType| matches!(ty, SfType::Number { .. } | SfType::Float);
        let numbers = types().any(is_number);
        let booleans = types().any(|ty| ty == SfType::Boolean);
        let refused = types()
            .filter(|ty| to != SfType::Variant || !(is_number(*ty) || *ty == SfType::Boolean))
            .filter(|ty| {
                !(numbers && to == SfType::Variant && matches!(ty, SfType::Varchar { .. }))
            })
            .max_by_key(|ty| match ty {
                SfType::Varchar { length } => *length,
                _ => u32::MAX,
            });
        if let Some(got) = refused {
            return Err(sf(mismatch(&name, to, &got.to_string())));
        }
        for (row, (x, ty)) in rows.iter_mut().zip(values) {
            let x = match ty {
                Some(SfType::Varchar { .. }) => number(&x, &table, &name)?,
                Some(ty) if booleans && is_number(ty) => x.not_eq(lit(0i64)),
                _ => x,
            };
            // Only NULLs are left for an OBJECT or ARRAY column.
            row[column] = to_variant_call(x);
        }
        changed = true;
    }
    Ok(changed)
}
