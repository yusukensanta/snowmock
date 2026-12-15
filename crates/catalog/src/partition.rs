//! A table's micro-partitions as the catalog records them (issue #61).
//!
//! A table version is the ordered list of its partitions. Each partition is an
//! immutable file written by `snowmock-storage`; the catalog keeps its path,
//! size and per-column statistics, the metadata Snowflake's cloud services
//! layer uses to plan queries (and, in a later issue, to prune partitions and
//! answer `COUNT(*)` / MIN / MAX without reading data).

use serde::{Deserialize, Serialize};
use snowmock_core::Timestamp;

/// Statistics of one column in one partition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnStats {
    /// The table column's id ([`crate::ColumnDef::id`]); 0 in partitions
    /// written before ids existed, which are matched by name.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub id: u32,
    /// Column name.
    pub name: String,
    /// Smallest non-NULL value, rendered as text.
    pub min: Option<String>,
    /// Largest non-NULL value, rendered as text.
    pub max: Option<String>,
    /// Number of NULLs.
    pub null_count: u64,
}

#[allow(clippy::trivially_copy_pass_by_ref)] // serde's signature
fn is_zero(id: &u32) -> bool {
    *id == 0
}

/// One micro-partition of a table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartitionMeta {
    /// Object path in the partition store.
    pub path: String,
    /// Rows in the partition.
    pub row_count: u64,
    /// File size in bytes.
    pub bytes: u64,
    /// When it was written.
    pub created_on: Timestamp,
    /// Per-column statistics, in column order.
    pub columns: Vec<ColumnStats>,
}
