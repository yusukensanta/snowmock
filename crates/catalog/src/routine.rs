//! Functions and procedures: what `INFORMATION_SCHEMA` says about one.
//!
//! snowmock stores a function or a procedure as a generic object, with its
//! text as written. `snowmock-sql` also takes these facts out of the text when
//! it reads the `CREATE` statement. Their keys are in lower case, so no
//! statement can set them.

/// The arguments with their names, `(X NUMBER, Y VARCHAR)`.
pub const ARGUMENTS: &str = "snowmock.arguments";
/// The argument types as `SHOW FUNCTIONS` lists them, `(NUMBER, DEFAULT VARCHAR)`:
/// one whose argument has a default is marked.
pub const TYPES: &str = "snowmock.types";
/// The return type as `SfType` prints it, or `TABLE (A NUMBER)`.
pub const RETURNS: &str = "snowmock.returns";
/// The language; without it SQL.
pub const LANGUAGE: &str = "snowmock.language";
/// The body, without its quotes.
pub const BODY: &str = "snowmock.body";
/// `VOLATILE` or `IMMUTABLE`; without it `VOLATILE`.
pub const VOLATILITY: &str = "snowmock.volatility";
/// `FALSE` for `STRICT`: the function isn't called with a NULL.
pub const NULL_CALL: &str = "snowmock.null_call";
/// `TRUE` for `MEMOIZABLE`.
pub const MEMOIZABLE: &str = "snowmock.memoizable";
/// `HANDLER = '...'`.
pub const HANDLER: &str = "snowmock.handler";
/// `RUNTIME_VERSION = '...'`.
pub const RUNTIME_VERSION: &str = "snowmock.runtime_version";
/// `PACKAGES = ('...', ...)`, as written.
pub const PACKAGES: &str = "snowmock.packages";
