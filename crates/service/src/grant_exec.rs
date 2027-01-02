//! Runs `GRANT`, `REVOKE` and `SHOW GRANTS` (see `docs/internals/grants.md`).
//!
//! Grants are stored in the catalog and shown; nothing checks them, so any
//! role can do anything. This module resolves what a statement names, checks
//! that the object and the grantee exist and that the privilege is one of the
//! object's type, and builds the rows of `SHOW GRANTS`.

use std::collections::BTreeSet;

use snowmock_catalog::grant::OWNERSHIP;
use snowmock_catalog::grant::{
    self, DATABASE, DATABASE_ROLE, ROLE, SCHEMA, SHOW_FUTURE_GRANTS, SHOW_GRANTS_OF_DATABASE_ROLE,
    SHOW_GRANTS_OF_ROLE, SHOW_GRANTS_ON, SHOW_GRANTS_TO_ROLE, SHOW_GRANTS_TO_USER, TABLE, USAGE,
    USER,
};
use snowmock_catalog::model::does_not_exist;
use snowmock_catalog::object_types::{self, OBJECT_TYPES, ObjectType, Scope};
use snowmock_catalog::show::ShowResult;
use snowmock_catalog::{
    CurrentGrants, Grant, Grantee, MetadataStore, NewOwner, ObjectKey, Revoke, Securable, routine,
};
use snowmock_core::{Ident, SfError, SfResult, Timestamp, Value};
use snowmock_governance::privileges::{self, Fit};
use snowmock_governance::roles;
use snowmock_sql::grant::{self as sql, GrantType, Privileges, ShowGrantsOf, Target, What, Within};
use snowmock_sql::{Compiled, ObjName};
use snowmock_storage::stage::StageStore;

use crate::Mode;
use crate::catalog_exec::{CatalogExec, Output, SUCCESS};
use crate::stage_exec::{self, Transfer};
use crate::temporary::is_temporary;
use crate::txn::Transacting;

/// The session's user and account.
#[derive(Clone, Copy)]
pub(crate) struct Who<'a> {
    pub user: &'a str,
    pub account: &'a str,
}

/// Runs or describes a statement: a grant statement here, any other where
/// statements about stages and the catalog run. `GRANT` and `REVOKE` leave an
/// open transaction alone, unlike other statements that change the catalog:
/// they neither commit it nor are undone with it.
pub(crate) fn run(
    exec: &mut CatalogExec<'_>,
    compiled: Compiled,
    around: (&str, &StageStore, Transacting<'_>),
    mode: Mode,
    account: &str,
) -> SfResult<(Output, Option<Transfer>)> {
    if !matches!(compiled, Compiled::Grant(_) | Compiled::ShowGrants(_)) {
        return stage_exec::run(exec, compiled, around, mode);
    }
    let who = Who {
        user: around.0,
        account,
    };
    if mode == Mode::Execute && matches!(compiled, Compiled::ShowGrants(_)) {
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
    // Empty but for functions and procedures.
    qualified(&parts) + &key.signature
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
        GrantType::Other(t) if t.scope == Scope::Schema => Ok(t.storage_name()),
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

/// Fails unless each named privilege is one of the kind's, and `ALL` has a
/// list for it.
fn check_privileges(kind: &str, privileges: &Privileges) -> SfResult<()> {
    let named: &[String] = match privileges {
        Privileges::All => &[],
        Privileges::Named(named) => named,
    };
    if named.iter().any(|p| p == "OWNERSHIP") {
        return Err(SfError::new(
            "003950",
            "42601",
            "Cannot specify OWNERSHIP in privilege list.",
        ));
    }
    if kind == ROLE && named.iter().any(|p| p == USAGE) {
        return Err(SfError::new(
            "391811",
            "0A000",
            "Unsupported feature GRANT/REVOKE USAGE ON ROLE'.",
        ));
    }
    if !privileges::knows(kind) {
        return Err(SfError::not_supported(format!("privileges on a {kind}")));
    }
    if named.is_empty() && privileges::all(kind, false).is_none() {
        return Err(SfError::not_supported(format!(
            "ALL PRIVILEGES on a {kind}"
        )));
    }
    for privilege in named {
        match privileges::fit(kind, privilege) {
            Fit::Grantable => {}
            Fit::OtherKind => {
                return Err(SfError::new(
                    "003008",
                    "42601",
                    format!(
                        "SQL compilation error:\nInvalid object type '{}' for privilege \
                         '{privilege}'.",
                        kind_in_errors(kind)
                    ),
                ));
            }
            Fit::NoSuchType => {
                let ty = privilege.trim_start_matches("CREATE ");
                return Err(SfError::new(
                    "398014",
                    "02000",
                    format!(
                        "SQL compilation error: Object type or Class '{ty}' does not exist or \
                         not authorized."
                    ),
                ));
            }
            Fit::NoSuchPrivilege => {
                return Err(syntax(&format!("{privilege} is not a known privilege")));
            }
        }
    }
    Ok(())
}

/// The type `003008` names: views are tables there, and policies are one type.
fn kind_in_errors(kind: &str) -> String {
    match kind {
        "MASKING POLICY" | "ROW ACCESS POLICY" => "POLICY".to_string(),
        kind if TABLE_LIKE.contains(&kind) => TABLE.to_string(),
        kind => type_column(kind),
    }
}

/// Whether a privilege can't be granted on (or revoked from) a stage as the
/// statement has it: `USAGE` can't be granted on an internal stage (revoking it
/// finds nothing and succeeds), and `WRITE` is never held without `READ`. `held` is what the grantee has on the stage.
fn stage_refuses(
    privilege: &str,
    named: &[String],
    held: &BTreeSet<&str>,
    (external, revoke): (bool, bool),
) -> Option<SfError> {
    let named = |p: &str| named.iter().any(|n| n == p);
    let order = || {
        SfError::new(
            "003040",
            "42601",
            format!(
                "SQL Compilation error:\nInvalid grant/revoke order for an {} staging location. \
                 If granting WRITE, must grant READ first. If revoking READ, must revoke WRITE \
                 first.",
                if external { "external" } else { "internal" }
            ),
        )
    };
    match privilege {
        "USAGE" if !external && !revoke => Some(SfError::new(
            "003038",
            "42601",
            "SQL Compilation error:\nCannot grant or revoke USAGE on an internal staging \
             location; use READ and/or WRITE instead.",
        )),
        "WRITE" if !revoke && !named("READ") && !held.contains("READ") => Some(order()),
        "READ" if revoke && !named("WRITE") && held.contains("WRITE") => Some(order()),
        _ => None,
    }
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
    /// A `CREATE ... COPY GRANTS`: the new object has the grants of the one it
    /// replaces and of its `LIKE` source, made now. `OWNERSHIP` goes to the
    /// role that creates it, and with something to copy from, the future grants
    /// don't apply (`docs/internals/grants.md`).
    pub(crate) fn create_copying_grants(&mut self, create: Compiled) -> SfResult<Output> {
        let (key, source, mode) = match &create {
            Compiled::CreateTable { name, mode, .. }
            | Compiled::CreateTableAs { name, mode, .. } => (self.table_key(name)?, None, *mode),
            Compiled::CreateTableLike {
                name, mode, source, ..
            }
            | Compiled::CreateTableClone {
                name, mode, source, ..
            } => {
                // A source that can't be found is the statement's error.
                let source = self.table_key(source).ok();
                (self.table_key(name)?, source, *mode)
            }
            Compiled::CreateObject {
                ty,
                name,
                signature,
                mode,
                ..
            } => {
                let key = self.object_key(ty, name, signature.clone(), "CREATE")?;
                (key, None, *mode)
            }
            _ => return Err(SfError::internal("not a CREATE with COPY GRANTS")),
        };
        self.one_object_of_that_name(&create, &key)?;
        let replaced = self.grants_to_copy(&key)?;
        // A clone over a table has that table's grants, not its source's too.
        let clone_over = matches!(create, Compiled::CreateTableClone { .. }) && replaced.is_some();
        let copied = match &source {
            Some(source) if !clone_over => self.grants_to_copy(source)?,
            _ => None,
        };
        let existed = replaced.is_some();
        let output = self.run(create)?;
        let left_alone = existed && mode == snowmock_catalog::CreateMode::IfNotExists;
        if left_alone || replaced.is_none() && copied.is_none() {
            return Ok(output);
        }
        let mut grants = Vec::new();
        for (owner, held) in replaced.into_iter().chain(copied) {
            let regranted = held.into_iter().map(|grant| Grant {
                on: Securable::Object(key.clone()),
                created_on: self.now,
                // What the old owner granted, the new one has.
                granted_by: if grant.granted_by == owner {
                    self.context.role.clone()
                } else {
                    grant.granted_by.clone()
                },
                ..grant
            });
            grant::add_all(&mut grants, regranted.collect());
        }
        self.store.set_grants_on(&key, grants)?;
        Ok(output)
    }

    /// Grants are looked up and written by name. Where a temporary and a
    /// permanent object would share it, that could be the wrong one's grants,
    /// so the statement is refused.
    pub(crate) fn one_object_of_that_name(
        &self,
        create: &Compiled,
        key: &ObjectKey,
    ) -> SfResult<()> {
        let shared = match create {
            Compiled::CreateTable { kind, .. }
            | Compiled::CreateTableAs { kind, .. }
            | Compiled::CreateTableLike { kind, .. }
            | Compiled::CreateTableClone { kind, .. } => {
                let database = key.database.as_deref().unwrap_or_default();
                let schema = key.schema.as_deref().unwrap_or_default();
                let found = self
                    .store
                    .listed_table(database, schema, &key.name)?
                    .is_some();
                let temporary = found
                    && self
                        .temporary
                        .session((database, schema, &key.name))?
                        .is_some();
                if *kind == snowmock_catalog::TableKind::Temporary {
                    found && !temporary
                } else {
                    temporary
                }
            }
            Compiled::CreateObject { properties, .. } => {
                self.store.object(key)?.is_some_and(|old| {
                    is_temporary(&key.kind, &old.properties) != is_temporary(&key.kind, properties)
                })
            }
            _ => false,
        };
        if shared {
            return Err(SfError::not_supported(
                "COPY GRANTS with a temporary and a permanent object of one name",
            ));
        }
        Ok(())
    }

    pub(crate) fn table_key(&mut self, name: &ObjName) -> SfResult<ObjectKey> {
        let (database, schema, name) = self.resolve_table(name, "CREATE TABLE")?;
        Ok(grant::table_key(&database, &schema, &name))
    }

    /// The owner of the object `key` and the grants on it, if it exists.
    fn grants_to_copy(&self, key: &ObjectKey) -> SfResult<Option<(String, Vec<Grant>)>> {
        let Some((owner, _)) = self.owner(key)? else {
            return Ok(None);
        };
        let mut grants = self.store.grants()?;
        grants.retain(|g| matches!(&g.on, Securable::Object(on) if on == key));
        Ok(Some((owner, grants)))
    }

    pub(crate) fn role_exists(&self, name: &str) -> SfResult<bool> {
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

    fn grantee(&self, statement: &sql::Grant, who: Who<'_>) -> SfResult<Grantee> {
        let (to, revoke) = (&statement.who, statement.revoke);
        match to {
            sql::Who::Role(name) => {
                self.require_role(name)?;
                Ok(Grantee::Role(name.clone()))
            }
            sql::Who::User(name) => {
                self.require_user(name, who)?;
                Ok(Grantee::User(name.clone()))
            }
            sql::Who::DatabaseRole(name) => {
                let verb = if revoke { "REVOKE" } else { "GRANT" };
                let (database, name) = self.database_role(name, verb)?;
                Ok(Grantee::DatabaseRole { database, name })
            }
        }
    }

    /// The database and name of a database role, which must exist. A name of
    /// one part is in the current database.
    fn database_role(&self, name: &ObjName, verb: &str) -> SfResult<(String, String)> {
        let ty = object_types::by_name(&["DATABASE", "ROLE"])
            .ok_or_else(|| SfError::internal("no type DATABASE ROLE"))?
            .0;
        let key = self.object_key(ty, name, String::new(), verb)?;
        if self.store.object(&key)?.is_none() {
            return Err(does_not_exist("Database role", &key.qualified()));
        }
        let database = key.database.unwrap_or_default();
        Ok((database, key.name))
    }

    /// `GRANT` and `REVOKE`.
    fn grant(&mut self, statement: &sql::Grant, who: Who<'_>) -> SfResult<Output> {
        // What the statement has looked up (the object, the grantee, the grants
        // there are) must not be dropped, renamed or changed before it writes. An
        // object is also written back whole by an ALTER, and a sequence when it
        // hands out a value: its owner must not change in between.
        let _alone = snowmock_catalog::sequence::hold();
        match &statement.what {
            What::Role(role) => self.grant_role(statement, role, who),
            What::DatabaseRole(name) => self.grant_database_role(statement, name, who),
            What::Privileges { privileges, on } => {
                self.grant_privileges(statement, privileges, on, who)
            }
            What::Ownership { on, current } => self.grant_ownership(statement, on, *current, who),
        }
    }

    /// `GRANT ROLE` and `REVOKE ROLE`. `CASCADE` and `RESTRICT` say nothing
    /// here: no other grant depends on a role's.
    fn grant_role(&self, statement: &sql::Grant, role: &str, who: Who<'_>) -> SfResult<Output> {
        self.require_role(role)?;
        let grantee = self.grantee(statement, who)?;
        let (privilege, on) = (USAGE.to_string(), Securable::role(role));
        if statement.revoke {
            self.store.revoke(&[Revoke {
                privilege,
                on,
                grantee,
                granted_by: None,
                option_only: statement.grant_option,
            }])?;
        } else {
            if let Grantee::Role(parent) = &grantee {
                self.check_hierarchy(role, parent)?;
            }
            self.store
                .grant(vec![self.new_grant(statement, privilege, &on, &grantee)])?;
        }
        Ok(Output::status(SUCCESS))
    }

    /// `GRANT DATABASE ROLE` and `REVOKE DATABASE ROLE`: to a role, or to a
    /// database role of the same database.
    fn grant_database_role(
        &self,
        statement: &sql::Grant,
        role: &ObjName,
        who: Who<'_>,
    ) -> SfResult<Output> {
        let verb = if statement.revoke { "REVOKE" } else { "GRANT" };
        let (database, name) = self.database_role(role, verb)?;
        let grantee = self.grantee(statement, who)?;
        let parent = match &grantee {
            Grantee::Role(_) => None,
            Grantee::DatabaseRole {
                database: d,
                name: parent,
            } if *d == database => Some(parent),
            Grantee::User(_) | Grantee::DatabaseRole { .. } => {
                return Err(SfError::not_supported(
                    "a database role for a user or for a database role of another database",
                ));
            }
        };
        let (privilege, on) = (
            USAGE.to_string(),
            Securable::database_role(&database, &name),
        );
        if statement.revoke {
            self.store.revoke(&[Revoke {
                privilege,
                on,
                grantee,
                granted_by: None,
                option_only: statement.grant_option,
            }])?;
        } else {
            if let Some(parent) = parent {
                self.check_database_role_hierarchy(&database, &name, parent)?;
            }
            self.store
                .grant(vec![self.new_grant(statement, privilege, &on, &grantee)])?;
        }
        Ok(Output::status(SUCCESS))
    }

    /// `GRANT OWNERSHIP`: the objects get a new owner. Without `COPY` or
    /// `REVOKE CURRENT GRANTS`, a grant on one of them stops the statement
    /// unless the object is the role's already. The caller holds the lock.
    fn grant_ownership(
        &self,
        statement: &sql::Grant,
        on: &Target,
        current: Option<CurrentGrants>,
        who: Who<'_>,
    ) -> SfResult<Output> {
        let bulk = match on {
            Target::Account => {
                return Err(SfError::not_supported("GRANT OWNERSHIP ON ACCOUNT"));
            }
            Target::Future { .. } => {
                return self.future_ownership(statement, on, current, who);
            }
            Target::All { .. } => true,
            Target::Object { .. } => false,
        };
        let targets = self.securables(on)?;
        self.grantee(statement, who)?;
        if statement.revoke {
            return Err(SfError::new(
                "003937",
                "23001",
                "SQL execution error: OWNERSHIP can only be transferred.",
            ));
        }
        if let Target::All {
            ty: GrantType::Other(ty),
            ..
        } = on
            && ty.name == "PIPE"
        {
            return Err(SfError::new(
                "003111",
                "0A000",
                "SQL compilation error:\nBulk grant on objects of type PIPE to ROLE is restricted.",
            ));
        }
        let sql::Who::Role(new_owner) = &statement.who else {
            return Err(SfError::internal("ownership for a user"));
        };
        let grants = self.store.grants()?;
        let mut transfers = Vec::with_capacity(targets.len());
        for target in targets {
            let Securable::Object(key) = target.on else {
                return Err(SfError::internal("ownership of no object"));
            };
            let Some((owner, _)) = self.owner(&key)? else {
                // The system roles aren't stored, and belong to nobody.
                return Err(SfError::not_supported(format!(
                    "GRANT OWNERSHIP ON {} {}",
                    key.kind, key.name
                )));
            };
            if current.is_none() && &owner != new_owner {
                no_dependent_grant(&grants, &key)?;
            }
            transfers.push(NewOwner {
                key,
                owner: new_owner.clone(),
                grants: current.unwrap_or(CurrentGrants::Copy),
            });
        }
        self.store.transfer(&transfers)?;
        Ok(Output::status(if bulk {
            format!("{SUCCESS} {} objects affected.", transfers.len())
        } else {
            SUCCESS.to_string()
        }))
    }

    /// `GRANT` and `REVOKE OWNERSHIP ON FUTURE TABLES IN SCHEMA`, the forms
    /// that are recorded.
    fn future_ownership(
        &self,
        statement: &sql::Grant,
        on: &Target,
        current: Option<CurrentGrants>,
        who: Who<'_>,
    ) -> SfResult<Output> {
        let tables_in_a_schema = matches!(
            on,
            Target::Future {
                ty: GrantType::Table,
                within: Within::Schema(_)
            }
        );
        let sql::Who::Role(_) = &statement.who else {
            return Err(SfError::not_supported(
                "GRANT OWNERSHIP ON FUTURE to a user",
            ));
        };
        if !tables_in_a_schema || current.is_some() || statement.grant_option || statement.cascade {
            return Err(SfError::not_supported(
                "GRANT OWNERSHIP ON FUTURE other than TABLES IN SCHEMA without a clause",
            ));
        }
        let Some(rule) = self.securables(on)?.pop() else {
            return Err(SfError::internal("no future rule"));
        };
        let grantee = self.grantee(statement, who)?;
        if statement.revoke {
            self.store.revoke(&[Revoke {
                privilege: OWNERSHIP.to_string(),
                on: rule.on,
                grantee,
                granted_by: None,
                option_only: false,
            }])?;
            return Ok(Output::status(SUCCESS));
        }
        let grants = self.store.grants()?;
        let mut holder = None;
        for g in &grants {
            if g.privilege != OWNERSHIP || g.on != rule.on {
                continue;
            }
            // v0.22.0 can have dropped the role and left its rule, which
            // nothing could revoke.
            if self.role_exists(g.grantee.name())? {
                holder = Some(&g.grantee);
            } else {
                self.store.revoke(&[Revoke {
                    privilege: OWNERSHIP.to_string(),
                    on: g.on.clone(),
                    grantee: g.grantee.clone(),
                    granted_by: None,
                    option_only: false,
                }])?;
            }
        }
        if holder.is_some_and(|held| *held != grantee) {
            return Err(SfError::new(
                "003504",
                "01000",
                "A future grant with privilege OWNERSHIP on object type TABLE already exists in \
                 the schema.",
            ));
        }
        let mut status = SUCCESS.to_string();
        if let Securable::Future {
            database,
            schema: Some(schema),
            ..
        } = &rule.on
            && grants.iter().any(|g| {
                matches!(&g.on, Securable::Future { kind, database: d, schema: None }
                    if kind == TABLE && d == database)
            })
        {
            status = format!(
                "{SUCCESS}\nWarning: Creating this schema-level future grant causes existing \
                 future grants in database {database} for TABLES to be ignored in schema {schema}."
            );
        }
        // One rule, whoever asks for it again.
        if holder.is_none() {
            let new = self.new_grant(statement, OWNERSHIP.to_string(), &rule.on, &grantee);
            self.store.grant(vec![new])?;
        }
        Ok(Output::status(status))
    }

    fn new_grant(
        &self,
        statement: &sql::Grant,
        privilege: String,
        on: &Securable,
        grantee: &Grantee,
    ) -> Grant {
        Grant {
            privilege,
            on: on.clone(),
            grantee: grantee.clone(),
            grant_option: statement.grant_option,
            granted_by: self.context.role.clone(),
            created_on: self.now,
        }
    }

    /// `GRANT` and `REVOKE` of privileges. The object is looked for first, then
    /// the grantee, and then the privileges are checked, all before anything
    /// changes. `ON ALL` checks them too when there is no object.
    fn grant_privileges(
        &self,
        statement: &sql::Grant,
        privileges: &Privileges,
        on: &Target,
        who: Who<'_>,
    ) -> SfResult<Output> {
        let targets = self.securables(on)?;
        let grantee = self.grantee(statement, who)?;
        let bulk = matches!(on, Target::All { .. });
        if let Grantee::DatabaseRole { database, .. } = &grantee {
            // Neither is recorded.
            let elsewhere = match on {
                // It may match nothing.
                Target::All { within, .. } => self.within(within, "GRANT")?.0 != *database,
                _ => !targets.iter().all(|t| inside_database(&t.on, database)),
            };
            if matches!(on, Target::Future { .. }) || elsewhere {
                return Err(SfError::not_supported(
                    "privileges for a database role on the account, on objects outside its \
                     database or on future objects",
                ));
            }
        }
        if let Target::All { ty, .. } = on {
            check_privileges(future_kind(*ty)?, privileges)?;
        }
        let grants = self.store.grants()?;
        // Per target, the privileges to grant or revoke on it.
        let mut wanted: Vec<(Securable, Vec<String>)> = Vec::new();
        for target in targets {
            check_privileges(&target.kind, privileges)?;
            let held = grants
                .iter()
                .filter(|g| g.on == target.on && g.grantee == grantee)
                .map(|g| g.privilege.as_str())
                .collect();
            let names = privileges_of(privileges, &target, &held, statement, bulk)?;
            wanted.push((target.on, names));
        }
        let affected = if statement.revoke {
            let (revoked, dependents) = self.revoke(&grants, &wanted, &grantee, statement, bulk)?;
            if bulk {
                Some(revoked.iter().filter(|n| **n > 0).count())
            } else {
                // What `GRANT OPTION FOR ... CASCADE` counts is not recorded.
                let dependents = if statement.grant_option {
                    0
                } else {
                    dependents
                };
                (!matches!(on, Target::Future { .. }))
                    .then(|| revoked.iter().sum::<usize>() + dependents)
            }
        } else {
            let new = wanted.iter().flat_map(|(on, names)| {
                names
                    .iter()
                    .map(|p| self.new_grant(statement, p.clone(), on, &grantee))
            });
            self.store.grant(new.collect())?;
            bulk.then(|| wanted.iter().filter(|(_, names)| !names.is_empty()).count())
        };
        let warning = hidden_by_schemas(&grants, on, &wanted)
            .filter(|_| !statement.revoke)
            .unwrap_or_default();
        Ok(Output::status(match affected {
            Some(n) => format!("{SUCCESS} {n} objects affected."),
            None => format!("{SUCCESS}{warning}"),
        }))
    }

    /// A role can't be granted to itself or to a role below it.
    fn check_hierarchy(&self, child: &str, parent: &str) -> SfResult<()> {
        let grants = self.store.grants()?;
        let edges = role_grants(&grants);
        if roles::would_cycle(&edges, child, parent) {
            return Err(cycle(child, parent));
        }
        Ok(())
    }

    /// [`Self::check_hierarchy`] for two database roles of `database`.
    fn check_database_role_hierarchy(
        &self,
        database: &str,
        child: &str,
        parent: &str,
    ) -> SfResult<()> {
        let grants = self.store.grants()?;
        let edges: Vec<(&str, &str)> = grants
            .iter()
            .filter_map(|g| match (&g.on, &g.grantee) {
                (
                    Securable::Object(key),
                    Grantee::DatabaseRole {
                        database: d,
                        name: parent,
                    },
                ) if key.kind == DATABASE_ROLE && d == database => {
                    Some((key.name.as_str(), parent.as_str()))
                }
                _ => None,
            })
            .collect();
        if roles::would_cycle(&edges, child, parent) {
            return Err(cycle(
                &qualified(&[database, child]),
                &qualified(&[database, parent]),
            ));
        }
        Ok(())
    }

    /// Takes privileges away and returns how many grants went, or lost their
    /// option, per target. Without `CASCADE`, the statement fails when the
    /// grantee granted a privilege on to others with its grant option; with
    /// it, theirs go too, and so on. The second number is how many of those
    /// went.
    fn revoke(
        &self,
        grants: &[Grant],
        wanted: &[(Securable, Vec<String>)],
        grantee: &Grantee,
        statement: &sql::Grant,
        bulk: bool,
    ) -> SfResult<(Vec<usize>, usize)> {
        let mut revokes = Vec::new();
        let mut dependents = Vec::new();
        for (on, names) in wanted {
            for privilege in names {
                revokes.push(Revoke {
                    privilege: privilege.clone(),
                    on: on.clone(),
                    grantee: grantee.clone(),
                    granted_by: None,
                    option_only: statement.grant_option,
                });
                dependents.extend(dependents_of(grants, privilege, on, grantee));
            }
        }
        if !statement.cascade
            && let Some(first) = dependents.first()
        {
            // Recorded for one grant; how several are counted is not.
            let one = !bulk
                && dependents.len() == 1
                && matches!(&revokes[..], [r] if !matches!(r.on, Securable::Future { .. }) && grants
                    .iter()
                    .filter(|g| g.on == r.on && g.grantee == r.grantee && g.privilege == r.privilege)
                    .count()
                    == 1);
            if one {
                return Err(SfError::new(
                    "003935",
                    "23001",
                    "Revoke partially executed: 0 grant(s) revoked, 1 grant(s) skipped due to \
                     dependent grants and no CASCADE is specified.",
                ));
            }
            return Err(SfError::not_supported(format!(
                "REVOKE without CASCADE of {}, which the grantee granted on to {}, with other \
                 grants to skip or future objects (Snowflake's error for that is not recorded),",
                first.privilege,
                grantee_in_errors(&first.grantee)
            )));
        }
        revokes.extend(dependents.into_iter().map(|g| Revoke {
            privilege: g.privilege.clone(),
            on: g.on.clone(),
            grantee: g.grantee.clone(),
            granted_by: Some(g.granted_by.clone()),
            option_only: false,
        }));
        let changed = self.store.revoke(&revokes)?;
        let mut changed = changed.into_iter();
        let per_target = wanted
            .iter()
            .map(|(_, names)| changed.by_ref().take(names.len()).sum())
            .collect();
        Ok((per_target, changed.sum()))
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
                self.require_stored_schema(&database, &schema)?;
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
                // Data metric and external functions are stored as functions,
                // and a rule for them would reach every function.
                if let GrantType::Other(t) = ty
                    && t.signature
                    && t.stored_as.is_some()
                {
                    return Err(SfError::not_supported(format!(
                        "grants on future {}",
                        t.plural.unwrap_or(t.name)
                    )));
                }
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

    /// A table or view. Either word finds both, and other kinds of table.
    /// `called` is what the error calls it.
    fn table_or_view(&self, called: &str, name: &ObjName, action: &str) -> SfResult<Resolved> {
        let (d, s, t) = self.resolve_table(name, action)?;
        if self.store.listed_table(&d, &s, &t)?.is_some() {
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
        // A name of one part is shown as written.
        let shown = if name.0.len() == 1 {
            t
        } else {
            format!("{d}.{s}.{t}")
        };
        Err(SfError {
            sqlstate: "42S02".to_string(),
            ..does_not_exist(called, &shown)
        })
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
                self.require_stored_schema(&database, &schema)?;
                Ok(Resolved::object(grant::schema_key(&database, &schema)))
            }
            GrantType::Table => self.table_or_view("Table", name, &action),
            GrantType::Other(t) if t.name == "VIEW" => self.table_or_view("View", name, &action),
            // A function or procedure is named with its argument types
            // (recorded 2026-12-27).
            GrantType::Other(t) if t.signature => {
                if signature.is_empty() {
                    let kind = t.name.to_ascii_lowercase();
                    return Err(SfError::new(
                        "090208",
                        "42601",
                        format!(
                            "Argument types of {kind} '{}' must be specified.",
                            name.last()
                        ),
                    ));
                }
                let key = self.object_key(t, name, signature.to_string(), verb)?;
                if self.store.object(&key)?.is_none() {
                    let shown = ObjectKey {
                        signature: String::new(),
                        ..key
                    };
                    return Err(does_not_exist(&t.display_name(), &shown.qualified()));
                }
                Ok(Resolved::object(key))
            }
            // The system roles are not stored.
            GrantType::Other(t) if t.name == ROLE && self.role_exists(name.last())? => {
                Ok(Resolved::object(grant::account_key(ROLE, name.last())))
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

    /// `SHOW GRANTS TO DATABASE ROLE`: its privileges, and `USAGE` on its
    /// database, which it has from the start and which no role granted
    /// (recorded 2026-12-27).
    fn to_database_role(
        &self,
        grants: &[Grant],
        name: &ObjName,
        who: Who<'_>,
    ) -> SfResult<ShowResult> {
        let (database, name) = self.database_role(name, "SHOW GRANTS")?;
        let to = Grantee::database_role(&database, &name);
        let on_database = Securable::database(&database);
        let mut rows = Vec::new();
        let mut usage_granted = false;
        for g in grants.iter().filter(|g| g.grantee == to) {
            usage_granted |= g.privilege == USAGE && g.on == on_database;
            rows.push(privilege_row(&self.listed_grant(g)?, who, false));
        }
        if !usage_granted {
            let key = grant::account_key(DATABASE_ROLE, &name);
            let created_on = self.owner(&ObjectKey {
                database: Some(database.clone()),
                ..key
            })?;
            if let Some((_, created_on)) = created_on {
                let usage = Grant {
                    privilege: USAGE.to_string(),
                    on: on_database,
                    grantee: to,
                    grant_option: false,
                    granted_by: String::new(),
                    created_on,
                };
                rows.push(privilege_row(&usage, who, false));
            }
        }
        Ok(ShowResult {
            columns: SHOW_GRANTS_TO_ROLE,
            rows: sorted(rows, BY_OBJECT),
        })
    }

    /// `SHOW GRANTS` and `SHOW FUTURE GRANTS`.
    fn show_grants(&self, show: &sql::ShowGrants, who: Who<'_>) -> SfResult<Output> {
        let grants = self.store.grants()?;
        let mut result = match &show.of {
            ShowGrantsOf::CurrentUser => self.to_user(&grants, who.user, who)?,
            ShowGrantsOf::ToUser(user) => {
                self.require_user(user, who)?;
                self.to_user(&grants, user, who)?
            }
            ShowGrantsOf::OfRole(role) => {
                self.require_role(role)?;
                holders_of_role(&grants, role)
            }
            ShowGrantsOf::OfDatabaseRole(name) => {
                let (database, name) = self.database_role(name, "SHOW GRANTS")?;
                holders_of_database_role(&grants, &database, &name)
            }
            ShowGrantsOf::OnAccount => {
                let on = Securable::Account;
                let on_it = grants.iter().filter(|g| g.on == on);
                ShowResult {
                    columns: SHOW_GRANTS_ON,
                    rows: sorted(
                        on_it.map(|g| privilege_row(g, who, true)).collect(),
                        BY_GRANTEE,
                    ),
                }
            }
            ShowGrantsOf::On(target) => self.grants_on(&grants, target, who)?,
            ShowGrantsOf::ToRole(role) => {
                self.require_role(role)?;
                let mut rows = self.owned_by(role)?;
                let to = Grantee::Role(role.clone());
                let held = grants.iter().filter(|g| g.grantee == to);
                for g in held.filter(|g| !matches!(g.on, Securable::Future { .. })) {
                    rows.push(privilege_row(&self.listed_grant(g)?, who, false));
                }
                ShowResult {
                    columns: SHOW_GRANTS_TO_ROLE,
                    rows: sorted(rows, BY_OBJECT),
                }
            }
            ShowGrantsOf::ToDatabaseRole(name) => self.to_database_role(&grants, name, who)?,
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

    /// `SHOW GRANTS ON <object>`: the owner's `OWNERSHIP` and the grants.
    fn grants_on(&self, grants: &[Grant], target: &Target, who: Who<'_>) -> SfResult<ShowResult> {
        let Target::Object {
            ty,
            typed,
            name,
            signature,
        } = target
        else {
            return Err(SfError::internal("SHOW GRANTS ON without an object"));
        };
        let resolved = if *typed {
            self.securable(*ty, name, signature, "SHOW GRANTS")?
        } else {
            self.table_or_view("Object", name, "SHOW GRANTS")?
        };
        let Securable::Object(key) = &resolved.on else {
            return Err(SfError::internal("an object that is not one"));
        };
        let mut rows = Vec::new();
        if let Some((owner, created_on)) = self.owner(key)? {
            rows.push(ownership_row(&self.listed(key)?, &owner, created_on, true));
        }
        // The users a role is granted to are not listed here; the users that
        // have a privilege on an object are (recorded 2026-12-27).
        let users = key.kind != ROLE;
        let on_it = grants
            .iter()
            .filter(|g| g.on == resolved.on && (users || !matches!(g.grantee, Grantee::User(_))));
        for g in on_it {
            rows.push(privilege_row(&self.listed_grant(g)?, who, true));
        }
        Ok(ShowResult {
            columns: SHOW_GRANTS_ON,
            rows: sorted(rows, BY_GRANTEE),
        })
    }

    /// `SHOW GRANTS TO USER`: the roles granted to a user, and the
    /// privileges granted to them, which name no role (recorded 2026-12-27).
    fn to_user(&self, grants: &[Grant], user: &str, who: Who<'_>) -> SfResult<ShowResult> {
        let to = Grantee::User(user.to_string());
        let mut rows = Vec::new();
        for g in grants.iter().filter(|g| g.grantee == to) {
            let (privilege, granted_on, name, role) = if let Some(role) = granted_role(g) {
                (
                    USAGE.to_string(),
                    ROLE.to_string(),
                    quoted(role),
                    Value::text(role),
                )
            } else {
                let listed = self.listed_grant(g)?;
                let (granted_on, name) = on_columns(&listed.on, who);
                (g.privilege.clone(), granted_on, name, Value::Null)
            };
            rows.push(vec![
                Value::timestamp_ltz(g.created_on),
                Value::text(privilege),
                Value::text(granted_on),
                Value::text(name),
                role,
                Value::text(USER),
                Value::text(user),
                flag(g.grant_option),
                Value::text(&g.granted_by),
                Value::Null,
            ]);
        }
        Ok(ShowResult {
            columns: SHOW_GRANTS_TO_USER,
            rows: sorted(rows, BY_OBJECT),
        })
    }

    /// `key` as `SHOW GRANTS` names it: a function or procedure has its
    /// argument types, those with a default marked (recorded 2026-12-27).
    fn listed(&self, key: &ObjectKey) -> SfResult<ObjectKey> {
        let mut key = key.clone();
        if !key.signature.is_empty()
            && let Some(object) = self.store.object(&key)?
            && let Some(types) = object.properties.get(routine::TYPES)
        {
            key.signature.clone_from(types);
        }
        Ok(key)
    }

    /// [`Self::listed`] of what a grant is on.
    fn listed_grant(&self, grant: &Grant) -> SfResult<Grant> {
        let mut grant = grant.clone();
        if let Securable::Object(key) = &grant.on {
            grant.on = Securable::Object(self.listed(key)?);
        }
        Ok(grant)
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
            // Also a table that a temporary view hides, which the lists have.
            TABLE => match self.store.listed_table(database, schema, &key.name)? {
                Some(table) => Some(table),
                None => self.store.hidden_table(database, schema, &key.name)?,
            }
            .map(|t| (t.owner, t.created_on)),
            _ => self.store.object(key)?.map(|o| (o.owner, o.created_on)),
        })
    }

    /// The privileges that go when `role` is dropped: those it granted on an
    /// object it owns, or with a grant option it holds. snowmock also records
    /// the current role where Snowflake names the object's owner (a grant made
    /// with `MANAGE GRANTS`, or by a future grant without an ownership rule), so
    /// the others stay. Ask
    /// before the role goes: its grant options go with it.
    pub(crate) fn privileges_granted_by(&self, role: &str) -> SfResult<Vec<Revoke>> {
        let grants = self.store.grants()?;
        let mut taken = Vec::new();
        for g in grants.iter().filter(|g| g.granted_by == role) {
            let owns = match &g.on {
                // A role granted to someone, which is not recorded.
                Securable::Object(k) if k.kind == ROLE || k.kind == DATABASE_ROLE => continue,
                Securable::Object(k) => self.owner(k)?.is_some_and(|(owner, _)| owner == role),
                Securable::Account => false,
                Securable::Future { .. } => continue,
            };
            let has_option = || {
                grants.iter().any(|held| {
                    held.grant_option
                        && held.on == g.on
                        && held.privilege == g.privilege
                        && matches!(&held.grantee, Grantee::Role(name) if name == role)
                })
            };
            if owns || has_option() {
                taken.push(Revoke {
                    privilege: g.privilege.clone(),
                    on: g.on.clone(),
                    grantee: g.grantee.clone(),
                    granted_by: Some(role.to_string()),
                    option_only: false,
                });
            }
        }
        Ok(taken)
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
                if o.owner == role {
                    owned.push((self.listed(&o.key)?, o.created_on));
                }
            }
        }
        Ok(owned
            .iter()
            .map(|(key, created_on)| ownership_row(key, role, *created_on, false))
            .collect())
    }
}

/// The warning of a future grant of a database that schemas with their own
/// rule for the type pass over.
fn hidden_by_schemas(
    grants: &[Grant],
    on: &Target,
    wanted: &[(Securable, Vec<String>)],
) -> Option<String> {
    let Target::Future { ty, .. } = on else {
        return None;
    };
    let [
        (
            Securable::Future {
                kind,
                database,
                schema: None,
            },
            _,
        ),
    ] = wanted
    else {
        return None;
    };
    let hidden = grants.iter().any(|g| {
        matches!(&g.on, Securable::Future { kind: k, database: d, schema: Some(_) }
            if k == kind && d == database)
    });
    let types = match ty {
        GrantType::Other(t) => t.plural.unwrap_or(t.name),
        GrantType::Schema => "SCHEMAS",
        GrantType::Database => "DATABASES",
        GrantType::Table => "TABLES",
    };
    hidden.then(|| {
        format!(
            "\nWarning: This database-level future grant will be ignored in schemas that already \
             have schema-level future grants for {types}."
        )
    })
}

/// Fails with the first grant on an object, by grantee and privilege.
fn no_dependent_grant(grants: &[Grant], key: &ObjectKey) -> SfResult<()> {
    let first = grants
        .iter()
        .filter(|g| matches!(&g.on, Securable::Object(k) if k == key))
        .min_by_key(|g| (g.grantee.name(), g.privilege.as_str()));
    let Some(g) = first else {
        return Ok(());
    };
    Err(SfError::new(
        "003036",
        "23001",
        format!(
            "SQL execution error: Dependent grant of privilege '{}' on securable '{}' to {} \
             exists.  It must be revoked first.  More than one dependent grant may exist: use \
             'SHOW GRANTS' command to view them.  To revoke all dependent grants while \
             transferring object ownership, use convenience command 'GRANT OWNERSHIP ON \
             <target_objects> TO <target_role> REVOKE CURRENT GRANTS'.",
            g.privilege,
            key_name(key),
            grantee_in_errors(&g.grantee)
        ),
    ))
}

/// The grants that lose their ground when `grantee` loses `privilege` on `on`:
/// those a role made with a grant option it then no longer has, and so on.
/// Grants a role made without the option stay: it had another reason, such as
/// owning the object.
fn dependents_of<'a>(
    grants: &'a [Grant],
    privilege: &str,
    on: &Securable,
    grantee: &Grantee,
) -> Vec<&'a Grant> {
    let same: Vec<&Grant> = grants
        .iter()
        .filter(|g| g.privilege == privilege && &g.on == on)
        .collect();
    let mut lost: Vec<&Grant> = same
        .iter()
        .copied()
        .filter(|g| &g.grantee == grantee)
        .collect();
    let of_the_grantee = lost.len();
    let has_option = |g: &Grant, by: &str| {
        g.grant_option && matches!(&g.grantee, Grantee::Role(role) if role == by)
    };
    while let Some(next) = same.iter().copied().find(|g| {
        !lost.contains(g)
            && lost.iter().any(|l| has_option(l, &g.granted_by))
            && !same
                .iter()
                .any(|kept| has_option(kept, &g.granted_by) && !lost.contains(kept))
    }) {
        lost.push(next);
    }
    lost.split_off(of_the_grantee)
}

/// The error of a grant of `child` to `parent` that would close a circle.
fn cycle(child: &str, parent: &str) -> SfError {
    SfError::new(
        "003010",
        "42601",
        format!(
            "SQL execution error: Circular role grants not allowed.\nGranting role {child} to \
             {parent} would create a cycle."
        ),
    )
}

/// A grantee as an error message names it. A database role is a role there,
/// with its database (recorded 2026-12-27 for `003036`).
fn grantee_in_errors(grantee: &Grantee) -> String {
    match grantee {
        Grantee::Role(name) => format!("role '{name}'"),
        Grantee::User(name) => format!("user '{name}'"),
        Grantee::DatabaseRole { database, name } => {
            format!("role '{}'", qualified(&[database, name]))
        }
    }
}

/// Whether a securable is in `database`, or is that database.
fn inside_database(on: &Securable, database: &str) -> bool {
    match on {
        Securable::Account => false,
        Securable::Object(key) if key.kind == DATABASE => key.name == database,
        Securable::Object(key) => key.database.as_deref() == Some(database),
        Securable::Future { database: d, .. } => d == database,
    }
}

/// The privileges a statement means on one target, which has them
/// ([`check_privileges`]). On a stage they must also go together with what the
/// grantee holds; `ON ALL STAGES` leaves out those that don't.
fn privileges_of(
    privileges: &Privileges,
    on: &Resolved,
    held: &BTreeSet<&str>,
    statement: &sql::Grant,
    bulk: bool,
) -> SfResult<Vec<String>> {
    let named = match privileges {
        Privileges::All => {
            let all = privileges::all(&on.kind, on.external).unwrap_or_default();
            return Ok(all.iter().map(ToString::to_string).collect());
        }
        Privileges::Named(named) => named,
    };
    if named.iter().any(|p| p == "IMPORTED PRIVILEGES")
        && let Securable::Object(key) = &on.on
    {
        return Err(SfError::new(
            "003022",
            "0A000",
            format!(
                "SQL compilation error:\nDatabase '{}' was not imported from a share.",
                key.name
            ),
        ));
    }
    let takes_option = statement.revoke && statement.grant_option;
    if on.kind != "STAGE" || takes_option || matches!(on.on, Securable::Future { .. }) {
        return Ok(named.clone());
    }
    let mut kept = Vec::new();
    for privilege in named {
        match stage_refuses(privilege, named, held, (on.external, statement.revoke)) {
            None => kept.push(privilege.clone()),
            Some(_) if bulk => {}
            Some(refused) => return Err(refused),
        }
    }
    Ok(kept)
}

/// The columns `SHOW GRANTS ON` is sorted by: grantee, then privilege.
const BY_GRANTEE: &[usize] = &[5, 1];
/// The columns the grants to a role or user are sorted by: type, name, then
/// privilege.
const BY_OBJECT: &[usize] = &[2, 3, 1];

/// Rows in the order of the text in some columns.
fn sorted(mut rows: Vec<Vec<Value>>, by: &[usize]) -> Vec<Vec<Value>> {
    rows.sort_by_cached_key(|row| -> Vec<String> {
        by.iter()
            .map(|column| match row.get(*column) {
                Some(Value::Text(text)) => text.clone(),
                _ => String::new(),
            })
            .collect()
    });
    rows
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
    row.push(Value::text(&g.granted_by));
    if role_type {
        row.push(Value::text(ROLE));
    }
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
    row.push(Value::text(owner));
    if role_type {
        row.push(Value::text(ROLE));
    }
    row
}

/// The grants of a role to a role, as `(child, parent)`.
pub(crate) fn role_grants(grants: &[Grant]) -> Vec<(&str, &str)> {
    let edges = grants.iter().filter_map(|g| match &g.grantee {
        Grantee::Role(parent) => Some((granted_role(g)?, parent.as_str())),
        Grantee::User(_) | Grantee::DatabaseRole { .. } => None,
    });
    edges.collect()
}

/// The database roles of `database` that `role` has: those granted to it, to
/// a role below it or to `PUBLIC`, and those granted to one of these.
pub(crate) fn held_database_roles<'a>(
    grants: &'a [Grant],
    role: &str,
    database: &str,
) -> BTreeSet<&'a str> {
    let edges = role_grants(grants);
    let mut enabled = BTreeSet::from([role, "PUBLIC"]);
    let below = roles::reached(&edges, &enabled);
    let below: Vec<&str> = below.into_iter().map(|(role, _)| role).collect();
    enabled.extend(below);
    // The database role and who has it, within the database.
    let of_database: Vec<(&str, &Grantee)> = grants
        .iter()
        .filter_map(|g| match &g.on {
            Securable::Object(key)
                if key.kind == DATABASE_ROLE && key.database.as_deref() == Some(database) =>
            {
                Some((key.name.as_str(), &g.grantee))
            }
            _ => None,
        })
        .collect();
    let mut held: BTreeSet<&str> = BTreeSet::new();
    loop {
        let before = held.len();
        for (name, grantee) in &of_database {
            let has = match grantee {
                Grantee::Role(role) => enabled.contains(role.as_str()),
                Grantee::DatabaseRole { name, .. } => held.contains(name.as_str()),
                Grantee::User(_) => false,
            };
            if has {
                held.insert(name);
            }
        }
        if held.len() == before {
            return held;
        }
    }
}

/// The roles granted to a user, by name.
pub(crate) fn roles_of(store: &dyn MetadataStore, user: &str) -> SfResult<Vec<String>> {
    let to = Grantee::User(user.to_string());
    let grants = store.grants()?;
    let names: BTreeSet<&str> = grants
        .iter()
        .filter(|g| g.grantee == to)
        .filter_map(granted_role)
        .collect();
    Ok(names.into_iter().map(ToString::to_string).collect())
}

/// The role a grant grants, if it grants one.
fn granted_role(g: &Grant) -> Option<&str> {
    match &g.on {
        Securable::Object(key) if key.kind == ROLE => Some(&key.name),
        _ => None,
    }
}

/// `SHOW GRANTS OF ROLE`: the roles and users a role is granted to, by name.
fn holders_of_role(grants: &[Grant], role: &str) -> ShowResult {
    let rows = grants
        .iter()
        .filter(|g| granted_role(g) == Some(role))
        .map(|g| {
            vec![
                Value::timestamp_ltz(g.created_on),
                Value::text(role),
                Value::text(g.grantee.kind()),
                Value::text(g.grantee.name()),
                Value::text(&g.granted_by),
                Value::Null,
            ]
        })
        .collect();
    ShowResult {
        columns: SHOW_GRANTS_OF_ROLE,
        rows: sorted(rows, &[3]),
    }
}

/// `SHOW GRANTS OF DATABASE ROLE`: the roles and database roles it is granted
/// to, by name.
fn holders_of_database_role(grants: &[Grant], database: &str, name: &str) -> ShowResult {
    let on = Securable::database_role(database, name);
    let role = qualified(&[database, name]);
    let rows = grants
        .iter()
        .filter(|g| g.on == on)
        .map(|g| {
            vec![
                Value::timestamp_ltz(g.created_on),
                Value::text(&role),
                Value::text(g.grantee.kind()),
                Value::text(g.grantee.name()),
                Value::text(&g.granted_by),
            ]
        })
        .collect();
    ShowResult {
        columns: SHOW_GRANTS_OF_DATABASE_ROLE,
        rows: sorted(rows, &[3]),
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
    // As recorded: by type, name, grantee and privilege.
    ShowResult {
        columns: SHOW_FUTURE_GRANTS,
        rows: sorted(rows, &[2, 3, 5, 1]),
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

        /// The token of a second session, of user `OTHER`.
        fn other_session(&self) -> String {
            let credentials = Credentials {
                account: Some("acme".into()),
                user: Some("other".into()),
            };
            let login = self.svc.login(&credentials, &RequestedContext::default());
            login.unwrap().session_token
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
                Value::Number { unscaled, scale: 0 } => unscaled.to_string(),
                other => format!("{other:?}"),
            };
            let line = |row: &Vec<Value>| -> String {
                let cells: Vec<String> = at.iter().map(|i| cell(&row[*i])).collect();
                cells.join("|")
            };
            outcome.rows.iter().map(line).collect()
        }

        /// The one text a statement returns.
        fn status(&self, sql: &str) -> String {
            match self.run(sql).rows.as_slice() {
                [row] => match row.as_slice() {
                    [Value::Text(text)] => text.clone(),
                    other => panic!("{sql}: {other:?}"),
                },
                other => panic!("{sql}: {other:?}"),
            }
        }

        fn column_names(&self, sql: &str) -> Vec<String> {
            let outcome = self.run(sql);
            outcome.columns.into_iter().map(|c| c.name).collect()
        }
    }

    const REVOKED_1: &str = "Statement executed successfully. 1 objects affected.";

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
                "SELECT|TABLE|DB.PUBLIC.T|ROLE|R|false|SYSADMIN",
                "OWNERSHIP|TABLE|DB.PUBLIC.T|ROLE|SYSADMIN|true|SYSADMIN"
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
                "granted_by",
                "granted_by_role_type"
            ]
        );
        // A view is granted on like a table, with or without the type.
        f.run("grant select on db.public.v to r");
        f.run("grant references on table v to role r");
        assert_eq!(
            f.rows(
                "show grants on view v",
                &["privilege", "granted_on", "name"]
            ),
            [
                "REFERENCES|VIEW|DB.PUBLIC.V",
                "SELECT|VIEW|DB.PUBLIC.V",
                "OWNERSHIP|VIEW|DB.PUBLIC.V"
            ]
        );
        // The word VIEW finds a table too.
        f.run("grant insert on view t to role r");
        assert_eq!(
            f.rows("show grants on t", &["privilege", "granted_on"]),
            ["INSERT|TABLE", "SELECT|TABLE", "OWNERSHIP|TABLE"]
        );
        assert_eq!(f.status("revoke insert on t from r"), REVOKED_1);
        let revoked = f.run("revoke select on db.public.t from \"R\"");
        assert_eq!(revoked.kind, StatementKind::Revoke);
        assert_eq!(f.rows("show grants on t", ON).len(), 1);
        assert_eq!(revoked.rows, [[Value::text(REVOKED_1)]]);
        // Revoking what is not granted is fine.
        assert_eq!(
            f.status("revoke select on db.public.t from r"),
            "Statement executed successfully. 0 objects affected."
        );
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
        // Sorted by type, name and privilege; a quoted name before a plain one.
        assert_eq!(
            to,
            [
                "CREATE WAREHOUSE|ACCOUNT|ACME|false",
                "MONITOR USAGE|ACCOUNT|ACME|false",
                "USAGE|DATABASE|DB|false",
                "CREATE TABLE|SCHEMA|DB.PUBLIC|true",
                "USAGE|SCHEMA|DB.PUBLIC|true",
                "READ|STAGE|DB.PUBLIC.EXT|false",
                "USAGE|STAGE|DB.PUBLIC.EXT|false",
                "WRITE|STAGE|DB.PUBLIC.EXT|false",
                "READ|STAGE|DB.PUBLIC.ST|false",
                "WRITE|STAGE|DB.PUBLIC.ST|false",
                "SELECT|TABLE|DB.PUBLIC.\"lower\"|false",
                "SELECT|TABLE|DB.PUBLIC.T|true",
                "APPLYBUDGET|WAREHOUSE|WH|false",
                "MANAGE ATTACHED TABLES|WAREHOUSE|WH|false",
                "MODIFY|WAREHOUSE|WH|false",
                "MONITOR|WAREHOUSE|WH|false",
                "OPERATE|WAREHOUSE|WH|false",
                "USAGE|WAREHOUSE|WH|false",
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
        let option = "revoke grant option for select on t from role r";
        assert_eq!(f.status(option), REVOKED_1);
        assert_eq!(
            f.status(option),
            "Statement executed successfully. 0 objects affected."
        );
        assert_eq!(
            f.rows("show grants on t", &["privilege", "grant_option"])[0],
            "SELECT|false"
        );
        assert_eq!(
            f.status("revoke all on warehouse wh from role r"),
            "Statement executed successfully. 6 objects affected."
        );
        assert_eq!(f.rows("show grants on warehouse wh", ON).len(), 1);
        // The owner of what a role made is shown as OWNERSHIP.
        assert_eq!(
            f.rows(
                "show grants to role sysadmin",
                &["privilege", "granted_on", "name"]
            )[..5],
            [
                "OWNERSHIP|DATABASE|DB",
                "OWNERSHIP|ROLE|R",
                "OWNERSHIP|ROLE|R2",
                "OWNERSHIP|SCHEMA|DB.PUBLIC",
                "OWNERSHIP|STAGE|DB.PUBLIC.EXT"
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
        assert_eq!(
            f.status("grant select, insert on all tables in database db to role r2"),
            "Statement executed successfully. 2 objects affected."
        );
        // Objects, not grants: OTHER.O1 lost two of them.
        f.run("revoke all on table t from role r2");
        assert_eq!(
            f.status("revoke all on all tables in database db from role r2"),
            REVOKED_1
        );
        f.run("grant select on all views in database db to role r");
        f.run("grant usage on all schemas in database db to role r");
        let names = |f: &Fixture| f.rows("show grants to role r", &["privilege", "name"]);
        assert_eq!(
            names(&f),
            [
                "USAGE|DB.OTHER",
                "USAGE|DB.PUBLIC",
                "SELECT|DB.PUBLIC.T",
                "SELECT|DB.PUBLIC.V"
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
                "INSERT|TABLE|DB.PUBLIC.<TABLE>|ROLE|R|false",
                "SELECT|TABLE|DB.PUBLIC.<TABLE>|ROLE|R|false"
            ]
        );
        assert_eq!(
            f.rows("show future grants in database db", future),
            [
                "USAGE|SCHEMA|DB.<SCHEMA>|ROLE|R2|true",
                "SELECT|TABLE|DB.<TABLE>|ROLE|R2|false",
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
            )[..2],
            ["INSERT|R", "SELECT|R"]
        );
        assert_eq!(
            f.rows("show grants on db.s3.t3", &["privilege", "grantee_name"])[..1],
            ["SELECT|R2"]
        );
        assert_eq!(
            f.rows(
                "show grants on schema db.s3",
                &["privilege", "grantee_name", "grant_option"]
            )[..1],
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
                "R|USER|TESTER|SYSADMIN",
                "R|USER|U|SYSADMIN"
            ]
        );
        assert_eq!(
            f.column_names("show grants of role r"),
            [
                "created_on",
                "role",
                "granted_to",
                "grantee_name",
                "granted_by",
                "expires_on"
            ]
        );
        assert_eq!(
            f.column_names("show grants to user u"),
            [
                "created_on",
                "privilege",
                "granted_on",
                "name",
                "role",
                "granted_to",
                "grantee_name",
                "grant_option",
                "granted_by",
                "expires_on"
            ]
        );
        assert_eq!(
            f.rows("show grants to user u", ON),
            ["USAGE|ROLE|R|USER|U|false|SYSADMIN"]
        );
        // The roles it is granted to, not the users.
        assert_eq!(
            f.rows("show grants on role r", &["privilege", "grantee_name"]),
            ["USAGE|R2", "OWNERSHIP|SYSADMIN"]
        );
        assert_eq!(
            f.rows("show grants on role sysadmin", ON),
            Vec::<String>::new()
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
        // R: two users and one role have it. R2: SYSADMIN has it, and it has R.
        assert_eq!(f.rows("show roles", counts), ["R|2|1|0", "R2|0|1|1"]);
        // A role can't contain itself.
        let err = f.fails("grant role r2 to role r");
        assert_eq!(
            (err.code.as_str(), err.sqlstate.as_str()),
            ("003010", "42601")
        );
        assert_eq!(
            err.message,
            "SQL execution error: Circular role grants not allowed.\nGranting role R2 to R would \
             create a cycle."
        );
        for sql in [
            "grant role r to role r",
            "grant role sysadmin to role r",
            "grant role accountadmin to role r",
        ] {
            assert_eq!(f.fails(sql).code, "003010", "{sql}");
        }
        assert_eq!(f.status("revoke role r from user u"), SUCCESS);
        assert_eq!(f.status("revoke role r from role r2"), SUCCESS);
        assert_eq!(f.rows("show grants of role r", of).len(), 1);
        f.run("grant role r2 to role r");
        // Grants go with a dropped role, and the grants of it too.
        f.run("grant select on t to role r");
        f.run("drop role r");
        assert_eq!(f.rows("show grants on t", ON).len(), 1);
        assert_eq!(f.rows("show grants of role r2", of).len(), 1);
        assert_eq!(f.rows("show grants", of), Vec::<String>::new());
    }

    /// A role's grants have no dependents: what the role granted itself, or
    /// was granted, does not stop a REVOKE ROLE.
    #[test]
    fn revoking_a_role_ignores_what_it_granted_on() {
        let f = Fixture::new();
        f.run("create role r3");
        f.run("grant role r to role r2 with grant option");
        assert_eq!(
            f.rows("show grants to role r2", &["name", "grant_option"]),
            ["R|true"]
        );
        f.run("use role r2");
        f.run("grant role r to role r3");
        f.run("use role sysadmin");
        assert_eq!(
            f.status("revoke grant option for role r from role r2"),
            SUCCESS
        );
        assert_eq!(
            f.rows("show grants to role r2", &["name", "grant_option"]),
            ["R|false"]
        );
        f.run("grant role r to role r2 with grant option");
        f.run("revoke role r from role r2");
        assert_eq!(f.rows("show grants of role r", &["grantee_name"]), ["R3"]);
        f.run("revoke role r from role r3 cascade");
        assert_eq!(f.rows("show grants of role r", &["role"]).len(), 0);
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
        f.run("grant select on t to role r3");
        for sql in [
            "revoke select on t from role r",
            "revoke select on t from role r restrict",
            "revoke grant option for select on t from role r",
        ] {
            // Two grants depend on it here, and one was recorded.
            assert_eq!(f.fails(sql).code, "SNOWMOCK-0001", "{sql}");
        }
        assert_eq!(f.rows("show grants on t", ON).len(), 5);
        // Only the option, with CASCADE: what was granted on goes, the grant
        // stays, and so does what another role granted.
        f.run("revoke grant option for select on t from role r cascade");
        let left = &["grantee_name", "grant_option", "granted_by"];
        assert_eq!(
            f.rows("show grants on t", left),
            [
                "R|false|SYSADMIN",
                "R3|false|SYSADMIN",
                "SYSADMIN|true|SYSADMIN"
            ]
        );
        // Without the option, what R granted does not depend on its grant.
        f.run("use role r");
        f.run("grant select on t to role r2");
        f.run("use role sysadmin");
        assert_eq!(f.status("revoke select on t from role r"), REVOKED_1);
        assert_eq!(
            f.rows("show grants on t", left)[0],
            "R2|false|R",
            "still there"
        );
    }

    #[test]
    fn a_renamed_role_still_has_dependents() {
        let f = Fixture::new();
        f.run("grant select on t to role r with grant option");
        f.run("use role r");
        f.run("grant select on t to role r2");
        f.run("use role sysadmin");
        f.run("alter role r rename to c");
        assert_eq!(f.fails("revoke select on t from role c").code, "003935");
        f.run("revoke select on t from role c cascade");
        assert_eq!(f.rows("show grants on t", &["grantee_name"]), ["SYSADMIN"]);
    }

    /// Recorded 2026-12-30: the status of a `CASCADE` counts what it took
    /// from others too.
    #[test]
    fn a_cascade_counts_the_dependent_grants() {
        let f = Fixture::new();
        f.run("grant select on t to role r with grant option");
        f.run("use role r");
        f.run("grant select on t to role r2");
        f.run("use role sysadmin");
        assert_eq!(
            f.status("revoke select on t from role r cascade"),
            format!("{SUCCESS} 2 objects affected.")
        );
    }

    /// Recorded 2026-12-30: who gets the ownership of tables made later, and
    /// what such a table shows.
    #[test]
    fn future_ownership_of_tables_in_a_schema() {
        let f = Fixture::new();
        f.run("grant select on future tables in schema db.public to role r");
        f.run("grant select on future tables in database db to role r2");
        let give = "grant ownership on future tables in schema db.public to role r";
        let warned = format!(
            "{SUCCESS}\nWarning: Creating this schema-level future grant causes existing future \
             grants in database DB for TABLES to be ignored in schema PUBLIC."
        );
        assert_eq!(f.status(give), warned);
        let error = f.fails("grant ownership on future tables in schema db.public to role r2");
        assert_eq!(
            (
                error.code.as_str(),
                error.sqlstate.as_str(),
                error.message.as_str()
            ),
            (
                "003504",
                "01000",
                "A future grant with privilege OWNERSHIP on object type TABLE already exists in \
                 the schema."
            )
        );
        let shown = &["privilege", "name", "grantee_name", "grant_option"];
        assert_eq!(
            f.rows("show future grants in schema db.public", shown),
            [
                "OWNERSHIP|DB.PUBLIC.<TABLE>|R|false",
                "SELECT|DB.PUBLIC.<TABLE>|R|false"
            ]
        );
        f.run("create table later (id number)");
        let on = &["privilege", "grantee_name", "grant_option", "granted_by"];
        assert_eq!(
            f.rows("show grants on table later", on),
            ["OWNERSHIP|R|true|R", "SELECT|R|false|R"]
        );
        // One that doesn't hold it takes nothing away, and ALL leaves it.
        f.run("revoke ownership on future tables in schema db.public from role r2");
        f.run("revoke all on future tables in schema db.public from role r");
        assert_eq!(
            f.rows("show future grants in schema db.public", shown),
            ["OWNERSHIP|DB.PUBLIC.<TABLE>|R|false"]
        );
        f.run("revoke ownership on future tables in schema db.public from role r");
        f.run("create table last (id number)");
        assert_eq!(
            f.rows("show grants on table last", &["privilege", "grantee_name"]),
            ["SELECT|R2", "OWNERSHIP|SYSADMIN"]
        );
    }

    /// A schema with a rule of its own passes over the database's, for a
    /// temporary table too, which keeps its creator as owner.
    #[test]
    fn a_temporary_table_under_a_future_ownership_rule() {
        let f = Fixture::new();
        f.run("grant select on future tables in database db to role r2");
        f.run("grant ownership on future tables in schema db.public to role r");
        f.run("create temporary table tmp (id number)");
        assert_eq!(
            f.rows("show grants on table tmp", &["privilege", "grantee_name"]),
            ["OWNERSHIP|SYSADMIN"]
        );
    }

    /// The rule follows its role and goes with it, and a schema that is
    /// dropped and restored keeps it.
    #[test]
    fn a_future_ownership_rule_follows_names() {
        let f = Fixture::new();
        f.run("create schema s");
        f.run("grant ownership on future tables in schema db.s to role r");
        f.run("alter role r rename to c");
        f.run("drop schema s");
        f.run("undrop schema s");
        f.run("create table db.s.one (id number)");
        let owner = &["privilege", "grantee_name"];
        assert_eq!(
            f.rows("show grants on table db.s.one", owner),
            ["OWNERSHIP|C"]
        );
        f.run("drop role c");
        f.run("create table db.s.two (id number)");
        assert_eq!(
            f.rows("show grants on table db.s.two", owner),
            ["OWNERSHIP|SYSADMIN"]
        );
    }

    #[test]
    fn a_future_ownership_rule_is_stored_once() {
        let f = Fixture::new();
        let give = "grant ownership on future tables in schema db.public to role r";
        f.run(give);
        f.run("use role r2");
        f.run(give);
        assert_eq!(
            f.rows("show future grants in schema db.public", &["grantee_name"]),
            ["R"]
        );
    }

    /// Only what was recorded: tables in a schema, without a clause.
    #[test]
    fn other_future_ownership_is_refused() {
        let f = Fixture::new();
        for sql in [
            "grant ownership on future tables in database db to role r",
            "grant ownership on future views in schema db.public to role r",
            "grant ownership on future tables in schema db.public to role r copy current grants",
            "grant ownership on future tables in schema db.public to role r with grant option",
            "revoke grant option for ownership on future tables in schema db.public from role r",
            "revoke ownership on future tables in schema db.public from role r cascade",
            "revoke ownership on future tables in schema db.public from role r restrict",
        ] {
            assert_eq!(f.fails(sql).code, "SNOWMOCK-0001", "{sql}");
        }
    }

    /// Recorded 2026-12-30: a rule of a database that some schema's own rule
    /// hides is granted with a warning.
    #[test]
    fn a_future_grant_that_a_schema_hides_warns() {
        let f = Fixture::new();
        let all = "grant all on future tables in database db to role r2";
        assert_eq!(f.status(all), SUCCESS);
        f.run("grant select on future views in schema db.public to role r");
        assert_eq!(f.status(all), SUCCESS, "another type");
        f.run("grant select on future tables in schema db.public to role r");
        assert_eq!(
            f.status(all),
            format!(
                "{SUCCESS}\nWarning: This database-level future grant will be ignored in schemas \
                 that already have schema-level future grants for TABLES."
            )
        );
        assert_eq!(
            f.status("revoke all on future tables in database db from role r2"),
            SUCCESS
        );
    }

    /// Recorded 2026-12-30: one grant skipped for its one dependent grant.
    #[test]
    fn a_revoke_of_a_grant_that_was_granted_on() {
        let f = Fixture::new();
        f.run("grant select on t to role r with grant option");
        f.run("use role r");
        f.run("grant select on t to role r2");
        f.run("use role sysadmin");
        for sql in [
            "revoke select on t from role r",
            "revoke select on t from role r restrict",
            "revoke grant option for select on t from role r",
        ] {
            let error = f.fails(sql);
            assert_eq!(
                (
                    error.code.as_str(),
                    error.sqlstate.as_str(),
                    error.message.as_str()
                ),
                (
                    "003935",
                    "23001",
                    "Revoke partially executed: 0 grant(s) revoked, 1 grant(s) skipped due to \
                     dependent grants and no CASCADE is specified."
                ),
                "{sql}"
            );
        }
        assert_eq!(f.rows("show grants on t", ON).len(), 3);
    }

    /// Where more than one grant would be skipped, the error isn't recorded.
    #[test]
    fn a_revoke_of_several_grants_with_dependents_is_not_supported() {
        let f = Fixture::new();
        f.run("grant select, insert on t to role r with grant option");
        f.run("use role r");
        f.run("grant select on t to role r2");
        f.run("use role sysadmin");
        for sql in [
            "revoke select, insert on t from role r",
            "revoke select on all tables in schema db.public from role r",
        ] {
            assert_eq!(f.fails(sql).code, "SNOWMOCK-0001", "{sql}");
        }
    }

    /// Recorded 2026-12-30: with a role go the privileges it granted on an
    /// object it owned. Replacing it drops it too.
    #[test]
    fn a_dropped_role_takes_the_privileges_it_granted() {
        for end in ["drop role r", "create or replace role r"] {
            // As the owner, and with a grant option.
            for give in [
                "grant ownership on table t to role r",
                "grant select on t to role r with grant option",
            ] {
                let f = Fixture::new();
                f.run(give);
                f.run("use role r");
                f.run("grant select on t to role r2");
                f.run("use role sysadmin");
                f.run(end);
                assert_eq!(
                    f.rows("show grants on t", &["privilege", "grantee_name"]),
                    ["OWNERSHIP|SYSADMIN"],
                    "{end} after {give}"
                );
            }
        }
    }

    /// Snowflake names another grantor for these, or what it does is not
    /// recorded, so they stay.
    #[test]
    fn what_a_dropped_role_leaves_behind() {
        let f = Fixture::new();
        f.run("create role r3");
        f.run("use role r");
        // Neither the owner nor a holder of the option.
        f.run("grant select on t to role r2");
        f.run("grant select on future tables in schema db.public to role r2");
        f.run("grant role r3 to role r2");
        f.run("use role sysadmin");
        f.run("create table later (id number)");
        f.run("grant select on v to role r2");
        // A stored role with a system role's name takes nothing with it.
        f.run("create role sysadmin");
        f.run("drop role sysadmin");
        f.run("drop role r");
        for on in ["t", "later", "v"] {
            let holders = f.rows(&format!("show grants on {on}"), &["grantee_name"]);
            assert!(holders.contains(&"R2".to_string()), "{on}: {holders:?}");
        }
        assert_eq!(f.rows("show grants of role r3", &["grantee_name"]), ["R2"]);
    }

    /// An `ALTER` reads the object and writes it back whole, the owner too.
    #[test]
    fn an_alter_in_another_session_does_not_undo_a_transfer() {
        let f = Fixture::new();
        let other = f.other_session();
        let done = std::sync::atomic::AtomicBool::new(false);
        let wrong = std::thread::scope(|threads| {
            threads.spawn(|| {
                // An end, should the other side panic.
                for _ in 0..100_000 {
                    if done.load(std::sync::atomic::Ordering::Relaxed) {
                        break;
                    }
                    let alter = "alter view db.public.v set comment = 'x'";
                    if let Err(e) = f.svc.execute(&other, alter) {
                        panic!("{alter}: {}", e.error);
                    }
                }
            });
            let wrong = (0..300).find(|i| {
                let owner = if i % 2 == 0 { "R" } else { "R2" };
                f.run(&format!("grant ownership on view v to role {owner}"));
                std::thread::yield_now();
                f.rows("show grants on view v", &["grantee_name"]) != [owner]
            });
            done.store(true, std::sync::atomic::Ordering::Relaxed);
            wrong
        });
        assert_eq!(wrong, None, "the transfer that was undone");
    }

    /// `CREATE OR REPLACE` doesn't come between the reading and the writing of
    /// an `ALTER`, which would put the old object back.
    #[test]
    fn an_alter_in_another_session_does_not_undo_a_replacement() {
        let f = Fixture::new();
        let other = f.other_session();
        for (alter, show) in [
            ("alter view db.public.v set comment = 'x'", "show views"),
            (
                "alter table db.public.t add column if not exists id number",
                "show tables",
            ),
        ] {
            let done = std::sync::atomic::AtomicBool::new(false);
            let wrong = std::thread::scope(|threads| {
                threads.spawn(|| {
                    // An end, should the other side panic.
                    for _ in 0..100_000 {
                        if done.load(std::sync::atomic::Ordering::Relaxed) {
                            break;
                        }
                        if let Err(e) = f.svc.execute(&other, alter) {
                            panic!("{alter}: {}", e.error);
                        }
                    }
                });
                let wrong = (0..300).find(|i| {
                    let role = if i % 2 == 0 { "R" } else { "R2" };
                    f.run(&format!("use role {role}"));
                    f.run(match show {
                        "show views" => "create or replace view v as select 1 as n",
                        _ => "create or replace table t (id number)",
                    });
                    std::thread::yield_now();
                    f.rows(&format!("{show} in schema db.public"), &["name", "owner"])
                        .iter()
                        .all(|row| !row.ends_with(&format!("|{role}")))
                });
                done.store(true, std::sync::atomic::Ordering::Relaxed);
                wrong
            });
            assert_eq!(wrong, None, "the replacement that {alter} undid");
        }
    }

    /// The new owner is looked up, and gets the object, in one go.
    #[test]
    fn a_role_renamed_in_another_session_owns_what_it_gets() {
        let f = Fixture::new();
        let other = f.other_session();
        for i in 0..200 {
            let (old, new) = if i % 2 == 0 { ("R", "C") } else { ("C", "R") };
            std::thread::scope(|threads| {
                threads.spawn(|| {
                    let rename = format!("alter role {old} rename to {new}");
                    if let Err(e) = f.svc.execute(&other, &rename) {
                        panic!("{rename}: {}", e.error);
                    }
                });
                let grant = format!("grant ownership on view v to role {old}");
                if let Err(e) = f.svc.execute(&f.token, &grant) {
                    // The role has its new name already.
                    assert_eq!(e.error.code, "002003", "{}", e.error);
                }
            });
            let owner = f.rows("show grants on view v", &["grantee_name"]);
            assert!(owner == ["SYSADMIN"] || owner == [new], "{i}: {owner:?}");
        }
        let owner = f.rows("show grants on view v", &["grantee_name"]);
        assert_ne!(owner, ["SYSADMIN"], "no transfer succeeded");
    }

    /// Runs `mine` and `theirs` in two sessions at the same moment and returns the
    /// code of the error of each, if it has one.
    fn at_once(f: &Fixture, other: &str, mine: &str, theirs: &str) -> [Option<String>; 2] {
        let start = std::sync::Barrier::new(2);
        let run = |token: &str, sql: &str| {
            start.wait();
            f.svc.execute(token, sql).err().map(|e| e.error.code)
        };
        std::thread::scope(|threads| {
            let theirs = threads.spawn(|| run(other, theirs));
            let mine = run(&f.token, mine);
            [mine, theirs.join().unwrap()]
        })
    }

    /// The grantee is looked up, and the grant stored, in one go (#488).
    #[test]
    fn a_role_dropped_in_another_session_gets_no_grant() {
        let f = Fixture::new();
        let other = f.other_session();
        for (grant, show) in [
            (
                "grant select on table db.public.t to role gone",
                "show grants to role gone",
            ),
            ("grant role r to role gone", "show grants to role gone"),
            ("grant role gone to role r", "show grants of role gone"),
        ] {
            let mut granted = 0;
            for i in 0..200 {
                f.run("create role gone");
                // The session that comes second to the barrier goes on first:
                // each of them in turn.
                let drop = "drop role gone";
                let errors = if i % 2 == 0 {
                    at_once(&f, &other, grant, drop)
                } else {
                    let [dropped, granted] = at_once(&f, &other, drop, grant);
                    [granted, dropped]
                };
                match &errors {
                    [None, None] => granted += 1,
                    [Some(code), None] if code == "002003" => {}
                    errors => panic!("{grant}: {errors:?}"),
                }
                f.run("create role gone");
                assert_eq!(f.run(show).rows.len(), 0, "{i}: {grant}");
                f.run("drop role gone");
            }
            assert_ne!(granted, 0, "{grant} never came first");
        }
    }

    /// Of two grants that make a circle, one fails.
    #[test]
    fn two_sessions_make_no_circle_of_roles() {
        let f = Fixture::new();
        let other = f.other_session();
        for i in 0..200 {
            let mut errors = at_once(
                &f,
                &other,
                "grant role r to role r2",
                "grant role r2 to role r",
            );
            errors.sort();
            assert_eq!(errors, [None, Some("003010".into())], "{i}");
            f.run("revoke role r from role r2");
            f.run("revoke role r2 from role r");
        }
    }

    /// A table is looked up, and kept or stored with its keys, in one go (#486).
    #[test]
    fn a_schema_replaced_in_another_session_can_get_a_table() {
        let f = Fixture::new();
        let other = f.other_session();
        f.run("create schema s");
        for i in 0..200 {
            let create = "create table if not exists db.s.t (id number primary key)";
            let errors = at_once(&f, &other, create, "create or replace schema db.s");
            assert_eq!(errors, [None, None], "{i}");
            let tables = f.run("show tables in schema db.s").rows.len();
            let keys = f.run("show primary keys in schema db.s").rows.len();
            assert_eq!(tables, keys, "{i}");
        }
    }

    /// A default is looked up, and the table stored, in one go.
    #[test]
    fn a_sequence_renamed_in_another_session_stays_a_default() {
        let f = Fixture::new();
        let other = f.other_session();
        f.run("create sequence s0");
        let mut created = 0;
        for i in 0..200 {
            let (old, new) = if i % 2 == 0 {
                ("s0", "s1")
            } else {
                ("s1", "s0")
            };
            f.run("drop table if exists d");
            let made = std::thread::scope(|threads| {
                threads.spawn(|| {
                    let rename = format!("alter sequence db.public.{old} rename to {new}");
                    if let Err(e) = f.svc.execute(&other, &rename) {
                        panic!("{rename}: {}", e.error);
                    }
                });
                let table = format!("create table d (id number default {old}.nextval, n number)");
                f.svc.execute(&f.token, &table).is_ok()
            });
            if made {
                created += 1;
                f.run("insert into d (n) values (1)");
            }
        }
        assert_ne!(created, 0, "no table was created");
    }

    #[test]
    fn a_sequence_goes_on_after_a_transfer() {
        let f = Fixture::new();
        f.run("create sequence s");
        f.run("create table ids (id number autoincrement, n number)");
        f.run("select s.nextval");
        f.run("insert into ids (n) values (1)");
        f.run("grant ownership on sequence s to role r");
        f.run("grant ownership on table ids to role r");
        f.run("alter role r rename to c");
        f.run("select s.nextval");
        f.run("insert into ids (n) values (2)");
        assert_eq!(f.rows("select s.nextval as v", &["V"]), ["3"]);
        assert_eq!(
            f.rows("select id from ids order by id", &["ID"]),
            ["1", "2"]
        );
        for on in ["sequence s", "table ids"] {
            let owner = f.rows(&format!("show grants on {on}"), &["grantee_name"]);
            assert_eq!(owner, ["C"], "{on}");
        }
        let owners = "select sequence_owner from information_schema.sequences";
        assert_eq!(f.rows(owners, &["SEQUENCE_OWNER"]), ["C"]);
    }

    /// Without a clause, a grant on the object stops the transfer, also one to
    /// the role that is to own it.
    #[test]
    fn ownership_moves() {
        let f = Fixture::new();
        assert_eq!(f.status("grant ownership on table t to role r"), SUCCESS);
        assert_eq!(
            f.rows("show grants on t", ON),
            ["OWNERSHIP|TABLE|DB.PUBLIC.T|ROLE|R|true|R"]
        );
        assert_eq!(f.rows("show tables like 'T'", &["owner"]), ["R"]);
        f.run("grant ownership on t to sysadmin with grant option");
        f.run("grant select, insert on t to role r2");
        let err = f.fails("grant ownership on table t to role r");
        assert_eq!(
            (err.code.as_str(), err.sqlstate.as_str()),
            ("003036", "23001")
        );
        assert_eq!(
            err.message,
            "SQL execution error: Dependent grant of privilege 'INSERT' on securable \
             'DB.PUBLIC.T' to role 'R2' exists.  It must be revoked first.  More than one \
             dependent grant may exist: use 'SHOW GRANTS' command to view them.  To revoke all \
             dependent grants while transferring object ownership, use convenience command \
             'GRANT OWNERSHIP ON <target_objects> TO <target_role> REVOKE CURRENT GRANTS'."
        );
        // To its owner it changes nothing, so no grant is in the way.
        f.run("grant ownership on table t to role sysadmin");
        assert_eq!(f.rows("show grants on t", ON).len(), 3);
        f.run("grant ownership on table t to role r copy current grants");
        let who = &["privilege", "grantee_name", "granted_by"];
        assert_eq!(
            f.rows("show grants on t", who),
            ["OWNERSHIP|R|R", "INSERT|R2|R", "SELECT|R2|R"]
        );
        f.run("grant ownership on table t to role r2 revoke current grants");
        assert_eq!(f.rows("show grants on t", who), ["OWNERSHIP|R2|R2"]);
        f.run("grant select on t to role r");
        assert_eq!(f.fails("grant ownership on t to role r").code, "003036");
        // Also for its owner, REVOKE CURRENT GRANTS takes them.
        f.run("grant ownership on t to role r2 revoke current grants");
        assert_eq!(f.rows("show grants on t", who), ["OWNERSHIP|R2|R2"]);
    }

    #[test]
    fn ownership_of_other_objects() {
        let f = Fixture::new();
        f.run("create stage st");
        f.run("create warehouse wh");
        for on in [
            "database db",
            "schema db.public",
            "view v",
            "table v",
            "stage st",
            "warehouse wh",
            "role r2",
        ] {
            assert_eq!(
                f.status(&format!("grant ownership on {on} to role r")),
                SUCCESS,
                "{on}"
            );
        }
        assert_eq!(
            f.rows("show grants to role r", &["privilege", "name"]),
            [
                "OWNERSHIP|DB",
                "OWNERSHIP|R2",
                "OWNERSHIP|DB.PUBLIC",
                "OWNERSHIP|DB.PUBLIC.ST",
                "OWNERSHIP|DB.PUBLIC.V",
                "OWNERSHIP|WH"
            ]
        );
        f.run("create role r3");
        f.run("grant role r3 to role r2");
        let err = f.fails("grant ownership on role r3 to role r");
        assert!(
            err.message
                .contains("privilege 'USAGE' on securable 'R3' to role 'R2'")
        );
    }

    /// All of them, or none when a grant on one is in the way.
    #[test]
    fn ownership_of_all_objects_in_a_schema() {
        let f = Fixture::new();
        f.run("create table t2 (id number)");
        f.run("grant select on t2 to role r2");
        let all = "grant ownership on all tables in schema public to role r";
        assert_eq!(f.fails(all).code, "003036");
        assert_eq!(f.rows("show grants to role r", ON), Vec::<String>::new());
        let two = "Statement executed successfully. 2 objects affected.";
        assert_eq!(f.status(&format!("{all} copy current grants")), two);
        assert_eq!(f.status(all), two, "they are R's already");
        assert_eq!(
            f.rows("show grants to role r", &["privilege", "name"]),
            ["OWNERSHIP|DB.PUBLIC.T", "OWNERSHIP|DB.PUBLIC.T2"]
        );
        let err = f.fails("grant ownership on all pipes in schema public to role r");
        assert_eq!(err.code, "003111");
    }

    #[test]
    fn ownership_errors() {
        let f = Fixture::new();
        for (sql, code) in [
            ("revoke ownership on table t from role sysadmin", "003937"),
            (
                "revoke grant option for ownership on table t from role r",
                "003937",
            ),
            ("grant ownership on table t to role nobody", "002003"),
            ("grant ownership on table nope to role r", "002003"),
            ("grant ownership on table t to user tester", "511501"),
        ] {
            assert_eq!(f.fails(sql).code, code, "{sql}");
        }
        assert_eq!(f.rows("show grants on t", &["grantee_name"]), ["SYSADMIN"]);
    }

    fn owners(f: &Fixture) -> Vec<String> {
        ["database db", "table t", "view v"]
            .iter()
            .flat_map(|on| f.rows(&format!("show grants on {on}"), &["grantee_name"]))
            .collect()
    }

    /// The role that drops or replaces a role gets its objects; a renamed role
    /// keeps them.
    #[test]
    fn ownership_when_the_role_changes() {
        let f = Fixture::new();
        f.run("grant ownership on table t to role r");
        f.run("grant ownership on view v to role r");
        f.run("alter role r rename to c");
        assert_eq!(owners(&f), ["SYSADMIN", "C", "C"]);
        f.run("drop role if exists nobody");
        f.run("use role r2");
        f.run("drop role c");
        assert_eq!(owners(&f), ["SYSADMIN", "R2", "R2"]);
        f.run("create role r");
        f.run("grant ownership on table t to role r");
        f.run("create role if not exists r");
        assert_eq!(owners(&f), ["SYSADMIN", "R", "R2"]);
        f.run("create or replace role r");
        assert_eq!(owners(&f), ["SYSADMIN", "R2", "R2"]);
    }

    /// A stored role with the name of a system role is not that role, which
    /// keeps its objects.
    #[test]
    fn a_system_role_keeps_its_objects() {
        let f = Fixture::new();
        let all = ["SYSADMIN", "SYSADMIN", "SYSADMIN"];
        f.run("use role r2");
        for sql in [
            "create role sysadmin",
            "create or replace role sysadmin",
            "alter role sysadmin rename to c",
            "drop role c",
            "create role sysadmin",
            "drop role sysadmin",
        ] {
            f.run(sql);
            assert_eq!(owners(&f), all, "{sql}");
        }
        f.run("use role sysadmin");
        f.run("create role sysadmin");
        f.run("alter role sysadmin rename to c");
        f.run("create table later (id number)");
        assert_eq!(
            f.rows("show grants on later", &["grantee_name"]),
            ["SYSADMIN"]
        );
    }

    #[test]
    fn a_session_keeps_its_renamed_role() {
        let f = Fixture::new();
        f.run("use role r");
        f.run("alter role r rename to c");
        f.run("create table later (id number)");
        assert_eq!(f.rows("show grants on later", &["grantee_name"]), ["C"]);
        f.run("use role r2");
        f.run("drop role c");
        assert_eq!(f.rows("show grants on later", &["grantee_name"]), ["R2"]);
    }

    /// The table's rows, and the transaction, are not touched.
    #[test]
    fn a_transfer_keeps_the_rows() {
        let f = Fixture::new();
        f.run("insert into t values (1)");
        f.run("begin");
        f.run("insert into t values (2)");
        f.run("grant ownership on table t to role r");
        assert_eq!(f.run("select id from t").rows.len(), 2);
        f.run("rollback");
        assert_eq!(f.run("select id from t").rows.len(), 1);
        assert_eq!(f.rows("show grants on t", &["grantee_name"]), ["R"]);
    }

    #[test]
    fn the_information_schema_has_the_roles_of_the_session() {
        let f = Fixture::new();
        let rows = |sql: &str| {
            let rows = f.run(sql).rows;
            let text = |v: &Value| match v {
                Value::Text(s) => s.clone(),
                _ => "-".to_string(),
            };
            let rows = rows.iter().map(|r| r.iter().map(text).collect::<Vec<_>>());
            rows.map(|r| r.join("|")).collect::<Vec<_>>().join(" ")
        };
        let enabled = "select * from db.information_schema.enabled_roles order by 1";
        assert_eq!(rows(enabled), "PUBLIC|- SYSADMIN|-");
        f.run("grant role r to role r2");
        f.run("grant role r2 to user tester");
        f.run("grant role sysadmin to role r");
        f.run("use role r2");
        assert_eq!(rows(enabled), "PUBLIC|- R|SYSADMIN R2|SYSADMIN SYSADMIN|-");
        assert_eq!(
            rows("select * from db.information_schema.applicable_roles order by 1, 2"),
            "R|SYSADMIN|-|NO R2|R|SYSADMIN|NO TESTER|PUBLIC|-|NO TESTER|R2|SYSADMIN|NO"
        );
        f.run("use role accountadmin");
        assert_eq!(
            rows("select role_name from db.information_schema.enabled_roles order by 1"),
            "ACCOUNTADMIN PUBLIC SECURITYADMIN SYSADMIN USERADMIN"
        );
    }

    #[test]
    fn secondary_roles_of_the_session() {
        let f = Fixture::new();
        let current = |f: &Fixture| f.status("select current_secondary_roles()");
        // All roles of the user, whenever the function runs.
        assert_eq!(current(&f), r#"{"roles":"","value":"ALL"}"#);
        f.run("grant role r2 to user tester");
        f.run("grant role r to user tester");
        f.run("grant role sysadmin to role r");
        assert_eq!(current(&f), r#"{"roles":"R,R2","value":"ALL"}"#);
        assert_eq!(f.status("use secondary roles none"), SUCCESS);
        assert_eq!(current(&f), r#"{"roles":"","value":""}"#);
        // A statement that fails, or is only described, changes nothing.
        let err = f.fails("use secondary roles r, nobody");
        assert_eq!(
            (err.code.as_str(), err.sqlstate.as_str()),
            ("002043", "02000")
        );
        let binds = std::collections::BTreeMap::new();
        f.svc
            .describe(&f.token, "use secondary roles all", &binds)
            .unwrap();
        assert_eq!(current(&f), r#"{"roles":"","value":""}"#);
        f.run("use secondary roles all");
        f.fails("use secondary roles nobody");
        assert_eq!(current(&f), r#"{"roles":"R,R2","value":"ALL"}"#);
        f.run("set mine = current_secondary_roles()");
        assert_eq!(
            f.status("select $mine"),
            r#"{"roles":"R,R2","value":"ALL"}"#
        );
    }

    /// Recorded 2026-12-30: `value` has the names in the order written, `roles` the other
    /// way round, the primary role among them; a change of the primary role
    /// keeps the list.
    #[test]
    fn a_list_of_secondary_roles() {
        let f = Fixture::new();
        let current = |f: &Fixture| f.status("select current_secondary_roles()");
        assert_eq!(f.status("use secondary roles r"), SUCCESS);
        assert_eq!(current(&f), r#"{"roles":"R","value":"R"}"#);
        f.run("use secondary roles r, R2");
        let both = r#"{"roles":"R2,R","value":"R,R2"}"#;
        assert_eq!(current(&f), both);
        f.run("use role r2");
        assert_eq!(current(&f), both);
        // They count for the session, with the roles below them.
        let in_session = "select iff(is_role_in_session('below'), 'yes', 'no')";
        f.run("create role below");
        f.run("grant role below to role r");
        assert_eq!(f.status(in_session), "yes");
        f.run("use secondary roles none");
        assert_eq!(f.status(in_session), "no");
    }

    /// Recorded 2026-12-30: under `ALL` the primary role is not listed.
    #[test]
    fn all_secondary_roles_leave_out_the_primary_one() {
        let f = Fixture::new();
        f.run("grant role r to user tester");
        f.run("grant role r2 to user tester");
        f.run("use role r");
        assert_eq!(
            f.status("select current_secondary_roles()"),
            r#"{"roles":"R2","value":"ALL"}"#
        );
    }

    /// `DEFAULT_SECONDARY_ROLES` of a stored user is what a login starts with.
    #[test]
    fn a_users_default_secondary_roles() {
        let mut f = Fixture::new();
        for (default, value) in [("('ALL')", "ALL"), ("()", "")] {
            f.run(&format!(
                "create or replace user bob default_secondary_roles = {default}"
            ));
            let login = f.svc.login(
                &Credentials {
                    account: Some("acme".into()),
                    user: Some("bob".into()),
                },
                &RequestedContext::default(),
            );
            let admin = std::mem::replace(&mut f.token, login.unwrap().session_token);
            assert_eq!(
                f.status("select current_secondary_roles()"),
                format!(r#"{{"roles":"","value":"{value}"}}"#),
                "{default}"
            );
            f.token = admin;
        }
    }

    /// `TESTER` can hold a role before a user of that name is stored.
    #[test]
    fn a_user_renamed_to_the_sessions_has_each_role_once() {
        let f = Fixture::new();
        f.run("grant role r to user tester");
        f.run("create user u");
        f.run("grant role r to user u");
        f.run("alter user u rename to tester");
        assert_eq!(
            f.rows("show grants of role r", &["grantee_name"]),
            ["TESTER"]
        );
    }

    #[test]
    fn a_dependent_with_another_grant_option_keeps_its_grants() {
        let f = Fixture::new();
        f.run("create role r3");
        f.run("grant select on t to role r with grant option");
        f.run("grant select on t to role r2 with grant option");
        f.run("use role r");
        f.run("grant select on t to role r2 with grant option");
        f.run("use role r2");
        f.run("grant select on t to role r3");
        f.run("use role sysadmin");
        f.run("revoke select on t from role r cascade");
        assert_eq!(
            f.rows("show grants on t", &["grantee_name", "granted_by"]),
            ["R2|SYSADMIN", "R3|R2", "SYSADMIN|SYSADMIN"]
        );
    }

    /// `WRITE` is never held without `READ`, and an internal stage has no
    /// `USAGE`. `ON ALL STAGES` passes over the stages where that fails.
    #[test]
    fn privileges_on_stages() {
        let f = Fixture::new();
        f.run("create stage st");
        f.run("create stage ext url = 's3://bucket/path'");
        let code = |sql: &str| {
            let err = f.fails(sql);
            assert_eq!(err.sqlstate, "42601", "{sql}");
            err.code
        };
        assert_eq!(code("grant usage on stage st to role r"), "003038");
        assert_eq!(code("grant write on stage st to role r"), "003040");
        let err = f.fails("grant write on stage ext to role r");
        assert_eq!(
            err.message,
            "SQL Compilation error:\nInvalid grant/revoke order for an external staging \
             location. If granting WRITE, must grant READ first. If revoking READ, must revoke \
             WRITE first."
        );
        let none = "Statement executed successfully. 0 objects affected.";
        assert_eq!(
            f.status("grant write on all stages in schema public to role r"),
            none
        );
        assert_eq!(
            f.status("grant usage on all stages in schema public to role r"),
            "Statement executed successfully. 1 objects affected."
        );
        f.run("grant write, read on stage st to role r");
        assert_eq!(code("revoke read on stage st from role r"), "003040");
        assert_eq!(f.status("revoke usage on stage st from role r"), none);
        assert_eq!(f.status("revoke write on stage st from role r"), REVOKED_1);
        f.run("grant write on stage st to role r");
        assert_eq!(
            f.status("revoke read, write on stage st from role r"),
            "Statement executed successfully. 2 objects affected."
        );
    }

    /// The privilege is checked although there is no object to grant it on.
    #[test]
    fn a_wrong_privilege_fails_on_an_empty_schema() {
        let f = Fixture::new();
        f.run("create schema empty");
        for (sql, code) in [
            (
                "grant usage on all tables in schema empty to role r",
                "003008",
            ),
            (
                "revoke usage on all tables in schema empty from role r",
                "003008",
            ),
            (
                "grant usage on future tables in schema empty to role r",
                "003008",
            ),
            (
                "grant fly on all tables in schema empty to role r",
                "001003",
            ),
            (
                "grant select on all tables in schema nos to role r",
                "002003",
            ),
        ] {
            assert_eq!(f.fails(sql).code, code, "{sql}");
        }
        assert_eq!(
            f.status("grant select on all tables in schema empty to role r"),
            "Statement executed successfully. 0 objects affected."
        );
    }

    /// Snowflake looks for the object, then the grantee, then at the privilege.
    #[test]
    fn privileges_that_do_not_fit() {
        let f = Fixture::new();
        f.run("create file format ff type = csv");
        for (sql, code, sqlstate, message) in [
            (
                "grant usage on table t to role r",
                "003008",
                "42601",
                "SQL compilation error:\nInvalid object type 'TABLE' for privilege 'USAGE'.",
            ),
            (
                "grant select, usage on view v to role r",
                "003008",
                "42601",
                "SQL compilation error:\nInvalid object type 'TABLE' for privilege 'USAGE'.",
            ),
            (
                "grant select on file format ff to role r",
                "003008",
                "42601",
                "SQL compilation error:\nInvalid object type 'FILE_FORMAT' for privilege 'SELECT'.",
            ),
            (
                "grant create table on account to role r",
                "003008",
                "42601",
                "SQL compilation error:\nInvalid object type 'ACCOUNT' for privilege 'CREATE TABLE'.",
            ),
            (
                "grant create banana on schema public to role r",
                "398014",
                "02000",
                "SQL compilation error: Object type or Class 'BANANA' does not exist or not \
                 authorized.",
            ),
            (
                "grant select, ownership on table t to role r",
                "003950",
                "42601",
                "Cannot specify OWNERSHIP in privilege list.",
            ),
            (
                "grant ownership, select on table t to role r",
                "003950",
                "42601",
                "Cannot specify OWNERSHIP in privilege list.",
            ),
            (
                "grant usage on role r2 to role r",
                "391811",
                "0A000",
                "Unsupported feature GRANT/REVOKE USAGE ON ROLE'.",
            ),
            (
                "grant imported privileges on database db to role r",
                "003022",
                "0A000",
                "SQL compilation error:\nDatabase 'DB' was not imported from a share.",
            ),
            (
                "grant usage on table nope to role nobody",
                "002003",
                "42S02",
                "SQL compilation error:\nTable 'NOPE' does not exist or not authorized.",
            ),
            (
                "grant usage on table t to role nobody",
                "002003",
                "02000",
                "SQL compilation error:\nRole 'NOBODY' does not exist or not authorized.",
            ),
        ] {
            let err = f.fails(sql);
            assert_eq!(
                (
                    err.code.as_str(),
                    err.sqlstate.as_str(),
                    err.message.as_str()
                ),
                (code, sqlstate, message),
                "{sql}"
            );
        }
        // Nothing was stored by a statement that failed half-way.
        assert_eq!(f.rows("show grants to role r", ON), Vec::<String>::new());
        // ALL on the account is the recorded list.
        f.run("grant all on account to role r");
        assert_eq!(f.rows("show grants on account", ON).len(), 133);
    }

    #[test]
    fn information_schema_takes_no_grants() {
        let f = Fixture::new();
        for sql in [
            "grant usage on schema db.information_schema to role r",
            "grant select on future tables in schema db.information_schema to role r",
        ] {
            assert_eq!(f.fails(sql).code, "002003", "{sql}");
        }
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
                "SQL compilation error:\nTable 'NOPE' does not exist or not authorized.",
            ),
            (
                "show grants on nope",
                "002003",
                "SQL compilation error:\nObject 'NOPE' does not exist or not authorized.",
            ),
            (
                "show grants on view public.nope",
                "002003",
                "SQL compilation error:\nView 'DB.PUBLIC.NOPE' does not exist or not authorized.",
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
        for sql in [
            "grant ownership on account to role r",
            "grant ownership on role sysadmin to role r",
            "grant ownership on future tables in database db to role r",
            "grant monitor on role r2 to role r",
        ] {
            assert_eq!(f.fails(sql).code, "SNOWMOCK-0001", "{sql}");
        }
        // Nothing was stored by a statement that failed half-way.
        assert_eq!(f.rows("show grants to role r", ON), Vec::<String>::new());
        // System roles are not stored objects, and can be granted to. Storing
        // one, as a setup script may ask, keeps their grants.
        f.run("grant select on t to role public");
        f.run("grant role r to role accountadmin");
        f.run("grant role sysadmin to user tester");
        f.run("grant role r2 to role sysadmin");
        f.run("create role if not exists sysadmin");
        assert_eq!(f.rows("show grants of role sysadmin", &["role"]).len(), 1);
        assert_eq!(
            f.rows("show grants of role r2", &["grantee_name"]),
            ["SYSADMIN"]
        );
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
            ["DB", "DB.PUBLIC", "DB.PUBLIC.T9"]
        );
        f.run("create or replace table t9 (id number)");
        assert_eq!(
            f.rows("show grants to role r", &["name"]),
            ["DB", "DB.PUBLIC"]
        );
        f.run("alter role r rename to r_new");
        assert_eq!(
            f.rows("show grants to role r_new", &["name", "grantee_name"]),
            ["DB|R_NEW", "DB.PUBLIC|R_NEW"]
        );
        f.run("drop database db");
        assert_eq!(
            f.rows("show grants to role r_new", ON),
            Vec::<String>::new()
        );
    }

    /// Recorded on Snowflake: the rollback undoes the insert before the
    /// statement, and not the statement.
    #[test]
    fn a_grant_stands_outside_the_open_transaction() {
        let f = Fixture::new();
        for (sql, grants) in [
            ("grant select on t to role r", 2),
            ("revoke select on t from role r", 1),
            ("grant role r to role r2", 1),
        ] {
            f.run("begin");
            f.run("insert into t values (1)");
            f.run(sql);
            f.run("rollback");
            assert_eq!(f.run("select id from t").rows.len(), 0, "{sql}");
            assert_eq!(f.rows("show grants on t", ON).len(), grants, "{sql}");
        }
        assert_eq!(f.rows("show grants of role r", &["role"]).len(), 1);
        f.run("begin");
        f.run("insert into t values (1)");
        f.run("grant select on t to role r");
        f.run("commit");
        assert_eq!(f.run("select id from t").rows.len(), 1);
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

    /// Recorded 2026-12-26 (#431).
    #[test]
    fn copy_grants_keeps_the_grants() {
        let f = Fixture::new();
        for sql in [
            "create function f() returns int as '1'",
            "grant select on table t to role r with grant option",
            "grant select on view v to role r",
            "grant insert on future tables in schema db.public to role r2",
        ] {
            f.run(sql);
        }
        let held = |object: &str| {
            f.rows(
                &format!("show grants on {object}"),
                &["privilege", "grantee_name", "grant_option"],
            )
        };
        let table = held("table t");
        for sql in [
            "create or replace table t (id number) copy grants",
            "create or replace transient table t copy grants as (select 1 as id)",
            "create or replace table t like t copy grants",
        ] {
            f.run(sql);
            assert_eq!(held("table t"), table, "{sql}");
        }
        for sql in [
            "create or replace view v copy grants as select 2 as a",
            "create or replace view v (a) copy grants as select 3",
        ] {
            f.run(sql);
            assert!(
                held("view v").contains(&"SELECT|R|true".to_string())
                    || held("view v").contains(&"SELECT|R|false".to_string()),
                "{sql}"
            );
        }
        // A new table takes the source's grants and not the future ones.
        f.run("create table u like t copy grants");
        assert_eq!(held("table u"), table);
        // Over a table with grants of its own, both, here also the one that the
        // future grant gave it.
        f.run("create table s (id number)");
        f.run("grant delete on table s to role r");
        f.run("create or replace table s like t copy grants");
        assert_eq!(held("table s").len(), table.len() + 2);
        // With nothing to copy from, the future grants apply.
        f.run("create or replace table fresh (id number) copy grants");
        assert!(
            held("table fresh")
                .iter()
                .any(|g| g.starts_with("INSERT|R2"))
        );
        // Without the clause the grants go.
        f.run("create or replace view v as select 1 as a");
        assert_eq!(held("view v").len(), 1);
        for (sql, advice) in [
            ("create table w (id number) copy grants", ""),
            ("create table if not exists t copy grants as select 1 a", ""),
            ("create view w copy grants as select 1 a", ""),
            ("create view if not exists w copy grants as select 1 a", ""),
            (
                "create function g() copy grants returns int as '1'",
                " Please use OR REPLACE",
            ),
        ] {
            let err = f.fails(sql);
            assert_eq!(
                (err.code.as_str(), err.sqlstate.as_str()),
                ("002008", "55000"),
                "{sql}"
            );
            assert!(
                err.message.ends_with(&format!("source object.{advice}")),
                "{sql}: {}",
                err.message
            );
        }
        f.run("create or replace function f() copy grants returns int as '2'");
        f.run("create temporary table tmp (id number)");
        f.run("grant select on table tmp to role r");
        f.run("create or replace temporary table tmp (id number) copy grants");
        assert!(held("table tmp").iter().any(|g| g.starts_with("SELECT|R")));
        // By name, the grants of a temporary table and of a permanent one that
        // it hides can't be told apart, so this is refused.
        f.run("create temporary table u (id number)");
        for sql in [
            "create or replace table u (id number) copy grants",
            "create temporary table if not exists s like t copy grants",
            "create or replace temporary table s (id number) copy grants",
        ] {
            assert_eq!(f.fails(sql).code, "SNOWMOCK-0001", "{sql}");
        }
        // The words of an alert's action are not the alert's clause.
        f.run(
            "create alert al warehouse = w schedule = '1 minute' if (exists (select 1)) then \
             create table z like t copy grants",
        );
    }
}
