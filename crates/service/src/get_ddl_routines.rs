//! `GET_DDL` of functions and procedures, in Snowflake's form as recorded on
//! 2026-12-27.

use std::fmt::Write as _;

use snowmock_catalog::{CatalogObject, ObjectKey, routine};
use snowmock_core::types::MAX_VARCHAR_LENGTH;
use snowmock_core::{SfError, SfResult, SfType};
use snowmock_sql::{
    ddl_default, quoted_comment, routine_reference, type_of, unwritten_routine_clause,
};

use crate::catalog_exec::CatalogExec;
use crate::get_ddl::{list, names, quoted};

impl CatalogExec<'_> {
    /// `GET_DDL` of a function or procedure, named with its argument types.
    pub(crate) fn routine_ddl_of(&self, kind: &str, name: &str, full: bool) -> SfResult<String> {
        // Also without the types, and for one of the other kind (recorded
        // 2026-12-27).
        let missing = || {
            SfError::new(
                "002001",
                "02000",
                format!(
                    "SQL compilation error:\nObject '{name}' does not exist or not authorized."
                ),
            )
        };
        let (name, signature) = routine_reference(name).ok_or_else(missing)?;
        let (database, schema, name) = self.resolve_table(&name, "GET_DDL")?;
        let found = self.store.object(&ObjectKey {
            kind: kind.to_string(),
            database: Some(database),
            schema: Some(schema),
            name,
            signature,
        })?;
        routine_ddl(&found.ok_or_else(missing)?, full)
    }
}

/// A type of an argument or of what is returned, as written in the text.
pub(crate) fn routine_type(written: &str) -> String {
    let Ok(ty) = type_of(written) else {
        return written.to_ascii_uppercase();
    };
    // Without a length it stays without one.
    let bare = !written.contains('(');
    match ty {
        SfType::Varchar { length } if bare && length >= MAX_VARCHAR_LENGTH => "VARCHAR".into(),
        SfType::Binary { .. } if bare => "BINARY".into(),
        ty => ty.to_string(),
    }
}

/// `SNOWMOCK-0001`: what the text of a routine of `kind` would leave out.
fn left_out(kind: &str, what: &str) -> SfError {
    let kind = kind.to_ascii_lowercase();
    SfError::not_supported(format!("GET_DDL of a {kind} with {what}"))
}

/// Refuses a routine whose text would leave something out.
fn check_written(object: &CatalogObject, language: &str) -> SfResult<()> {
    let fact = |name: &str| object.properties.get(name).map(String::as_str);
    let kind = object.key.kind.as_str();
    let refused = |what: &str| Err(left_out(kind, what));
    if !matches!(language, "SQL" | "JAVASCRIPT" | "PYTHON") {
        return refused(&format!("LANGUAGE {language}"));
    }
    for modifier in fact("MODIFIERS").unwrap_or_default().split_whitespace() {
        match modifier {
            // `TEMPORARY` isn't written (recorded 2026-12-27).
            "SECURE" | "TEMPORARY" | "TEMP" => {}
            other => return refused(other),
        }
    }
    let set = object
        .properties
        .keys()
        .find(|k| *k != "MODIFIERS" && !k.starts_with("snowmock."));
    if let Some(set) = set {
        return refused(set);
    }
    let unwritten = match fact(routine::UNWRITTEN) {
        Some(clause) => Some(clause.to_string()).filter(|c| !c.is_empty()),
        None => unwritten_routine_clause(object.definition.as_deref().unwrap_or_default()),
    };
    if let Some(clause) = unwritten {
        return refused(&clause);
    }
    Ok(())
}

/// The text of a function or procedure.
pub(crate) fn routine_ddl(object: &CatalogObject, full: bool) -> SfResult<String> {
    let key = &object.key;
    let kind = key.kind.as_str();
    let fact = |name: &str| object.properties.get(name).map(String::as_str);
    let language = object
        .subtype
        .as_deref()
        .or_else(|| fact(routine::LANGUAGE))
        .unwrap_or("SQL");
    check_written(object, language)?;
    let secure = fact("MODIFIERS")
        .filter(|m| m.split_whitespace().any(|m| m == "SECURE"))
        .map_or("", |_| "SECURE ");
    let (Some(parameters), Some(returns), Some(body)) = (
        fact(routine::PARAMETERS),
        fact(routine::RETURNS),
        fact(routine::BODY),
    ) else {
        return Err(left_out(kind, "no facts kept, as an older version made it"));
    };
    let name = match (full, &key.database, &key.schema) {
        (true, Some(d), Some(s)) => names(&[d, s, &key.name]),
        _ => quoted(&[&key.name]),
    };
    let parameters: Vec<String> = routine::parameters(parameters)
        .iter()
        .map(|p| {
            let default = p.default.iter().map(|d| {
                let d = ddl_default(d);
                format!(" DEFAULT {d}")
            });
            let ty = routine_type(&p.ty);
            format!("{} {ty}{}", quoted(&[&p.name]), default.collect::<String>())
        })
        .collect();
    let returns = if returns.starts_with("TABLE ") {
        let columns: Vec<String> = routine::parameters(fact(routine::COLUMNS).unwrap_or_default())
            .iter()
            .map(|c| format!("{} {}", quoted(&[&c.name]), routine_type(&c.ty)))
            .collect();
        format!("TABLE ({})", columns.join(", "))
    } else {
        // The catalog has a string without a length with its longest one.
        match returns {
            "VARCHAR(134217728)" => "VARCHAR".to_string(),
            "BINARY(8388608)" => "BINARY".to_string(),
            other => other.to_string(),
        }
    };
    let mut out = format!(
        "CREATE OR REPLACE {secure}{kind} {name}({})\nRETURNS {returns}\nLANGUAGE {language}\n",
        parameters.join(", ")
    );
    if fact(routine::NULL_CALL) == Some("FALSE") {
        out.push_str("STRICT\n");
    }
    if fact(routine::VOLATILITY) == Some("IMMUTABLE") {
        out.push_str("IMMUTABLE\n");
    }
    // No line break follows it (recorded).
    if fact(routine::MEMOIZABLE) == Some("TRUE") {
        out.push_str("MEMOIZABLE ");
    }
    if let Some(version) = fact(routine::RUNTIME_VERSION) {
        let _ = writeln!(out, "RUNTIME_VERSION = {}", quoted_comment(version));
    }
    if let Some(packages) = fact(routine::PACKAGES) {
        let Some(packages) = list(packages) else {
            return Err(left_out(kind, "a quote in PACKAGES"));
        };
        out.push_str("ARTIFACT_REPOSITORY = snowflake.snowpark.pypi_shared_repository\n");
        let _ = writeln!(out, "PACKAGES = {}", packages.replace("', '", "','"));
    }
    if let Some(handler) = fact(routine::HANDLER) {
        let _ = writeln!(out, "HANDLER = {}", quoted_comment(handler));
    }
    if let Some(comment) = object.comment.as_deref().filter(|c| !c.is_empty()) {
        let _ = writeln!(out, "COMMENT={}", quoted_comment(comment));
    }
    if kind == "PROCEDURE" {
        let rights = fact(routine::EXECUTE_AS).unwrap_or("OWNER");
        let _ = writeln!(out, "EXECUTE AS {rights}");
    }
    let body = body.replace('\\', "\\\\").replace('\'', "''");
    let _ = write!(out, "AS '{body}';");
    Ok(out)
}
