//! Object names as written in SQL, in canonical form.

use snowmock_core::{Ident, SfError, SfResult};
use sqlparser::ast::{ObjectName, ObjectNamePart};

/// A possibly qualified object name: `t`, `s.t` or `db.s.t`, each part canonical.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjName(pub Vec<String>);

impl ObjName {
    /// The last part (the object's own name).
    #[must_use]
    pub fn last(&self) -> &str {
        self.0.last().map_or("", String::as_str)
    }
}

impl std::fmt::Display for ObjName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0.join("."))
    }
}

/// Canonical form of one identifier: quoted keeps its case, unquoted is upper-cased.
pub(crate) fn canon(ident: &sqlparser::ast::Ident) -> String {
    match ident.quote_style {
        Some('"') => Ident::normalize(&format!("\"{}\"", ident.value.replace('"', "\"\""))),
        _ => Ident::normalize(&ident.value),
    }
    .as_str()
    .to_string()
}

/// Converts a parsed name with at most `max_parts` parts.
pub(crate) fn obj_name(name: &ObjectName, max_parts: usize) -> SfResult<ObjName> {
    let parts = name
        .0
        .iter()
        .map(|p| match p {
            ObjectNamePart::Identifier(i) => Ok(canon(i)),
            ObjectNamePart::Function(_) => Err(SfError::not_supported(format!("name '{name}'"))),
        })
        .collect::<SfResult<Vec<_>>>()?;
    if parts.is_empty() || parts.len() > max_parts {
        return Err(SfError::new(
            "002003",
            "02000",
            format!("SQL compilation error:\nInvalid object name '{name}'."),
        ));
    }
    Ok(ObjName(parts))
}
