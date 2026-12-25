//! Runs `GRANT`, `REVOKE` and `SHOW GRANTS` (see `docs/internals/grants.md`).
//!
//! Grants are stored in the catalog and shown; nothing checks them, so any
//! role can do anything. This module resolves what a statement names, checks
//! that the object and the grantee exist and that the privilege is one of the
//! object's type, and builds the rows of `SHOW GRANTS`.

use std::collections::BTreeSet;

use snowmock_catalog::grant::{
    self, DATABASE, ROLE, SCHEMA, SHOW_FUTURE_GRANTS, SHOW_GRANTS_OF_ROLE, SHOW_GRANTS_ON,
    SHOW_GRANTS_TO_ROLE, TABLE, USAGE, USER,
};
use snowmock_catalog::object_types::{OBJECT_TYPES, ObjectType, Scope};
use snowmock_catalog::show::ShowResult;
use snowmock_catalog::{Grant, Grantee, ObjectKey, Securable, model::does_not_exist};
use snowmock_core::{Ident, SfError, SfResult, Timestamp, Value};
use snowmock_governance::{privileges, roles};
use snowmock_sql::grant::{self as sql, GrantType, Privileges, ShowGrantsOf, Target, What, Within};
use snowmock_sql::{Compiled, ObjName};
use snowmock_storage::stage::StageStore;

use crate::Mode;
use crate::catalog_exec::{CatalogExec, Output, SUCCESS};
use crate::stage_exec::{self, Transfer};
use crate::txn::Transaction;

/// The session's user and account.
#[derive(Clone, Copy)]
pub(crate) struct Who<'a> {
    pub user: &'a str,
    pub account: &'a str,
}

/// Runs or describes a statement: a grant statement here, any other where
/// statements about stages and the catalog run. `GRANT` and `REVOKE` change
/// the catalog, so they commit an open transaction first, like other DDL.
pub(crate) fn run(
    exec: &mut CatalogExec<'_>,
    compiled: Compiled,
    around: (&str, &StageStore, &Transaction),
    account: &str,
    mode: Mode,
) -> SfResult<(Output, Option<Transfer>)> {
    if !matches!(compiled, Compiled::Grant(_) | Compiled::ShowGrants(_)) {
        return stage_exec::run(exec, compiled, around, mode);
    }
    let who = Who {
        user: around.0,
        account,
    };
    if mode == Mode::Execute {
        stage_exec::transaction(exec, &compiled, around.2)?;
    }
    let output = match (compiled, mode) {
        (Compiled::Grant(statement), Mode::Execute) => exec.grant(&statement, who)?,
        (Compiled::ShowGrants(show), Mode::Execute) => exec.show_grants(&show, who)?,
        (Compiled::ShowGrants(show), Mode::Describe) => Output {
            rows: Vec::new(),
            ..exec.show_grants(&show, who)?
        },
        (_, Mode::Describe) => Output {
            rows: Vec::new(),
            ..Output::status(String::new())
        },
        (_, Mode::Execute) => return Err(SfError::internal("not a grant statement")),
    };
    Ok((output, None))
}

/// Object types that `ON <name>` without a type, and `ON TABLE <name>`, can
/// mean besides a table: Snowflake's tables of other kinds, and views.
const TABLE_LIKE: &[&str] = &[
    "VIEW",
    "MATERIALIZED VIEW",
    "DYNAMIC TABLE",
    "EXTERNAL TABLE",
    "ICEBERG TABLE",
    "EVENT TABLE",
    "HYBRID TABLE",
    "INTERACTIVE TABLE",
];

/// One identifier as Snowflake prints it in the `name` column: quoted when it
/// would not read back as written.
fn quoted(part: &str) -> String {
    Ident::normalize(&format!("\"{}\"", part.replace('"', "\"\""))).to_string()
}

fn qualified(parts: &[&str]) -> String {
    let quoted: Vec<String> = parts.iter().map(|p| quoted(p)).collect();
    quoted.join(".")
}

/// The `name` column for an object.
fn key_name(key: &ObjectKey) -> String {
    let mut parts: Vec<&str> = Vec::new();
    parts.extend(key.database.as_deref());
    parts.extend(key.schema.as_deref());
    parts.push(&key.name);
    qualified(&parts)
}

/// `FILE FORMAT` as `SHOW GRANTS` prints a type: `FILE_FORMAT`.
fn type_column(kind: &str) -> String {
    kind.replace(' ', "_")
}

fn flag(on: bool) -> Value {
    Value::text(if on { "true" } else { "false" })
}

fn grant_type_name(ty: GrantType) -> &'static str {
    match ty {
        GrantType::Database => DATABASE,
        GrantType::Schema => SCHEMA,
        GrantType::Table => TABLE,
        GrantType::Other(t) => t.name,
    }
}

/// The catalog kind future objects of a type will have.
fn future_kind(ty: GrantType) -> SfResult<&'static str> {
    match ty {
        GrantType::Database => Err(syntax("DATABASES can't be in a database or schema")),
        GrantType::Schema => Ok(SCHEMA),
        GrantType::Table => Ok(TABLE),
        GrantType::Other(t) if t.scope == Scope::Schema && !t.signature => Ok(t.storage_name()),
        GrantType::Other(t) => Err(SfError::not_supported(format!(
            "grants on all or future {}",
            t.plural.unwrap_or(t.name)
        ))),
    }
}

fn syntax(detail: &str) -> SfError {
    SfError::new(
        "001003",
        "42000",
        format!("SQL compilation error:\nsyntax error: {detail}"),
    )
}

/// A securable, with what the privilege lists need to know of it.
struct Resolved {
    on: Securable,
    /// The kind whose privileges apply.
    kind: String,
    /// An external stage: `ALL` means `USAGE`, not `READ` and `WRITE`.
    external: bool,
}

impl Resolved {
    fn object(key: ObjectKey) -> Self {
        Self {
            kind: key.kind.clone(),
            on: Securable::Object(key),
            external: false,
        }
    }
}

impl CatalogExec<'_> {
    fn role_exists(&self, name: &str) -> SfResult<bool> {
        Ok(roles::SYSTEM_ROLES.contains(&name)
            || self
                .store
                .object(&grant::account_key(ROLE, name))?
                .is_some())
    }

    fn require_role(&self, name: &str) -> SfResult<()> {
        if self.role_exists(name)? {
            Ok(())
        } else {
            Err(does_not_exist("Role", name))
        }
    }

    /// A user that is stored, or the one of this session: any name can log
    /// in, and the logged-in user is not a stored object.
    fn require_user(&self, name: &str, who: Who<'_>) -> SfResult<()> {
        if name == who.user
            || self
                .store
                .object(&grant::account_key(USER, name))?
                .is_some()
        {
            Ok(())
        } else {
            Err(does_not_exist("User", name))
        }
    }

    fn grantee(&self, to: &sql::Who, who: Who<'_>) -> SfResult<Grantee> {
        match to {
            sql::Who::Role(name) => {
                self.require_role(name)?;
                Ok(Grantee::Role(name.clone()))
            }
            sql::Who::User(name) => {
                self.require_user(name, who)?;
                Ok(Grantee::User(name.clone()))
            }
        }
    }

    /// `GRANT` and `REVOKE`.
    fn grant(&mut self, statement: &sql::Grant, who: Who<'_>) -> SfResult<Output> {
        let grantee = self.grantee(&statement.who, who)?;
        let pairs: Vec<(String, Securable)> = match &statement.what {
            What::Role(role) => {
                self.require_role(role)?;
                if !statement.revoke
                    && let Grantee::Role(parent) = &grantee
                {
                    self.check_hierarchy(role, parent)?;
                }
                vec![(USAGE.to_string(), Securable::role(role))]
            }
            What::Privileges { privileges, on } => {
                let mut pairs = Vec::new();
                for resolved in self.securables(on)? {
                    for privilege in privileges_of(privileges, &resolved)? {
                        pairs.push((privilege, resolved.on.clone()));
                    }
                }
                pairs
            }
        };
        if statement.revoke {
            self.revoke(&pairs, &grantee, statement.grant_option, statement.cascade)?;
        } else {
            for (privilege, on) in pairs {
                self.store.grant(Grant {
                    privilege,
                    on,
                    grantee: grantee.clone(),
                    grant_option: statement.grant_option,
                    granted_by: self.context.role.clone(),
                    created_on: self.now,
                })?;
            }
        }
        Ok(Output::status(SUCCESS))
    }

    /// A role can't be granted to itself or to a role below it.
    fn check_hierarchy(&self, child: &str, parent: &str) -> SfResult<()> {
        let grants = self.store.grants()?;
        let edges: Vec<(&str, &str)> = grants
            .iter()
            .filter_map(|g| match (&g.on, &g.grantee) {
                (Securable::Object(key), Grantee::Role(parent)) if key.kind == ROLE => {
                    Some((key.name.as_str(), parent.as_str()))
                }
                _ => None,
            })
            .collect();
        if roles::would_cycle(&edges, child, parent) {
            return Err(SfError::not_supported(format!(
                "GRANT ROLE {child} TO ROLE {parent} (the role would contain itself; Snowflake \
                 refuses this with an error that snowmock does not know)"
            )));
        }
        Ok(())
    }

    /// Takes privileges away. Without `CASCADE`, a privilege that the grantee
    /// granted on to others stays, and the statement fails; with it, theirs go
    /// too, and so on.
    fn revoke(
        &self,
        pairs: &[(String, Securable)],
        grantee: &Grantee,
        option_only: bool,
        cascade: bool,
    ) -> SfResult<()> {
        let grants = self.store.grants()?;
        // Whom `role` granted this privilege on this securable to.
        let regranted = |privilege: &str, on: &Securable, role: &str| -> Vec<Grantee> {
            grants
                .iter()
                .filter(|g| g.privilege == privilege && &g.on == on && g.granted_by == role)
                .map(|g| g.grantee.clone())
                .filter(|other| other != &Grantee::Role(role.to_string()))
                .collect()
        };
        let mut dependents: Vec<(&str, &Securable, Grantee)> = Vec::new();
        if let Grantee::Role(role) = grantee {
            for (privilege, on) in pairs {
                let held = grants
                    .iter()
                    .any(|g| &g.privilege == privilege && &g.on == on && &g.grantee == grantee);
                if !held {
                    continue;
                }
                let mut seen: BTreeSet<Grantee> = BTreeSet::from([grantee.clone()]);
                let mut todo = vec![role.clone()];
                while let Some(role) = todo.pop() {
                    for other in regranted(privilege, on, &role) {
                        if seen.insert(other.clone()) {
                            if let Grantee::Role(next) = &other {
                                todo.push(next.clone());
                            }
                            dependents.push((privilege, on, other));
                        }
                    }
                }
            }
        }
        if !cascade && let Some((privilege, _, other)) = dependents.first() {
            return Err(SfError::not_supported(format!(
                "REVOKE without CASCADE of {privilege}, which the grantee granted on to {} {} \
                 (Snowflake refuses this with an error that snowmock does not know),",
                other.kind(),
                other.name()
            )));
        }
        for (privilege, on, other) in dependents {
            self.store.revoke(privilege, on, &other, false)?;
        }
        for (privilege, on) in pairs {
            self.store.revoke(privilege, on, grantee, option_only)?;
        }
        Ok(())
    }

    /// `IN DATABASE d` or `IN SCHEMA [d.]s`, which must exist.
    fn within(&self, within: &Within, action: &str) -> SfResult<(String, Option<String>)> {
        match within {
            Within::Database(name) => {
                let database = name.last().to_string();
                self.require_database(&database)?;
                Ok((database, None))
            }
            Within::Schema(name) => {
                let (database, schema) = self.resolve_schema(name, action)?;
                self.require_schema(&database, &schema)?;
                Ok((database, Some(schema)))
            }
        }
    }

    /// What a statement's `ON` clause names.
    fn securables(&self, target: &Target) -> SfResult<Vec<Resolved>> {
        match target {
            Target::Account => Ok(vec![Resolved {
                on: Securable::Account,
                kind: "ACCOUNT".to_string(),
                external: false,
            }]),
            Target::Object {
                ty,
                name,
                signature,
                ..
            } => Ok(vec![self.securable(*ty, name, signature, "GRANT")?]),
            Target::Future { ty, within } => {
                let kind = future_kind(*ty)?;
                let (database, schema) = self.within(within, "GRANT")?;
                if kind == SCHEMA && schema.is_some() {
                    return Err(syntax("SCHEMAS can't be in a schema"));
                }
                Ok(vec![Resolved {
                    on: Securable::Future {
                        kind: kind.to_string(),
                        database,
                        schema,
                    },
                    kind: kind.to_string(),
                    external: false,
                }])
            }
            Target::All { ty, within } => self.all_in(*ty, within),
        }
    }

    /// Every object of a type that a database or schema holds now.
    fn all_in(&self, ty: GrantType, within: &Within) -> SfResult<Vec<Resolved>> {
        let kind = future_kind(ty)?;
        let (database, schema) = self.within(within, "GRANT")?;
        let (db, sc) = (Some(database.as_str()), schema.as_deref());
        match ty {
            GrantType::Schema if schema.is_some() => Err(syntax("SCHEMAS can't be in a schema")),
            GrantType::Schema => Ok(self
                .store
                .schemas(db)?
                .into_iter()
                .map(|s| Resolved::object(grant::schema_key(&s.database, &s.name)))
                .collect()),
            GrantType::Table => Ok(self
                .store
                .tables(db, sc)?
                .into_iter()
                .map(|t| Resolved::object(grant::table_key(&t.database, &t.schema, &t.name)))
                .collect()),
            GrantType::Other(t) => Ok(self
                .store
                .objects(kind, db, sc)?
                .into_iter()
                .filter(|o| t.stored_as.is_none() || o.subtype.as_deref() == Some(t.name))
                .map(|o| Resolved {
                    external: o.properties.contains_key("URL"),
                    ..Resolved::object(o.key)
                })
                .collect()),
            GrantType::Database => Err(SfError::internal("databases in a database")),
        }
    }

    /// One named object, which must exist.
    fn securable(
        &self,
        ty: GrantType,
        name: &ObjName,
        signature: &str,
        verb: &str,
    ) -> SfResult<Resolved> {
        let action = format!("{verb} on {}", grant_type_name(ty));
        match ty {
            GrantType::Database => {
                let database = name.last();
                self.require_database(database)?;
                Ok(Resolved::object(grant::account_key(DATABASE, database)))
            }
            GrantType::Schema => {
                let (database, schema) = self.resolve_schema(name, &action)?;
                self.require_schema(&database, &schema)?;
                Ok(Resolved::object(grant::schema_key(&database, &schema)))
            }
            GrantType::Table => {
                let (d, s, t) = self.resolve_table(name, &action)?;
                if self.store.table(&d, &s, &t)?.is_some() {
                    return Ok(Resolved::object(grant::table_key(&d, &s, &t)));
                }
                for kind in TABLE_LIKE {
                    let key = ObjectKey {
                        kind: (*kind).to_string(),
                        ..grant::table_key(&d, &s, &t)
                    };
                    if self.store.object(&key)?.is_some() {
                        return Ok(Resolved::object(key));
                    }
                }
                Err(does_not_exist("Table", &format!("{d}.{s}.{t}")))
            }
            GrantType::Other(t) if t.signature => {
                Err(SfError::not_supported(format!("grants on a {}", t.name)))
            }
            GrantType::Other(t) => {
                let key = self.find_object(t, name, signature.to_string(), verb)?;
                let object = self
                    .store
                    .object(&key)?
                    .ok_or_else(|| does_not_exist(&t.display_name(), &key.qualified()))?;
                Ok(Resolved {
                    external: object.properties.contains_key("URL"),
                    ..Resolved::object(key)
                })
            }
        }
    }

    /// `SHOW GRANTS` and `SHOW FUTURE GRANTS`.
    fn show_grants(&self, show: &sql::ShowGrants, who: Who<'_>) -> SfResult<Output> {
        let grants = self.store.grants()?;
        let mut result = match &show.of {
            ShowGrantsOf::CurrentUser => roles_of_user(&grants, who.user),
            ShowGrantsOf::ToUser(user) => {
                self.require_user(user, who)?;
                roles_of_user(&grants, user)
            }
            ShowGrantsOf::OfRole(role) => {
                self.require_role(role)?;
                holders_of_role(&grants, role)
            }
            ShowGrantsOf::OnAccount => {
                let on = Securable::Account;
                ShowResult {
                    columns: SHOW_GRANTS_ON,
                    rows: grants
                        .iter()
                        .filter(|g| g.on == on)
                        .map(|g| privilege_row(g, who, true))
                        .collect(),
                }
            }
            ShowGrantsOf::On(target) => self.grants_on(&grants, target, who)?,
            ShowGrantsOf::ToRole(role) => {
                self.require_role(role)?;
                let mut rows = self.owned_by(role)?;
                let to = Grantee::Role(role.clone());
                let held = grants.iter().filter(|g| g.grantee == to);
                rows.extend(
                    held.filter(|g| !matches!(g.on, Securable::Future { .. }))
                        .map(|g| privilege_row(g, who, false)),
                );
                ShowResult {
                    columns: SHOW_GRANTS_TO_ROLE,
                    rows,
                }
            }
            ShowGrantsOf::FutureIn(within) => {
                let (database, schema) = self.within(within, "SHOW FUTURE GRANTS")?;
                future_rows(&grants, |d, s, _| d == database && s == schema.as_deref())
            }
            ShowGrantsOf::FutureToRole(role) => {
                self.require_role(role)?;
                let to = Grantee::Role(role.clone());
                future_rows(&grants, |_, _, grantee| grantee == &to)
            }
        };
        if let Some(limit) = show.limit {
            result.rows.truncate(limit);
        }
        Ok(Output::show(result))
    }

    /// `SHOW GRANTS ON <object>`: the owner's `OWNERSHIP`, then the grants.
    fn grants_on(&self, grants: &[Grant], target: &Target, who: Who<'_>) -> SfResult<ShowResult> {
        let Target::Object {
            ty,
            name,
            signature,
            ..
        } = target
        else {
            return Err(SfError::internal("SHOW GRANTS ON without an object"));
        };
        // `SHOW GRANTS ON ROLE r` and `ON USER u` have no privilege list, and
        // do have an owner.
        let resolved = self.securable(*ty, name, signature, "SHOW GRANTS")?;
        let Securable::Object(key) = &resolved.on else {
            return Err(SfError::internal("an object that is not one"));
        };
        let mut rows = Vec::new();
        if let Some((owner, created_on)) = self.owner(key)? {
            rows.push(ownership_row(key, &owner, created_on, true));
        }
        let on_it = grants.iter().filter(|g| g.on == resolved.on);
        rows.extend(on_it.map(|g| privilege_row(g, who, true)));
        Ok(ShowResult {
            columns: SHOW_GRANTS_ON,
            rows,
        })
    }

    /// The owner of an object and when the object was created.
    fn owner(&self, key: &ObjectKey) -> SfResult<Option<(String, Timestamp)>> {
        let (database, schema) = (
            key.database.as_deref().unwrap_or_default(),
            key.schema.as_deref().unwrap_or_default(),
        );
        Ok(match key.kind.as_str() {
            DATABASE => self
                .store
                .database(&key.name)?
                .map(|d| (d.owner, d.created_on)),
            SCHEMA => self
                .store
                .schema(database, &key.name)?
                .map(|s| (s.owner, s.created_on)),
            TABLE => self
                .store
                .table(database, schema, &key.name)?
                .map(|t| (t.owner, t.created_on)),
            _ => self.store.object(key)?.map(|o| (o.owner, o.created_on)),
        })
    }

    /// An `OWNERSHIP` row for everything `role` owns: databases, schemas,
    /// tables, then the other objects by type.
    fn owned_by(&self, role: &str) -> SfResult<Vec<Vec<Value>>> {
        let mut owned: Vec<(ObjectKey, Timestamp)> = Vec::new();
        for d in self.store.databases()? {
            if d.owner == role {
                owned.push((grant::account_key(DATABASE, &d.name), d.created_on));
            }
        }
        for s in self.store.schemas(None)? {
            if s.owner == role {
                owned.push((grant::schema_key(&s.database, &s.name), s.created_on));
            }
        }
        for t in self.store.tables(None, None)? {
            if t.owner == role {
                let key = grant::table_key(&t.database, &t.schema, &t.name);
                owned.push((key, t.created_on));
            }
        }
        let kinds: BTreeSet<&str> = OBJECT_TYPES.iter().map(ObjectType::storage_name).collect();
        for kind in kinds {
            for o in self.store.objects(kind, None, None)? {
                // A function's name in this column has its arguments and its
                // return type, which snowmock does not keep.
                if o.owner == role && o.key.signature.is_empty() {
                    owned.push((o.key, o.created_on));
                }
            }
        }
        Ok(owned
            .iter()
            .map(|(key, created_on)| ownership_row(key, role, *created_on, false))
            .collect())
    }
}

/// The privileges a statement names, checked against the securable's type.
fn privileges_of(privileges: &Privileges, on: &Resolved) -> SfResult<Vec<String>> {
    if !privileges::knows(&on.kind) {
        return Err(SfError::not_supported(format!(
            "privileges on a {}",
            on.kind
        )));
    }
    match privileges {
        Privileges::All => privileges::all(&on.kind, on.external)
            .map(|all| all.iter().map(ToString::to_string).collect())
            .ok_or_else(|| SfError::not_supported(format!("ALL PRIVILEGES on a {}", on.kind))),
        Privileges::Named(named) => {
            for privilege in named {
                if privilege == "OWNERSHIP" {
                    return Err(SfError::not_supported("OWNERSHIP as a privilege"));
                }
                if !privileges::grantable(&on.kind, privilege) {
                    return Err(SfError::not_supported(format!(
                        "the privilege {privilege} on a {} (not one that snowmock knows for the \
                         type)",
                        on.kind
                    )));
                }
            }
            Ok(named.clone())
        }
    }
}

/// The `granted_on` and `name` columns of a securable.
fn on_columns(on: &Securable, who: Who<'_>) -> (String, String) {
    match on {
        Securable::Account => ("ACCOUNT".to_string(), who.account.to_string()),
        Securable::Object(key) => (type_column(&key.kind), key_name(key)),
        Securable::Future {
            kind,
            database,
            schema,
        } => {
            let mut parts: Vec<&str> = vec![database];
            parts.extend(schema.as_deref());
            let kind = type_column(kind);
            (kind.clone(), format!("{}.<{kind}>", qualified(&parts)))
        }
    }
}

/// A row of `SHOW GRANTS ON` (`role_type`) or `SHOW GRANTS TO ROLE`.
fn privilege_row(g: &Grant, who: Who<'_>, role_type: bool) -> Vec<Value> {
    let (granted_on, name) = on_columns(&g.on, who);
    let mut row = vec![
        Value::timestamp_ltz(g.created_on),
        Value::text(&g.privilege),
        Value::text(granted_on),
        Value::text(name),
        Value::text(g.grantee.kind()),
        Value::text(g.grantee.name()),
        flag(g.grant_option),
    ];
    if role_type {
        row.push(Value::text(ROLE));
    }
    row.push(Value::text(&g.granted_by));
    row
}

/// The row that says who owns an object: the owner holds `OWNERSHIP`, granted
/// by itself, with the grant option.
fn ownership_row(
    key: &ObjectKey,
    owner: &str,
    created_on: Timestamp,
    role_type: bool,
) -> Vec<Value> {
    let mut row = vec![
        Value::timestamp_ltz(created_on),
        Value::text("OWNERSHIP"),
        Value::text(type_column(&key.kind)),
        Value::text(key_name(key)),
        Value::text(ROLE),
        Value::text(owner),
        flag(true),
    ];
    if role_type {
        row.push(Value::text(ROLE));
    }
    row.push(Value::text(owner));
    row
}

fn role_grant_row(g: &Grant, role: &str) -> Vec<Value> {
    vec![
        Value::timestamp_ltz(g.created_on),
        Value::text(role),
        Value::text(g.grantee.kind()),
        Value::text(g.grantee.name()),
        Value::text(&g.granted_by),
    ]
}

/// The role a grant grants, if it grants one.
fn granted_role(g: &Grant) -> Option<&str> {
    match &g.on {
        Securable::Object(key) if key.kind == ROLE => Some(&key.name),
        _ => None,
    }
}

/// `SHOW GRANTS TO USER`: the roles granted to a user.
fn roles_of_user(grants: &[Grant], user: &str) -> ShowResult {
    let to = Grantee::User(user.to_string());
    let rows = grants
        .iter()
        .filter(|g| g.grantee == to)
        .filter_map(|g| granted_role(g).map(|role| role_grant_row(g, role)))
        .collect();
    ShowResult {
        columns: SHOW_GRANTS_OF_ROLE,
        rows,
    }
}

/// `SHOW GRANTS OF ROLE`: the roles and users a role is granted to.
fn holders_of_role(grants: &[Grant], role: &str) -> ShowResult {
    let rows = grants
        .iter()
        .filter(|g| granted_role(g) == Some(role))
        .map(|g| role_grant_row(g, role))
        .collect();
    ShowResult {
        columns: SHOW_GRANTS_OF_ROLE,
        rows,
    }
}

/// `SHOW FUTURE GRANTS`: the future grants `keep` picks by database, schema
/// and grantee.
fn future_rows(
    grants: &[Grant],
    keep: impl Fn(&str, Option<&str>, &Grantee) -> bool,
) -> ShowResult {
    let who = Who {
        user: "",
        account: "",
    };
    let rows = grants
        .iter()
        .filter(|g| match &g.on {
            Securable::Future {
                database, schema, ..
            } => keep(database, schema.as_deref(), &g.grantee),
            _ => false,
        })
        .map(|g| {
            let (grant_on, name) = on_columns(&g.on, who);
            vec![
                Value::timestamp_ltz(g.created_on),
                Value::text(&g.privilege),
                Value::text(grant_on),
                Value::text(name),
                Value::text(g.grantee.kind()),
                Value::text(g.grantee.name()),
                flag(g.grant_option),
            ]
        })
        .collect();
    ShowResult {
        columns: SHOW_FUTURE_GRANTS,
        rows,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::Arc;

    use snowmock_core::VirtualClock;

    use super::*;
    use crate::{Credentials, RequestedContext, Service, StatementKind};

    struct Fixture {
        svc: Service,
        token: String,
    }

    impl Fixture {
        /// A session of user `TESTER` with the role `SYSADMIN` in `DB.PUBLIC`,
        /// with the table `T`, the view `V` and the roles `R` and `R2`.
        fn new() -> Self {
            let clock = Arc::new(VirtualClock::starting_at(Timestamp::from_micros(0)));
            let svc = Service::new(clock);
            let token = svc
                .login(
                    &Credentials {
                        account: Some("acme".into()),
                        user: Some("tester".into()),
                    },
                    &RequestedContext {
                        role: Some("sysadmin".into()),
                        ..RequestedContext::default()
                    },
                )
                .unwrap()
                .session_token;
            let fixture = Self { svc, token };
            for sql in [
                "create database db",
                "create table t (id number)",
                "create view v as select 1 as a",
                "create role r",
                "create role r2",
            ] {
                fixture.run(sql);
            }
            fixture
        }

        fn run(&self, sql: &str) -> crate::QueryOutcome {
            match self.svc.execute(&self.token, sql) {
                Ok(outcome) => outcome,
                Err(e) => panic!("{sql}: {}", e.error),
            }
        }

        fn fails(&self, sql: &str) -> SfError {
            match self.svc.execute(&self.token, sql) {
                Ok(_) => panic!("{sql}: did not fail"),
                Err(e) => e.error,
            }
        }

        /// The named columns of a statement's rows, each row joined by `|`.
        fn rows(&self, sql: &str, columns: &[&str]) -> Vec<String> {
            let outcome = self.run(sql);
            let at: Vec<usize> = columns
                .iter()
                .map(|c| {
                    let found = outcome.columns.iter().position(|o| o.name == *c);
                    found.unwrap_or_else(|| panic!("{sql}: no column {c}"))
                })
                .collect();
            let cell = |v: &Value| match v {
                Value::Text(s) => s.clone(),
                other => format!("{other:?}"),
            };
            let line = |row: &Vec<Value>| -> String {
                let cells: Vec<String> = at.iter().map(|i| cell(&row[*i])).collect();
                cells.join("|")
            };
            outcome.rows.iter().map(line).collect()
        }

        fn column_names(&self, sql: &str) -> Vec<String> {
            let outcome = self.run(sql);
            outcome.columns.into_iter().map(|c| c.name).collect()
        }
    }

    const ON: &[&str] = &[
        "privilege",
        "granted_on",
        "name",
        "granted_to",
        "grantee_name",
        "grant_option",
        "granted_by",
    ];

    /// What dbt sends after it builds a model with `grants` configured.
    #[test]
    fn grants_on_a_relation_as_dbt_sends_them() {
        let f = Fixture::new();
        let granted = f.run("grant select on db.public.t to r");
        assert_eq!(granted.kind, StatementKind::Grant);
        assert_eq!(
            granted.rows,
            [[Value::text("Statement executed successfully.")]]
        );
        assert_eq!(
            f.rows("show grants on db.public.t", ON),
            [
                "OWNERSHIP|TABLE|DB.PUBLIC.T|ROLE|SYSADMIN|true|SYSADMIN",
                "SELECT|TABLE|DB.PUBLIC.T|ROLE|R|false|SYSADMIN"
            ]
        );
        assert_eq!(
            f.column_names("show grants on db.public.t"),
            [
                "created_on",
                "privilege",
                "granted_on",
                "name",
                "granted_to",
                "grantee_name",
                "grant_option",
                "granted_by_role_type",
                "granted_by"
            ]
        );
        // A view is granted on like a table, with or without the type.
        f.run("grant select on db.public.v to r");
        f.run("grant references on table v to role r");
        assert_eq!(
            f.rows(
                "show grants on view v",
                &["privilege", "granted_on", "name"]
            )[1..],
            ["SELECT|VIEW|DB.PUBLIC.V", "REFERENCES|VIEW|DB.PUBLIC.V"]
        );
        let revoked = f.run("revoke select on db.public.t from \"R\"");
        assert_eq!(revoked.kind, StatementKind::Revoke);
        assert_eq!(f.rows("show grants on t", ON).len(), 1);
        // Revoking what is not granted is fine.
        f.run("revoke select on db.public.t from r");
    }

    #[test]
    fn privileges_on_other_objects_all_and_the_grant_option() {
        let f = Fixture::new();
        f.run("create warehouse wh");
        f.run("create stage st");
        f.run("create stage ext url = 's3://bucket/path'");
        f.run("create table \"lower\" (id number)");
        f.run("grant usage on database db to role r");
        f.run("grant usage, create table on schema db.public to role r with grant option");
        f.run("grant all privileges on warehouse wh to role r");
        f.run("grant all on stage st to role r");
        f.run("grant all on stage ext to role r");
        f.run("grant create warehouse, monitor usage on account to role r");
        f.run("grant select on \"lower\" to role r");
        f.run("grant select on t to role r");
        f.run("grant select on t to role r with grant option");
        let to = f.rows(
            "show grants to role r",
            &["privilege", "granted_on", "name", "grant_option"],
        );
        assert_eq!(
            to,
            [
                "USAGE|DATABASE|DB|false",
                "USAGE|SCHEMA|DB.PUBLIC|true",
                "CREATE TABLE|SCHEMA|DB.PUBLIC|true",
                "APPLYBUDGET|WAREHOUSE|WH|false",
                "MODIFY|WAREHOUSE|WH|false",
                "MONITOR|WAREHOUSE|WH|false",
                "OPERATE|WAREHOUSE|WH|false",
                "USAGE|WAREHOUSE|WH|false",
                "READ|STAGE|DB.PUBLIC.ST|false",
                "WRITE|STAGE|DB.PUBLIC.ST|false",
                "USAGE|STAGE|DB.PUBLIC.EXT|false",
                "CREATE WAREHOUSE|ACCOUNT|ACME|false",
                "MONITOR USAGE|ACCOUNT|ACME|false",
                "SELECT|TABLE|DB.PUBLIC.\"lower\"|false",
                "SELECT|TABLE|DB.PUBLIC.T|true",
            ]
        );
        assert_eq!(
            f.column_names("show grants to role r"),
            [
                "created_on",
                "privilege",
                "granted_on",
                "name",
                "granted_to",
                "grantee_name",
                "grant_option",
                "granted_by"
            ]
        );
        assert_eq!(
            f.rows("show grants on account", &["privilege", "name"]),
            ["CREATE WAREHOUSE|ACME", "MONITOR USAGE|ACME"]
        );
        assert_eq!(f.rows("show grants to role r limit 2", ON).len(), 2);
        // The option goes, the privilege stays; then all of them go.
        f.run("revoke grant option for select on t from role r");
        assert_eq!(
            f.rows("show grants on t", &["privilege", "grant_option"])[1],
            "SELECT|false"
        );
        f.run("revoke all on warehouse wh from role r");
        assert_eq!(f.rows("show grants on warehouse wh", ON).len(), 1);
        // The owner of what a role made is shown as OWNERSHIP.
        assert_eq!(
            f.rows(
                "show grants to role sysadmin",
                &["privilege", "granted_on", "name"]
            )[..3],
            [
                "OWNERSHIP|DATABASE|DB",
                "OWNERSHIP|SCHEMA|DB.PUBLIC",
                "OWNERSHIP|TABLE|DB.PUBLIC.T"
            ]
        );
    }

    #[test]
    fn all_and_future_objects() {
        let f = Fixture::new();
        f.run("create schema other");
        f.run("create table o1 (id number)");
        f.run("use schema public");
        f.run("grant select on all tables in schema db.public to role r");
        f.run("grant select on all views in database db to role r");
        f.run("grant usage on all schemas in database db to role r");
        let names = |f: &Fixture| f.rows("show grants to role r", &["privilege", "name"]);
        assert_eq!(
            names(&f),
            [
                "SELECT|DB.PUBLIC.T",
                "SELECT|DB.PUBLIC.V",
                "USAGE|DB.OTHER",
                "USAGE|DB.PUBLIC"
            ]
        );
        f.run("grant select, insert on future tables in schema db.public to role r");
        f.run("grant select on future tables in database db to role r2");
        f.run("grant usage on future schemas in database db to role r2 with grant option");
        let future = &[
            "privilege",
            "grant_on",
            "name",
            "grant_to",
            "grantee_name",
            "grant_option",
        ];
        assert_eq!(
            f.rows("show future grants in schema db.public", future),
            [
                "SELECT|TABLE|DB.PUBLIC.<TABLE>|ROLE|R|false",
                "INSERT|TABLE|DB.PUBLIC.<TABLE>|ROLE|R|false"
            ]
        );
        assert_eq!(
            f.rows("show future grants in database db", future),
            [
                "SELECT|TABLE|DB.<TABLE>|ROLE|R2|false",
                "USAGE|SCHEMA|DB.<SCHEMA>|ROLE|R2|true"
            ]
        );
        assert_eq!(f.rows("show future grants to role r2", future).len(), 2);
        assert_eq!(
            f.column_names("show future grants in database db"),
            [
                "created_on",
                "privilege",
                "grant_on",
                "name",
                "grant_to",
                "grantee_name",
                "grant_option"
            ]
        );
        // A new table gets its schema's future grants, or its database's.
        f.run("create table t2 (id number)");
        f.run("create schema s3");
        f.run("create table t3 (id number)");
        assert_eq!(
            f.rows(
                "show grants on db.public.t2",
                &["privilege", "grantee_name"]
            )[1..],
            ["SELECT|R", "INSERT|R"]
        );
        assert_eq!(
            f.rows("show grants on db.s3.t3", &["privilege", "grantee_name"])[1..],
            ["SELECT|R2"]
        );
        assert_eq!(
            f.rows(
                "show grants on schema db.s3",
                &["privilege", "grantee_name", "grant_option"]
            )[1..],
            ["USAGE|R2|true"]
        );
        // Future grants are not grants a role holds now.
        assert!(names(&f).iter().all(|n| !n.contains('<')));
        f.run("revoke select on future tables in database db from role r2");
        assert_eq!(f.rows("show future grants in database db", future).len(), 1);
        f.run("revoke select on all tables in schema db.public from role r");
        assert_eq!(f.rows("show grants on db.public.t2", ON).len(), 2);
    }

    #[test]
    fn roles_granted_to_roles_and_users() {
        let f = Fixture::new();
        f.run("create user u");
        f.run("grant role r to role r2");
        f.run("grant role r to user u");
        f.run("grant role r to user tester");
        f.run("grant role r2 to role sysadmin");
        let of = &["role", "granted_to", "grantee_name", "granted_by"];
        assert_eq!(
            f.rows("show grants of role r", of),
            [
                "R|ROLE|R2|SYSADMIN",
                "R|USER|U|SYSADMIN",
                "R|USER|TESTER|SYSADMIN"
            ]
        );
        assert_eq!(
            f.column_names("show grants of role r"),
            [
                "created_on",
                "role",
                "granted_to",
                "grantee_name",
                "granted_by"
            ]
        );
        assert_eq!(f.rows("show grants to user u", of), ["R|USER|U|SYSADMIN"]);
        assert_eq!(f.rows("show grants", of), ["R|USER|TESTER|SYSADMIN"]);
        // A role granted to a role is USAGE on it.
        assert_eq!(
            f.rows("show grants to role r2", ON),
            ["USAGE|ROLE|R|ROLE|R2|false|SYSADMIN"]
        );
        let counts = &[
            "name",
            "assigned_to_users",
            "granted_to_roles",
            "granted_roles",
        ];
        let shown = f.rows("show roles", counts);
        assert!(
            shown[0].starts_with("R|") && shown[0].contains('2'),
            "{shown:?}"
        );
        // A role can't contain itself.
        for sql in ["grant role r to role r", "grant role r2 to role r"] {
            assert_eq!(f.fails(sql).code, "SNOWMOCK-0001", "{sql}");
        }
        f.run("revoke role r from user u");
        f.run("revoke role r from role r2");
        assert_eq!(f.rows("show grants of role r", of).len(), 1);
        f.run("grant role r2 to role r");
        // Grants go with a dropped role, and the grants of it too.
        f.run("grant select on t to role r");
        f.run("drop role r");
        assert_eq!(f.rows("show grants on t", ON).len(), 1);
        assert_eq!(f.rows("show grants of role r2", of).len(), 1);
        assert_eq!(f.rows("show grants", of), Vec::<String>::new());
    }

    #[test]
    fn revoke_with_grants_that_depend_on_it() {
        let f = Fixture::new();
        f.run("create role r3");
        f.run("grant select on t to role r with grant option");
        f.run("use role r");
        f.run("grant select on t to role r2 with grant option");
        f.run("use role r2");
        f.run("grant select on t to role r3");
        f.run("use role sysadmin");
        let err = f.fails("revoke select on t from role r");
        assert_eq!(err.code, "SNOWMOCK-0001");
        assert_eq!(
            f.fails("revoke select on t from role r restrict").code,
            "SNOWMOCK-0001"
        );
        assert_eq!(f.rows("show grants on t", ON).len(), 4);
        // Only the option, with CASCADE: what was granted on goes, the grant stays.
        f.run("revoke grant option for select on t from role r cascade");
        assert_eq!(
            f.rows(
                "show grants on t",
                &["privilege", "grantee_name", "grant_option"]
            )[1..],
            ["SELECT|R|false"]
        );
        f.run("revoke select on t from role r cascade");
        assert_eq!(f.rows("show grants on t", ON).len(), 1);
    }

    #[test]
    fn what_does_not_exist_and_what_is_not_supported() {
        let f = Fixture::new();
        for (sql, code, message) in [
            (
                "grant select on t to role nobody",
                "002003",
                "SQL compilation error:\nRole 'NOBODY' does not exist or not authorized.",
            ),
            (
                "grant select on db.public.missing to role r",
                "002003",
                "SQL compilation error:\nTable 'DB.PUBLIC.MISSING' does not exist or not authorized.",
            ),
            (
                "grant usage on database nodb to role r",
                "002003",
                "SQL compilation error:\nDatabase 'NODB' does not exist or not authorized.",
            ),
            (
                "grant usage on schema db.nos to role r",
                "002003",
                "SQL compilation error:\nSchema 'DB.NOS' does not exist or not authorized.",
            ),
            (
                "grant usage on warehouse nowh to role r",
                "002003",
                "SQL compilation error:\nWarehouse 'NOWH' does not exist or not authorized.",
            ),
            (
                "grant role nobody to role r",
                "002003",
                "SQL compilation error:\nRole 'NOBODY' does not exist or not authorized.",
            ),
            (
                "grant role r to user nobody",
                "002003",
                "SQL compilation error:\nUser 'NOBODY' does not exist or not authorized.",
            ),
            (
                "show grants to role nobody",
                "002003",
                "SQL compilation error:\nRole 'NOBODY' does not exist or not authorized.",
            ),
            (
                "show grants on table nope",
                "002003",
                "SQL compilation error:\nTable 'DB.PUBLIC.NOPE' does not exist or not authorized.",
            ),
            (
                "show future grants in schema db.nos",
                "002003",
                "SQL compilation error:\nSchema 'DB.NOS' does not exist or not authorized.",
            ),
        ] {
            let err = f.fails(sql);
            assert_eq!(
                (err.code.as_str(), err.message.as_str()),
                (code, message),
                "{sql}"
            );
        }
        f.run("create function f(a number) returns number as 'a'");
        f.run("create tag tg");
        for sql in [
            "grant usage on table t to role r",
            "grant fly on table t to role r",
            "grant ownership on table t to role r",
            "grant select, ownership on table t to role r",
            "grant usage on function f(number) to role r",
            "grant all on tag tg to role r",
            "grant all on account to role r",
            "grant usage on role r2 to role r",
            "grant select on future functions in schema db.public to role r",
            "grant select on t to user tester",
        ] {
            assert_eq!(f.fails(sql).code, "SNOWMOCK-0001", "{sql}");
        }
        // Nothing was stored by a statement that failed half-way.
        assert_eq!(f.rows("show grants to role r", ON), Vec::<String>::new());
        // System roles are not stored objects, and can be granted to.
        f.run("grant select on t to role public");
        f.run("grant role r to role accountadmin");
    }

    #[test]
    fn grants_go_with_what_they_are_on() {
        let f = Fixture::new();
        f.run("grant select on t to role r");
        f.run("grant usage on schema public to role r");
        f.run("grant usage on database db to role r");
        f.run("alter table t rename to t9");
        assert_eq!(
            f.rows("show grants to role r", &["name"]),
            ["DB.PUBLIC.T9", "DB.PUBLIC", "DB"]
        );
        f.run("create or replace table t9 (id number)");
        assert_eq!(
            f.rows("show grants to role r", &["name"]),
            ["DB.PUBLIC", "DB"]
        );
        // Keeping the grants of a replaced table is refused, not ignored.
        let err = f.fails("create or replace table t9 (id number) copy grants");
        assert_eq!(err.code, "SNOWMOCK-0001");
        f.run("alter role r rename to r_new");
        assert_eq!(
            f.rows("show grants to role r_new", &["name", "grantee_name"]),
            ["DB.PUBLIC|R_NEW", "DB|R_NEW"]
        );
        f.run("drop database db");
        assert_eq!(
            f.rows("show grants to role r_new", ON),
            Vec::<String>::new()
        );
    }

    #[test]
    fn a_grant_commits_the_open_transaction() {
        let f = Fixture::new();
        f.run("begin");
        f.run("insert into t values (1)");
        f.run("grant select on t to role r");
        f.run("rollback");
        assert_eq!(f.run("select id from t").rows.len(), 1);
        assert_eq!(f.rows("show grants on t", ON).len(), 2);
    }

    #[test]
    fn describing_a_grant_changes_nothing() {
        let f = Fixture::new();
        let binds = std::collections::BTreeMap::new();
        let described = f
            .svc
            .describe(&f.token, "grant select on t to role r", &binds)
            .unwrap();
        assert_eq!(described.columns[0].name, "status");
        assert_eq!(described.rows, Vec::<Vec<Value>>::new());
        assert_eq!(f.rows("show grants to role r", ON), Vec::<String>::new());
        f.run("grant select on t to role r");
        let described = f
            .svc
            .describe(&f.token, "show grants to role r", &binds)
            .unwrap();
        assert_eq!(described.columns.len(), 8);
        assert_eq!(described.rows, Vec::<Vec<Value>>::new());
    }
}
