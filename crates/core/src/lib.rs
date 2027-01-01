//! Foundation types shared by every snowmock crate.
//!
//! This crate has no async code, no I/O and no `DataFusion` dependency, so it
//! compiles quickly and can be used from every layer.
//!
//! - [`clock`]: the only source of time in snowmock (real or virtual).
//! - [`error`]: Snowflake-style errors with error codes and SQLSTATEs.
//! - [`ident`]: Snowflake identifier rules (unquoted names are upper-cased).
//! - [`types`] and [`value`]: Snowflake data types and single values.

pub mod cancel;
pub mod civil;
pub mod clock;
pub mod engine_locks;
pub mod error;
pub mod ident;
pub mod stack;
pub mod types;
pub mod value;

pub use cancel::Cancel;
pub use clock::{Clock, SystemClock, Timestamp, VirtualClock};
pub use error::{SfError, SfResult};
pub use ident::Ident;
pub use types::SfType;
pub use value::Value;
