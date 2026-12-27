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
/// What a call needs to know of the arguments, see [`Parameter`].
pub const PARAMETERS: &str = "snowmock.parameters";
/// The return type as `SfType` prints it, or `TABLE (A NUMBER)`.
pub const RETURNS: &str = "snowmock.returns";
/// The columns of a table function, in the form of [`PARAMETERS`].
pub const COLUMNS: &str = "snowmock.columns_returned";
/// The language; without it SQL.
pub const LANGUAGE: &str = "snowmock.language";
/// The body, without its quotes.
pub const BODY: &str = "snowmock.body";
/// `OWNER`, `CALLER` or `RESTRICTED CALLER`, as `EXECUTE AS` says; without it `OWNER`.
pub const EXECUTE_AS: &str = "snowmock.execute_as";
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
/// The first clause that none of these facts is kept of, so that `GET_DDL`
/// would leave it out; empty when there is none. An older version kept no
/// answer.
pub const UNWRITTEN: &str = "snowmock.unwritten";

/// An argument of a function or procedure as its `CREATE` statement has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parameter {
    /// The name, canonical.
    pub name: String,
    /// The type as written, with its length or precision.
    pub ty: String,
    /// The expression after `DEFAULT`.
    pub default: Option<String>,
}

/// Between two parameters, and between the parts of one.
const NEXT: char = '\u{1e}';
const PART: char = '\u{1f}';

/// The text that is stored as [`PARAMETERS`].
#[must_use]
pub fn parameters_text(parameters: &[Parameter]) -> String {
    let texts = parameters.iter().map(|p| {
        let default = p.default.iter().map(|d| format!("{PART}{d}"));
        format!("{}{PART}{}{}", p.name, p.ty, default.collect::<String>())
    });
    texts.collect::<Vec<_>>().join(&NEXT.to_string())
}

/// The parameters that [`parameters_text`] wrote.
#[must_use]
pub fn parameters(text: &str) -> Vec<Parameter> {
    let texts = text.split(NEXT).filter(|p| !p.is_empty());
    texts
        .map(|p| {
            let mut parts = p.splitn(3, PART).map(str::to_string);
            Parameter {
                name: parts.next().unwrap_or_default(),
                ty: parts.next().unwrap_or_default(),
                default: parts.next(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parameters_are_read_as_they_were_written() {
        let one = |name: &str, ty: &str, default: Option<&str>| Parameter {
            name: name.into(),
            ty: ty.into(),
            default: default.map(str::to_string),
        };
        for list in [
            vec![],
            vec![one("A", "NUMBER(4,1)", None)],
            vec![
                one("a, b", "INT", Some("''")),
                one("C", "ARRAY", Some("[1, 2]")),
            ],
        ] {
            assert_eq!(parameters(&parameters_text(&list)), list);
        }
    }
}
