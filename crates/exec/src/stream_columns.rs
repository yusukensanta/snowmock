//! The columns that a stream has beside those of its table (ADR 0020). No
//! partition holds them: they have ids that no column of a table gets, and
//! [`values`] makes what a scan reads.

use std::fmt::Write as _;
use std::sync::Arc;

use arrow::array::{ArrayRef, BooleanArray, StringArray};
use sha1::{Digest, Sha1};
use snowmock_core::SfType;
use snowmock_core::types::LONGEST_VARCHAR;

use crate::ColumnSpec;

const ACTION: u32 = u32::MAX - 1;
const IS_UPDATE: u32 = u32::MAX - 2;
const ROW_ID: u32 = u32::MAX - 3;

/// The columns, in the order and with the types that Snowflake gives them
/// (recorded 2026-12-31).
#[must_use]
pub fn stream_columns() -> [ColumnSpec; 3] {
    let text = SfType::Varchar {
        length: LONGEST_VARCHAR,
    };
    [
        (ACTION, "METADATA$ACTION", text, false),
        (IS_UPDATE, "METADATA$ISUPDATE", SfType::Boolean, false),
        (ROW_ID, "METADATA$ROW_ID", text, true),
    ]
    .map(|(id, name, ty, nullable)| ColumnSpec {
        id,
        name: name.to_string(),
        ty,
        nullable,
        fill: None,
    })
}

/// The values of the column `id` for `rows` rows of the partition `path`, of
/// which the first is at `place` in it. `None` for a column of a table.
///
/// A row is named by the partition that it was added with and its place there,
/// so it has one `METADATA$ROW_ID` in every stream and at every read. It isn't
/// Snowflake's value, but has its form.
pub(crate) fn values(id: u32, path: &str, place: i64, rows: usize) -> Option<ArrayRef> {
    Some(match id {
        ACTION => Arc::new(StringArray::from(vec!["INSERT"; rows])),
        IS_UPDATE => Arc::new(BooleanArray::from(vec![false; rows])),
        ROW_ID => {
            let row_id = |place: i64| {
                let mut hash = Sha1::new();
                hash.update(path);
                hash.update(place.to_le_bytes());
                let mut text = String::with_capacity(40);
                for byte in hash.finalize() {
                    let _ = write!(text, "{byte:02x}");
                }
                text
            };
            let ids = (place..).take(rows).map(row_id);
            Arc::new(StringArray::from_iter_values(ids))
        }
        _ => return None,
    })
}
