//! Foundation types shared by every snowmock crate.
//!
//! This crate has no async code, no I/O and no `DataFusion` dependency, so it
//! compiles quickly and can be used from every layer.
//!
//! - [`clock`]: the only source of time in snowmock (real or virtual).
//! - [`error`]: Snowflake-style errors with error codes and SQLSTATEs.
//! - [`ident`]: Snowflake identifier rules (unquoted names are upper-cased).

pub mod clock;
pub mod error;
pub mod ident;

pub use clock::{Clock, SystemClock, Timestamp, VirtualClock};
pub use error::{SfError, SfResult};
pub use ident::Ident;
