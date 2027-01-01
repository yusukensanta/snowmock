//! A literal text of a year after 9999 as a timestamp.
//!
//! Snowflake reads one where it is a constant, and not from a column (recorded
//! 2027-01-01, #1600). Only a literal is marked here, with [`OWN_TEXT`], which
//! [`crate::detect`] reads with such a year. Another constant stays unread, and
//! so does a text that a session's input format reads.

use arrow::datatypes::DataType;
use datafusion::common::ScalarValue;
use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::error::Result;
use datafusion::logical_expr::{Cast, Expr, LogicalPlan, TryCast};

use crate::as_text;
use crate::detect;
use crate::instants::{Stamp, ltz_type, ntz_type};
use crate::session_formats::OWN_TEXT;
use crate::timestamp_tz;

/// `plan` with each such literal marked where it is cast to a timestamp that the
/// session has no input format for.
pub(super) fn mark(plan: LogicalPlan, session: &as_text::Rule) -> Result<LogicalPlan> {
    plan.transform_up_with_subqueries(|node| {
        super::map_named(node, |e| e.transform_up(|e| Ok(mark_cast(e, session))))
    })
    .map(|t| t.data)
}

fn mark_cast(mut expr: Expr, session: &as_text::Rule) -> Transformed<Expr> {
    let plain = |ty: &DataType| !session.reads_in_a_format(ty);
    let value = match &mut expr {
        Expr::Cast(Cast { expr, field }) | Expr::TryCast(TryCast { expr, field })
            if Stamp::of(field.data_type()).is_some() && plain(field.data_type()) =>
        {
            Some(expr.as_mut())
        }
        Expr::ScalarFunction(f) => {
            let to = match f.func.name() {
                "to_timestamp" => Some(ntz_type()),
                "snowmock_to_ltz" | "snowmock_try_to_ltz" => Some(ltz_type()),
                timestamp_tz::NAME => Some(timestamp_tz::struct_type()),
                _ => None,
            };
            f.args
                .first_mut()
                .filter(|_| to.is_some_and(|to| plain(&to)))
        }
        _ => None,
    };
    let changed = value.is_some_and(mark_literal);
    Transformed::new_transformed(expr, changed)
}

fn mark_literal(value: &mut Expr) -> bool {
    let Expr::Literal(
        ScalarValue::Utf8(Some(text))
        | ScalarValue::LargeUtf8(Some(text))
        | ScalarValue::Utf8View(Some(text)),
        _,
    ) = value
    else {
        return false;
    };
    let Some(read) = far_year(text) else {
        return false;
    };
    // An error would show the mark, so only what is read gets it.
    let marked = format!("{OWN_TEXT}{read}");
    if detect::timestamp(&marked).is_none() {
        return false;
    }
    *text = marked;
    true
}

/// `text` without the spaces before it, if it starts with a year after 9999.
/// Snowflake reads no such text with a space after it.
fn far_year(text: &str) -> Option<&str> {
    let read = text.trim_start();
    let (year, _) = read.split_once('-')?;
    let far = year.bytes().all(|b| b.is_ascii_digit()) && year.parse::<u64>().ok()? > 9999;
    (far && read.trim_end() == read).then_some(read)
}
