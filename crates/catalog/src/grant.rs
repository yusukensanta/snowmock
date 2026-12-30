//! Grants: which privilege on what was granted to whom, and by whom.
//!
//! Grants are stored and shown, and nothing checks them: any role can do
//! anything (see `docs/internals/grants.md`). The owner of an object is not a
//! grant here; it is the `owner` of the object.
//!
//! Both stores keep a plain list of [`Grant`]s in the order they were made and
//! change it with the functions of this module, so that what follows a dropped,
//! renamed or newly created object is the same in both.

use snowmock_core::Timestamp;

use crate::object::ObjectKey;
use crate::show::{ShowColumn, ltz, text};

/// [`ObjectKey::kind`] of a database as a securable.
pub const DATABASE: &str = "DATABASE";
/// [`ObjectKey::kind`] of a schema as a securable.
pub const SCHEMA: &str = "SCHEMA";
/// [`ObjectKey::kind`] of a table as a securable.
pub const TABLE: &str = "TABLE";
/// [`ObjectKey::kind`] of a role, and the kind of a role granted to a grantee.
pub const ROLE: &str = "ROLE";
/// [`ObjectKey::kind`] of a database role.
pub const DATABASE_ROLE: &str = "DATABASE ROLE";
/// [`ObjectKey::kind`] of a user.
pub const USER: &str = "USER";
/// The privilege of a future grant that gives new tables their owner. On an
/// object that exists, ownership is not a grant.
pub const OWNERSHIP: &str = "OWNERSHIP";
/// The privilege a role granted to a role or user is shown as.
pub const USAGE: &str = "USAGE";

/// Who holds a grant. Names are canonical.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Grantee {
    /// An account role.
    Role(String),
    /// A user.
    User(String),
    /// A database role.
    DatabaseRole {
        /// The database it is in.
        database: String,
        /// Its name.
        name: String,
    },
}

impl Grantee {
    /// A database role.
    #[must_use]
    pub fn database_role(database: &str, name: &str) -> Self {
        Self::DatabaseRole {
            database: database.to_string(),
            name: name.to_string(),
        }
    }

    /// The grantee's name, without the database of a database role.
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::Role(name) | Self::User(name) | Self::DatabaseRole { name, .. } => name,
        }
    }

    /// `ROLE`, `USER` or `DATABASE_ROLE`, as `SHOW GRANTS` prints it in `granted_to`.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Role(_) => ROLE,
            Self::User(_) => USER,
            Self::DatabaseRole { .. } => "DATABASE_ROLE",
        }
    }
}

/// What a privilege is granted on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Securable {
    /// The account (`ON ACCOUNT`).
    Account,
    /// One object. Databases, schemas and tables use the kinds [`DATABASE`],
    /// [`SCHEMA`] and [`TABLE`]; every other object its storage type. A role
    /// granted to a grantee is `USAGE` on the role.
    Object(ObjectKey),
    /// Objects of one type that are created later in a schema or database
    /// (`ON FUTURE <plural> IN ...`).
    Future {
        /// The type, as [`ObjectKey::kind`] has it.
        kind: String,
        /// The database.
        database: String,
        /// The schema, for `IN SCHEMA`.
        schema: Option<String>,
    },
}

impl Securable {
    /// A database.
    #[must_use]
    pub fn database(name: &str) -> Self {
        Self::Object(account_key(DATABASE, name))
    }

    /// A schema.
    #[must_use]
    pub fn schema(database: &str, name: &str) -> Self {
        Self::Object(schema_key(database, name))
    }

    /// A table.
    #[must_use]
    pub fn table(database: &str, schema: &str, name: &str) -> Self {
        Self::Object(table_key(database, schema, name))
    }

    /// A role, as what `GRANT ROLE` grants.
    #[must_use]
    pub fn role(name: &str) -> Self {
        Self::Object(account_key(ROLE, name))
    }

    /// A database role, as what `GRANT DATABASE ROLE` grants.
    #[must_use]
    pub fn database_role(database: &str, name: &str) -> Self {
        Self::Object(ObjectKey {
            database: Some(database.to_string()),
            ..account_key(DATABASE_ROLE, name)
        })
    }
}

impl Grant {
    /// Whether it is a rule that gives new objects their owner.
    pub(crate) fn of_a_future_owner(&self) -> bool {
        self.privilege == OWNERSHIP && matches!(self.on, Securable::Future { .. })
    }

    /// Whether it is to or of a database role. `SqliteStore` keeps these in
    /// tables of their own, which versions up to v0.17.0 don't read.
    pub(crate) fn of_a_database_role(&self) -> bool {
        matches!(self.grantee, Grantee::DatabaseRole { .. })
            || matches!(&self.on, Securable::Object(key) if key.kind == DATABASE_ROLE)
    }
}

/// The key of an account-level object of `kind`.
#[must_use]
pub fn account_key(kind: &str, name: &str) -> ObjectKey {
    ObjectKey {
        kind: kind.to_string(),
        database: None,
        schema: None,
        name: name.to_string(),
        signature: String::new(),
    }
}

/// The key of a schema as a securable.
#[must_use]
pub fn schema_key(database: &str, name: &str) -> ObjectKey {
    ObjectKey {
        database: Some(database.to_string()),
        ..account_key(SCHEMA, name)
    }
}

/// The key of a table as a securable.
#[must_use]
pub fn table_key(database: &str, schema: &str, name: &str) -> ObjectKey {
    ObjectKey {
        database: Some(database.to_string()),
        schema: Some(schema.to_string()),
        ..account_key(TABLE, name)
    }
}

/// One grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grant {
    /// The privilege, upper-case with single spaces (`SELECT`, `CREATE TABLE`).
    pub privilege: String,
    /// What it is on.
    pub on: Securable,
    /// Who holds it.
    pub grantee: Grantee,
    /// Whether the grantee may grant it on (`WITH GRANT OPTION`).
    pub grant_option: bool,
    /// The role that granted it.
    pub granted_by: String,
    /// When it was granted.
    pub created_on: Timestamp,
}

/// A privilege to take away from a grantee.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Revoke {
    /// The privilege.
    pub privilege: String,
    /// What it is on.
    pub on: Securable,
    /// Who loses it.
    pub grantee: Grantee,
    /// Only the grant this role made; without one, whoever granted it.
    pub granted_by: Option<String>,
    /// Take only the grant option (`REVOKE GRANT OPTION FOR`).
    pub option_only: bool,
}

/// What a change of owner does to the other grants on the object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CurrentGrants {
    /// They stay. The new owner becomes the grantor of what the old one granted.
    Copy,
    /// They go.
    Revoke,
}

/// An object that gets a new owner (`GRANT OWNERSHIP`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewOwner {
    /// The object.
    pub key: ObjectKey,
    /// The role that owns it afterwards.
    pub owner: String,
    /// What happens to the grants on it.
    pub grants: CurrentGrants,
}

/// An object of `old_owner` was transferred.
pub fn transferred(grants: &mut Vec<Grant>, transfer: &NewOwner, old_owner: &str) {
    let on_it = |g: &Grant| matches!(&g.on, Securable::Object(k) if k == &transfer.key);
    match transfer.grants {
        CurrentGrants::Revoke => grants.retain(|g| !on_it(g)),
        CurrentGrants::Copy => {
            for g in grants.iter_mut() {
                if on_it(g) && g.granted_by == old_owner {
                    g.granted_by.clone_from(&transfer.owner);
                }
            }
            // The new owner can have made the same grant already.
            let all = std::mem::take(grants);
            add_all(grants, all);
        }
    }
}

/// Adds grants; one that is there already can only get the grant option.
pub fn add_all(grants: &mut Vec<Grant>, new: Vec<Grant>) {
    for grant in new {
        add(grants, grant);
    }
}

/// Takes away what `revokes` name; returns how many grants each changed.
pub fn remove_all(grants: &mut Vec<Grant>, revokes: &[Revoke]) -> Vec<usize> {
    revokes.iter().map(|r| remove(grants, r)).collect()
}

/// Adds a grant. The same privilege on the same thing to the same grantee by
/// the same role is one grant: granting it again keeps the first, and adds the
/// grant option when the new one has it.
fn add(grants: &mut Vec<Grant>, grant: Grant) {
    if outside_its_database(&grant) {
        return;
    }
    let same = grants.iter_mut().find(|g| {
        g.privilege == grant.privilege
            && g.on == grant.on
            && g.grantee == grant.grantee
            && g.granted_by == grant.granted_by
    });
    match same {
        Some(existing) => existing.grant_option |= grant.grant_option,
        None => grants.push(grant),
    }
}

/// Whether it would give a database role something outside its database, which
/// it can't hold: what a `CLONE` into another database would copy, or what a
/// table takes along when it moves there.
fn outside_its_database(grant: &Grant) -> bool {
    match &grant.grantee {
        Grantee::DatabaseRole { database, .. } => !inside(&grant.on, database, None),
        Grantee::Role(_) | Grantee::User(_) => false,
    }
}

/// Removes a privilege from a grantee, or only its grant option. Returns how many grants changed.
fn remove(grants: &mut Vec<Grant>, revoke: &Revoke) -> usize {
    let hit = |g: &Grant| {
        g.privilege == revoke.privilege
            && g.on == revoke.on
            && g.grantee == revoke.grantee
            && (revoke.granted_by.as_ref()).is_none_or(|by| by == &g.granted_by)
    };
    if revoke.option_only {
        let mut changed = 0;
        for g in grants.iter_mut().filter(|g| hit(g) && g.grant_option) {
            g.grant_option = false;
            changed += 1;
        }
        return changed;
    }
    let before = grants.len();
    grants.retain(|g| !hit(g));
    before - grants.len()
}

/// Whether a securable is inside `database`, and inside `schema` of it when
/// one is given. The database or schema itself counts.
fn inside(on: &Securable, database: &str, schema: Option<&str>) -> bool {
    match on {
        Securable::Account => false,
        Securable::Object(key) => match (key.kind.as_str(), schema) {
            (DATABASE, None) => key.name == database,
            (DATABASE, Some(_)) => false,
            (SCHEMA, Some(s)) => key.database.as_deref() == Some(database) && key.name == s,
            (_, None) => key.database.as_deref() == Some(database),
            (_, Some(s)) => {
                key.database.as_deref() == Some(database) && key.schema.as_deref() == Some(s)
            }
        },
        Securable::Future {
            database: d,
            schema: sc,
            ..
        } => d == database && schema.is_none_or(|s| sc.as_deref() == Some(s)),
    }
}

/// A database, or one schema of it, is gone: so are the grants on it, on
/// everything in it and on its future objects.
pub(crate) fn dropped_container(grants: &mut Vec<Grant>, database: &str, schema: Option<&str>) {
    grants.retain(|g| !inside(&g.on, database, schema));
}

/// [`dropped_container`] for one that can come back (`UNDROP`), and the grants
/// that are gone with it.
pub(crate) fn set_aside_container(
    grants: &mut Vec<Grant>,
    database: &str,
    schema: Option<&str>,
) -> Vec<Grant> {
    let kept = grants
        .iter()
        .filter(|g| inside(&g.on, database, schema))
        .cloned()
        .collect();
    dropped_container(grants, database, schema);
    kept
}

/// An object that can come back (`UNDROP`) is dropped: [`dropped`], and the grants that
/// were on it.
pub(crate) fn set_aside(grants: &mut Vec<Grant>, key: &ObjectKey) -> Vec<Grant> {
    let on_it = |g: &&Grant| matches!(&g.on, Securable::Object(k) if k == key);
    let kept = grants.iter().filter(on_it).cloned().collect();
    dropped(grants, key);
    kept
}

/// An object is back (`UNDROP`), with the grants of [`set_aside`]: they replace what is
/// on its name, which a `GRANT` could have left while it was dropped.
pub(crate) fn restored(grants: &mut Vec<Grant>, key: &ObjectKey, kept: Vec<Grant>) {
    grants.retain(|g| !matches!(&g.on, Securable::Object(k) if k == key));
    add_all(grants, kept);
}

/// An object is gone: so are the grants on it. With a role or database role go
/// the grants to it, and with a user the roles granted to the user.
pub fn dropped(grants: &mut Vec<Grant>, key: &ObjectKey) {
    let grantee = grantee_of(key);
    grants.retain(|g| {
        !(matches!(&g.on, Securable::Object(k) if k == key) || Some(&g.grantee) == grantee.as_ref())
    });
}

/// An object has a new key: its grants follow it, and so do the grants to a
/// renamed role, database role or user, and what a renamed role granted.
pub fn renamed(grants: &mut Vec<Grant>, old: &ObjectKey, new: &ObjectKey) {
    let (from, to) = (grantee_of(old), grantee_of(new));
    for g in grants.iter_mut() {
        if matches!(&g.on, Securable::Object(k) if k == old) {
            g.on = Securable::Object(new.clone());
        }
        if let (Some(from), Some(to)) = (&from, &to)
            && &g.grantee == from
        {
            g.grantee = to.clone();
        }
        if old.kind == ROLE && g.granted_by == old.name {
            g.granted_by.clone_from(&new.name);
        }
    }
    grants.retain(|g| !outside_its_database(g));
    if from.is_some() {
        // The new name can have the same grant already: a dropped role may have
        // made it, and the session's user holds roles without being stored.
        let all = std::mem::take(grants);
        add_all(grants, all);
    }
}

/// Whether objects of `kind` can hold grants.
#[must_use]
pub fn is_grantee_kind(kind: &str) -> bool {
    matches!(kind, ROLE | USER | DATABASE_ROLE)
}

/// The grantee an object is, if it is a role, a database role or a user.
fn grantee_of(key: &ObjectKey) -> Option<Grantee> {
    match key.kind.as_str() {
        ROLE => Some(Grantee::Role(key.name.clone())),
        USER => Some(Grantee::User(key.name.clone())),
        DATABASE_ROLE => {
            let database = key.database.as_deref()?;
            Some(Grantee::database_role(database, &key.name))
        }
        _ => None,
    }
}

/// Puts `new` in the place of the grants on `key`.
pub fn set_on(grants: &mut Vec<Grant>, key: &ObjectKey, new: Vec<Grant>) {
    grants.retain(|g| !matches!(&g.on, Securable::Object(k) if k == key));
    add_all(grants, new);
}

/// The role that owns a new object `key`, if a future grant of its schema
/// gives the ownership of its type.
#[must_use]
pub fn future_owner(grants: &[Grant], key: &ObjectKey) -> Option<String> {
    let rule = grants.iter().find(|g| {
        g.of_a_future_owner()
            && matches!(&g.on, Securable::Future { kind, database, schema }
                if kind == &key.kind
                    && Some(database) == key.database.as_ref()
                    && schema.is_some()
                    && schema == &key.schema)
    })?;
    Some(rule.grantee.name().to_string())
}

/// An object was created: no older grant is on it unless it is a role (one
/// could be left by a `GRANT` that ran while the object was dropped), and the
/// future grants for its type become grants on
/// it. Those of its schema count; those of its database only when the schema
/// has none for the type.
pub fn created(grants: &mut Vec<Grant>, key: &ObjectKey, at: Timestamp) {
    let owner = future_owner(grants, key);
    created_owned(grants, key, at, owner.as_deref());
}

/// [`created`] of an object that `owner` gets by a future grant, or that
/// keeps its creator without one.
pub fn created_owned(grants: &mut Vec<Grant>, key: &ObjectKey, at: Timestamp, owner: Option<&str>) {
    // The system roles are granted without being stored, so a role that is new
    // to the store can have grants already.
    if key.kind != ROLE {
        grants.retain(|g| !matches!(&g.on, Securable::Object(k) if k == key));
    }
    // A version up to v0.17.0 can have dropped a database role of this name and
    // left the grants to it.
    if key.kind == DATABASE_ROLE {
        let grantee = grantee_of(key);
        grants.retain(|g| Some(&g.grantee) != grantee.as_ref());
    }
    let Some(database) = key.database.as_deref() else {
        return;
    };
    let matching = |g: &Grant, in_schema: bool| match &g.on {
        Securable::Future {
            kind,
            database: d,
            schema,
        } => {
            kind == &key.kind
                && d == database
                && if in_schema {
                    schema.is_some() && schema == &key.schema
                } else {
                    schema.is_none()
                }
        }
        _ => false,
    };
    let in_schema = grants.iter().any(|g| matching(g, true));
    // The new owner is the grantor of the others (recorded).
    let new = grants
        .iter()
        .filter(|g| matching(g, in_schema) && !g.of_a_future_owner())
        .map(|g| Grant {
            on: Securable::Object(key.clone()),
            created_on: at,
            granted_by: owner.unwrap_or(&g.granted_by).to_string(),
            ..g.clone()
        })
        .collect();
    add_all(grants, new);
}

/// Columns of `SHOW GRANTS ON ...`.
pub const SHOW_GRANTS_ON: &[ShowColumn] = &[
    ltz("created_on"),
    text("privilege"),
    text("granted_on"),
    text("name"),
    text("granted_to"),
    text("grantee_name"),
    text("grant_option"),
    text("granted_by"),
    text("granted_by_role_type"),
];

/// Columns of `SHOW GRANTS TO ROLE ...`.
pub const SHOW_GRANTS_TO_ROLE: &[ShowColumn] = &[
    ltz("created_on"),
    text("privilege"),
    text("granted_on"),
    text("name"),
    text("granted_to"),
    text("grantee_name"),
    text("grant_option"),
    text("granted_by"),
];

/// Columns of `SHOW GRANTS OF ROLE ...`.
pub const SHOW_GRANTS_OF_ROLE: &[ShowColumn] = &[
    ltz("created_on"),
    text("role"),
    text("granted_to"),
    text("grantee_name"),
    text("granted_by"),
    ltz("expires_on"),
];

/// Columns of `SHOW GRANTS OF DATABASE ROLE`, which has no `expires_on`
/// (recorded 2026-12-27).
pub const SHOW_GRANTS_OF_DATABASE_ROLE: &[ShowColumn] = &[
    ltz("created_on"),
    text("role"),
    text("granted_to"),
    text("grantee_name"),
    text("granted_by"),
];

/// Columns of `SHOW GRANTS TO USER ...` and of `SHOW GRANTS` without a clause.
pub const SHOW_GRANTS_TO_USER: &[ShowColumn] = &[
    ltz("created_on"),
    text("privilege"),
    text("granted_on"),
    text("name"),
    text("role"),
    text("granted_to"),
    text("grantee_name"),
    text("grant_option"),
    text("granted_by"),
    ltz("expires_on"),
];

/// Columns of `SHOW FUTURE GRANTS ...`.
pub const SHOW_FUTURE_GRANTS: &[ShowColumn] = &[
    ltz("created_on"),
    text("privilege"),
    text("grant_on"),
    text("name"),
    text("grant_to"),
    text("grantee_name"),
    text("grant_option"),
];

#[cfg(test)]
mod tests {
    use super::*;

    fn grant(privilege: &str, on: Securable, role: &str) -> Grant {
        Grant {
            privilege: privilege.into(),
            on,
            grantee: Grantee::Role(role.into()),
            grant_option: false,
            granted_by: "SYSADMIN".into(),
            created_on: Timestamp::from_micros(1),
        }
    }

    fn future(kind: &str, schema: Option<&str>) -> Securable {
        Securable::Future {
            kind: kind.into(),
            database: "D".into(),
            schema: schema.map(Into::into),
        }
    }

    #[test]
    fn schema_level_future_grants_hide_those_of_the_database() {
        let mut grants = vec![
            grant("SELECT", future(TABLE, None), "R"),
            grant("INSERT", future(TABLE, Some("S")), "R"),
            grant("SELECT", future("VIEW", None), "R"),
        ];
        created(
            &mut grants,
            &table_key("D", "S", "T"),
            Timestamp::from_micros(9),
        );
        created(
            &mut grants,
            &table_key("D", "OTHER", "T"),
            Timestamp::from_micros(9),
        );
        let on = |schema: &str| -> Vec<&str> {
            grants
                .iter()
                .filter(|g| g.on == Securable::table("D", schema, "T"))
                .map(|g| g.privilege.as_str())
                .collect()
        };
        assert_eq!(on("S"), ["INSERT"]);
        assert_eq!(on("OTHER"), ["SELECT"]);
        assert_eq!(grants[3].created_on, Timestamp::from_micros(9));
    }

    #[test]
    fn what_a_renamed_role_granted_is_still_its_own() {
        let mut grants = vec![
            Grant {
                granted_by: "OLD".into(),
                ..grant("SELECT", Securable::table("D", "S", "T"), "R")
            },
            grant("USAGE", Securable::Account, "OLD"),
        ];
        let table = table_key("D", "S", "OLD");
        renamed(&mut grants, &table, &table_key("D", "S", "NEW"));
        assert_eq!(grants[0].granted_by, "OLD", "a table of that name");
        renamed(
            &mut grants,
            &account_key(ROLE, "OLD"),
            &account_key(ROLE, "NEW"),
        );
        assert_eq!(grants[0].granted_by, "NEW");
        assert_eq!(grants[1].grantee, Grantee::Role("NEW".into()));
        assert_eq!(grants[1].granted_by, "SYSADMIN");
        // The same grant by a dropped role of the new name: one is left.
        grants.push(Grant {
            granted_by: "OTHER".into(),
            grant_option: true,
            ..grants[0].clone()
        });
        renamed(
            &mut grants,
            &account_key(ROLE, "OTHER"),
            &account_key(ROLE, "NEW"),
        );
        assert_eq!(grants.len(), 2);
        assert!(grants[0].grant_option);
    }

    #[test]
    fn a_dropped_schema_takes_only_its_own_grants() {
        let mut grants = vec![
            grant("USAGE", Securable::database("D"), "R"),
            grant("USAGE", Securable::schema("D", "S"), "R"),
            grant("SELECT", Securable::table("D", "S", "T"), "R"),
            grant("SELECT", future(TABLE, Some("S")), "R"),
            grant("SELECT", future(TABLE, None), "R"),
            grant("SELECT", Securable::table("D", "S2", "T"), "R"),
            grant("USAGE", Securable::Account, "R"),
        ];
        dropped_container(&mut grants, "D", Some("S"));
        assert_eq!(grants.len(), 4);
        dropped_container(&mut grants, "D", None);
        assert_eq!(grants.len(), 1);
        assert_eq!(grants[0].on, Securable::Account);
    }
}
