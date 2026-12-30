//! What the context functions answer: values of the session, not of the data.

use std::collections::BTreeSet;

use snowmock_catalog::MetadataStore;
use snowmock_core::{SfError, SfResult, Value};
use snowmock_governance::roles;
use snowmock_sql::{ContextFunction, SecondaryRoles};

use crate::{Session, SessionContext, grant_exec, txn};

/// The region, organization and account that snowmock says it is.
const DEPLOYMENT: &str = "SNOWMOCK";

/// Those that came with #656 are `VARCHAR` of the longest length, as recorded.
/// The older ones report the length of their value.
pub(crate) fn has_long_type(f: ContextFunction) -> bool {
    use ContextFunction as F;
    matches!(
        f,
        F::Region
            | F::AccountName
            | F::OrganizationName
            | F::Client
            | F::IpAddress
            | F::Statement
            | F::Transaction
            | F::LastTransaction
            | F::AvailableRoles
            | F::Schemas
            | F::RoleType
            | F::InvokerRole
            | F::ClientVersionInfo
    )
}

/// What the functions read of a session, beside its context.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Facts<'a> {
    pub id: u64,
    pub account: &'a str,
    pub client: Option<&'a str>,
    pub ip_address: Option<&'a str>,
    pub statement: &'a str,
    pub txn: &'a txn::Transaction,
}

/// The [`Facts`] of a `Session`, borrowing those fields only.
macro_rules! facts {
    ($session:expr) => {
        $crate::context::Facts {
            id: $session.id,
            account: &$session.account,
            client: $session.client.as_deref(),
            ip_address: $session.ip_address.as_deref(),
            statement: &$session.statement,
            txn: &$session.txn,
        }
    };
}
pub(crate) use facts;

pub(crate) fn of_session(
    s: &Session,
    catalog: &dyn MetadataStore,
    f: ContextFunction,
) -> SfResult<Value> {
    value(facts!(s), &s.context, catalog, f)
}

pub(crate) fn value(
    s: Facts<'_>,
    context: &SessionContext,
    catalog: &dyn MetadataStore,
    f: ContextFunction,
) -> SfResult<Value> {
    let text = |v: &str| Value::Text(v.to_string());
    let opt = |v: &Option<String>| v.as_deref().map_or(Value::Null, text);
    let id = |v: Option<i64>| v.map_or(Value::Null, |id| text(&id.to_string()));
    Ok(match f {
        ContextFunction::SecondaryRoles => {
            let (active, requested) = match &context.secondary_roles {
                SecondaryRoles::All => {
                    let mut granted = grant_exec::roles_of(catalog, &context.user)?;
                    granted.retain(|r| *r != context.role);
                    (granted, "ALL".to_string())
                }
                SecondaryRoles::None => (Vec::new(), String::new()),
                // In the order recorded for two roles.
                SecondaryRoles::List(names) => {
                    (names.iter().rev().cloned().collect(), names.join(","))
                }
            };
            let json = |v: &str| serde_json::Value::from(v).to_string();
            text(&format!(
                r#"{{"roles":{},"value":{}}}"#,
                json(&active.join(",")),
                json(&requested)
            ))
        }
        ContextFunction::Version => text(env!("CARGO_PKG_VERSION")),
        ContextFunction::Account | ContextFunction::AccountName => text(s.account),
        ContextFunction::User => text(&context.user),
        ContextFunction::Role | ContextFunction::InvokerRole => text(&context.role),
        ContextFunction::Warehouse => opt(&context.warehouse),
        ContextFunction::Database => opt(&context.database),
        ContextFunction::Schema => opt(&context.schema),
        ContextFunction::Session => text(&s.id.to_string()),
        ContextFunction::Region | ContextFunction::OrganizationName => text(DEPLOYMENT),
        ContextFunction::Client => s.client.map_or(Value::Null, text),
        // A session that did not come over the network is on this machine.
        ContextFunction::IpAddress => text(s.ip_address.unwrap_or("127.0.0.1")),
        ContextFunction::Statement => text(s.statement),
        ContextFunction::Transaction => id(s.txn.current()),
        ContextFunction::LastTransaction => id(s.txn.last()),
        ContextFunction::RoleType => text("ROLE"),
        // No client is named, so every version of each counts as supported.
        ContextFunction::ClientVersionInfo => text("[]"),
        ContextFunction::AvailableRoles => {
            let mut granted = grant_exec::roles_of(catalog, &context.user)?;
            granted.push(context.role.clone());
            let names: Vec<String> = with_their_roles(catalog, granted)?
                .iter()
                .map(|name| serde_json::Value::from(name.as_str()).to_string())
                .collect();
            text(&format!("[ {} ]", names.join(", ")))
        }
        ContextFunction::Schemas => text(&search_path(context, catalog)?),
    })
}

/// `IS_ROLE_IN_SESSION`: whether the current role or, when they are on, a
/// secondary role is `name` or has it. `name` is read as an identifier: in
/// double quotes as written, and in any case otherwise.
pub(crate) fn role_in_session(
    context: &SessionContext,
    catalog: &dyn MetadataStore,
    name: &str,
) -> SfResult<bool> {
    let name = match name.strip_prefix('"').and_then(|n| n.strip_suffix('"')) {
        Some(quoted) => quoted.replace("\"\"", "\""),
        None => name.to_uppercase(),
    };
    Ok(roles_in_use(context, catalog)?.contains(&name))
}

pub(crate) fn roles_in_use(
    context: &SessionContext,
    catalog: &dyn MetadataStore,
) -> SfResult<BTreeSet<String>> {
    let mut active = vec![context.role.clone()];
    match &context.secondary_roles {
        SecondaryRoles::All => active.extend(grant_exec::roles_of(catalog, &context.user)?),
        SecondaryRoles::None => {}
        SecondaryRoles::List(names) => active.extend(names.iter().cloned()),
    }
    with_their_roles(catalog, active)
}

/// `roles`, the roles below them, and `PUBLIC`, which every user has.
fn with_their_roles(
    catalog: &dyn MetadataStore,
    mut names: Vec<String>,
) -> SfResult<BTreeSet<String>> {
    names.push("PUBLIC".to_string());
    let grants = catalog.grants()?;
    let edges = grant_exec::role_grants(&grants);
    let starts = names.iter().map(String::as_str).collect();
    let mut all: BTreeSet<String> = roles::reached(&edges, &starts)
        .into_iter()
        .map(|(child, _)| child.to_string())
        .collect();
    all.extend(names);
    Ok(all)
}

/// `CURRENT_SCHEMAS`: the current schema and the database's `PUBLIC`, those of
/// them that exist. Snowflake's `SEARCH_PATH` is not supported, so this is its
/// default.
pub(crate) fn search_path(
    context: &SessionContext,
    catalog: &dyn MetadataStore,
) -> SfResult<String> {
    let Some(database) = &context.database else {
        return Ok("[]".to_string());
    };
    let mut schemas: Vec<&str> = context.schema.iter().map(String::as_str).collect();
    if !schemas.contains(&"PUBLIC") {
        schemas.push("PUBLIC");
    }
    let mut found = Vec::new();
    for schema in schemas {
        // `INFORMATION_SCHEMA` is in every database, without being stored.
        if schema != "INFORMATION_SCHEMA" && catalog.schema(database, schema)?.is_none() {
            continue;
        }
        // How Snowflake writes a database that needs quotes is not recorded, and it
        // writes a backslash in a way that is no JSON.
        if !plain(database) || schema.contains(|c: char| c == '\\' || c.is_control()) {
            return Err(SfError::not_supported(
                "CURRENT_SCHEMAS with a quoted database name, or a backslash or control character \
                 in a schema name",
            ));
        }
        // Recorded 2026-12-27: a quote in the name isn't doubled.
        let schema = if plain(schema) {
            schema.to_string()
        } else {
            format!(r#"\"{}\""#, schema.replace('"', r#"\""#))
        };
        found.push(format!(r#""{database}.{schema}""#));
    }
    Ok(format!("[{}]", found.join(", ")))
}

/// Whether a name is one that needs no quotes.
fn plain(name: &str) -> bool {
    name.chars()
        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_' || c == '$')
}

/// The text of a statement as `CURRENT_STATEMENT` has it: without the blanks
/// and comments before it.
pub(crate) fn statement_text(mut sql: &str) -> &str {
    loop {
        sql = sql.trim_start();
        let rest = if sql.starts_with("--") || sql.starts_with("//") {
            sql.split_once('\n').map(|(_, rest)| rest)
        } else if let Some(comment) = sql.strip_prefix("/*") {
            comment.split_once("*/").map(|(_, rest)| rest)
        } else {
            None
        };
        match rest {
            Some(rest) => sql = rest,
            None => return sql,
        }
    }
}
