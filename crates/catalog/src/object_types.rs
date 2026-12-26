//! Object types the generic catalog supports (issue #19).
//!
//! Databases, schemas and tables have their own models (see [`crate::model`]);
//! every other object type Snowflake can `CREATE` is stored generically as a
//! [`crate::object::CatalogObject`]: its name, owner, comment and `KEY = value`
//! properties. That is enough for `SHOW`, `DESCRIBE`, `ALTER` (`SET`, `UNSET`,
//! `RENAME TO`), `DROP` and `UNDROP` to work, which is fidelity level L1.
//!
//! The table below was generated from the registry (the seeded SQL command
//! list) and is kept in sync with it by the `registry_matches_object_types`
//! test: each listed verb must have a registry entry, and every registry entry
//! at L1 owned by this crate must be listed here.

/// Where objects of a type live.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// Account-level, like warehouses and roles: one-part names.
    Account,
    /// Inside a database, like database roles: `[db.]name`.
    Database,
    /// Inside a schema, like stages and tags: `[[db.]schema.]name`.
    Schema,
}

/// A statement kind that applies to an existing object type.
/// `CREATE` is implied: every type in the table can be created.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verb {
    /// `ALTER <type>`
    Alter,
    /// `DROP <type>`
    Drop,
    /// `SHOW <plural>`
    Show,
    /// `DESCRIBE <type>`
    Describe,
    /// `UNDROP <type>`
    Undrop,
}

impl Verb {
    /// The SQL keyword.
    #[must_use]
    pub fn keyword(self) -> &'static str {
        match self {
            Self::Alter => "ALTER",
            Self::Drop => "DROP",
            Self::Show => "SHOW",
            Self::Describe => "DESCRIBE",
            Self::Undrop => "UNDROP",
        }
    }
}

/// One object type.
#[derive(Debug, PartialEq, Eq)]
pub struct ObjectType {
    /// Name as written after `CREATE`, e.g. `FILE FORMAT`.
    pub name: &'static str,
    /// Name as written after `SHOW`, e.g. `FILE FORMATS`, when `SHOW` exists.
    pub plural: Option<&'static str>,
    /// Where objects of this type live.
    pub scope: Scope,
    /// When objects share a namespace with a broader type, that type: a
    /// `STORAGE INTEGRATION` is an `INTEGRATION`, so `DROP INTEGRATION` and
    /// `SHOW INTEGRATIONS` see it.
    pub stored_as: Option<&'static str>,
    /// Objects are identified by name *and* argument types (overloading).
    pub signature: bool,
    /// Statements other than `CREATE` that Snowflake documents for this type.
    pub verbs: &'static [Verb],
    /// Whether `SHOW` takes an `IN` clause. Snowflake rejects every `IN` form
    /// for some account-level types (recorded for `EVENT ROUTING TABLE`, #115).
    pub show_in: bool,
    /// Whether `SHOW` takes `STARTS WITH` and `LIMIT`. Snowflake's grammar for
    /// `EVENT ROUTING TABLES` has neither (recorded, #132).
    pub show_filters: bool,
}

impl ObjectType {
    /// The type objects are stored under (namespace).
    #[must_use]
    pub fn storage_name(&self) -> &'static str {
        self.stored_as.unwrap_or(self.name)
    }

    /// Whether `verb` is documented for this type.
    #[must_use]
    pub fn supports(&self, verb: Verb) -> bool {
        self.verbs.contains(&verb)
    }

    /// Name for status messages: `File format`, `Warehouse`.
    #[must_use]
    pub fn display_name(&self) -> String {
        let lower = self.name.to_ascii_lowercase();
        let mut chars = lower.chars();
        chars.next().map_or_else(String::new, |c| {
            c.to_ascii_uppercase().to_string() + chars.as_str()
        })
    }
}

/// Finds the longest type name at the start of `words` (upper-case keywords).
/// Returns the type and how many words it used.
#[must_use]
pub fn by_name(words: &[&str]) -> Option<(&'static ObjectType, usize)> {
    longest(words, |t| Some(t.name))
}

/// Like [`by_name`], for the plural used by `SHOW`.
#[must_use]
pub fn by_plural(words: &[&str]) -> Option<(&'static ObjectType, usize)> {
    longest(words, |t| t.plural)
}

fn longest(
    words: &[&str],
    key: impl Fn(&ObjectType) -> Option<&'static str>,
) -> Option<(&'static ObjectType, usize)> {
    OBJECT_TYPES
        .iter()
        .filter_map(|t| {
            let name = key(t)?;
            let n = name.split(' ').count();
            (words.len() >= n && words[..n].join(" ").eq_ignore_ascii_case(name)).then_some((t, n))
        })
        .max_by_key(|(_, n)| *n)
}

/// Every generic object type, sorted by name.
#[rustfmt::skip]
pub const OBJECT_TYPES: &[ObjectType] = &[
    ObjectType { name: "ACCOUNT", plural: Some("ACCOUNTS"), scope: Scope::Account, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Undrop], show_in: true, show_filters: true },
    ObjectType { name: "AGENT", plural: Some("AGENTS"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe, Verb::Undrop], show_in: true, show_filters: true },
    ObjectType { name: "AGGREGATION POLICY", plural: Some("AGGREGATION POLICIES"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "ALERT", plural: Some("ALERTS"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "API INTEGRATION", plural: None, scope: Scope::Account, stored_as: Some("INTEGRATION"), signature: false, verbs: &[Verb::Alter], show_in: true, show_filters: true },
    ObjectType { name: "APPLICATION", plural: Some("APPLICATIONS"), scope: Scope::Account, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "APPLICATION PACKAGE", plural: Some("APPLICATION PACKAGES"), scope: Scope::Account, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "APPLICATION ROLE", plural: Some("APPLICATION ROLES"), scope: Scope::Database, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show], show_in: true, show_filters: true },
    ObjectType { name: "APPLICATION SERVICE", plural: Some("APPLICATION SERVICES"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "ARTIFACT REPOSITORY", plural: Some("ARTIFACT REPOSITORIES"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "AUTHENTICATION POLICY", plural: Some("AUTHENTICATION POLICIES"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "BACKUP POLICY", plural: Some("BACKUP POLICIES"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "BACKUP SET", plural: Some("BACKUP SETS"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "CATALOG INTEGRATION", plural: Some("CATALOG INTEGRATIONS"), scope: Scope::Account, stored_as: Some("INTEGRATION"), signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "CODE BUNDLE", plural: Some("CODE BUNDLES"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "COMPUTE POOL", plural: Some("COMPUTE POOLS"), scope: Scope::Account, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "CONNECTION", plural: Some("CONNECTIONS"), scope: Scope::Account, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show], show_in: true, show_filters: true },
    ObjectType { name: "CONTACT", plural: Some("CONTACTS"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show], show_in: true, show_filters: true },
    ObjectType { name: "CORTEX SEARCH SERVICE", plural: Some("CORTEX SEARCH SERVICES"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "DATA METRIC FUNCTION", plural: Some("DATA METRIC FUNCTIONS"), scope: Scope::Schema, stored_as: Some("FUNCTION"), signature: true, verbs: &[Verb::Show], show_in: true, show_filters: true },
    ObjectType { name: "DATA MOVEMENT POLICY", plural: Some("DATA MOVEMENT POLICIES"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "DATA MOVEMENT RULE", plural: Some("DATA MOVEMENT RULES"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "DATABASE ROLE", plural: Some("DATABASE ROLES"), scope: Scope::Database, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show], show_in: true, show_filters: true },
    ObjectType { name: "DATASET", plural: Some("DATASETS"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Show], show_in: true, show_filters: true },
    ObjectType { name: "DBT PROJECT", plural: Some("DBT PROJECTS"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "DCM PROJECT", plural: Some("DCM PROJECTS"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "DYNAMIC TABLE", plural: Some("DYNAMIC TABLES"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe, Verb::Undrop], show_in: true, show_filters: true },
    ObjectType { name: "EVENT ROUTING TABLE", plural: Some("EVENT ROUTING TABLES"), scope: Scope::Account, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show], show_in: false, show_filters: false },
    ObjectType { name: "EVENT TABLE", plural: Some("EVENT TABLES"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "EXPERIMENT", plural: Some("EXPERIMENTS"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show], show_in: true, show_filters: true },
    ObjectType { name: "EXTERNAL ACCESS INTEGRATION", plural: None, scope: Scope::Account, stored_as: Some("INTEGRATION"), signature: false, verbs: &[Verb::Alter], show_in: true, show_filters: true },
    ObjectType { name: "EXTERNAL AGENT", plural: Some("EXTERNAL AGENTS"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "EXTERNAL CONSUMER", plural: Some("EXTERNAL CONSUMERS"), scope: Scope::Account, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "EXTERNAL FUNCTION", plural: Some("EXTERNAL FUNCTIONS"), scope: Scope::Schema, stored_as: Some("FUNCTION"), signature: true, verbs: &[Verb::Show], show_in: true, show_filters: true },
    ObjectType { name: "EXTERNAL TABLE", plural: Some("EXTERNAL TABLES"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "EXTERNAL VOLUME", plural: Some("EXTERNAL VOLUMES"), scope: Scope::Account, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe, Verb::Undrop], show_in: true, show_filters: true },
    ObjectType { name: "FAILOVER GROUP", plural: Some("FAILOVER GROUPS"), scope: Scope::Account, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show], show_in: true, show_filters: true },
    ObjectType { name: "FEATURE POLICY", plural: Some("FEATURE POLICIES"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "FILE FORMAT", plural: Some("FILE FORMATS"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "FUNCTION", plural: Some("FUNCTIONS"), scope: Scope::Schema, stored_as: None, signature: true, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "GATEWAY", plural: Some("GATEWAYS"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "GIT REPOSITORY", plural: Some("GIT REPOSITORIES"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "HTTP RULE", plural: Some("HTTP RULES"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "HYBRID TABLE", plural: Some("HYBRID TABLES"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Show], show_in: true, show_filters: true },
    ObjectType { name: "ICEBERG TABLE", plural: Some("ICEBERG TABLES"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe, Verb::Undrop], show_in: true, show_filters: true },
    ObjectType { name: "IMAGE REPOSITORY", plural: Some("IMAGE REPOSITORIES"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show], show_in: true, show_filters: true },
    ObjectType { name: "INGRESS POLICY", plural: Some("INGRESS POLICIES"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "INTEGRATION", plural: Some("INTEGRATIONS"), scope: Scope::Account, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "INTERACTIVE TABLE", plural: Some("INTERACTIVE TABLES"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Show], show_in: true, show_filters: true },
    ObjectType { name: "JOIN POLICY", plural: Some("JOIN POLICIES"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "LISTING", plural: Some("LISTINGS"), scope: Scope::Account, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "MAINTENANCE POLICY", plural: Some("MAINTENANCE POLICIES"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "MANAGED ACCOUNT", plural: Some("MANAGED ACCOUNTS"), scope: Scope::Account, stored_as: None, signature: false, verbs: &[Verb::Drop, Verb::Show], show_in: true, show_filters: true },
    ObjectType { name: "MASKING POLICY", plural: Some("MASKING POLICIES"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "MATERIALIZED VIEW", plural: Some("MATERIALIZED VIEWS"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "MCP SERVER", plural: Some("MCP SERVERS"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "MODEL", plural: Some("MODELS"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show], show_in: true, show_filters: true },
    ObjectType { name: "MODEL MONITOR", plural: Some("MODEL MONITORS"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "MULTI PARTY APPROVAL POLICY", plural: Some("MULTI PARTY APPROVAL POLICIES"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "NETWORK POLICY", plural: Some("NETWORK POLICIES"), scope: Scope::Account, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "NETWORK RULE", plural: Some("NETWORK RULES"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "NOTEBOOK", plural: Some("NOTEBOOKS"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe, Verb::Undrop], show_in: true, show_filters: true },
    ObjectType { name: "NOTEBOOK PROJECT", plural: Some("NOTEBOOK PROJECTS"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Show], show_in: true, show_filters: true },
    ObjectType { name: "NOTIFICATION INTEGRATION", plural: Some("NOTIFICATION INTEGRATIONS"), scope: Scope::Account, stored_as: Some("INTEGRATION"), signature: false, verbs: &[Verb::Alter, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "ONLINE FEATURE TABLE", plural: Some("ONLINE FEATURE TABLES"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "OPENFLOW CONNECTOR", plural: Some("OPENFLOW CONNECTORS"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "OPENFLOW DEPLOYMENT", plural: Some("OPENFLOW DEPLOYMENTS"), scope: Scope::Account, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "OPENFLOW RUNTIME", plural: Some("OPENFLOW RUNTIMES"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "ORGANIZATION ACCOUNT", plural: Some("ORGANIZATION ACCOUNTS"), scope: Scope::Account, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Show], show_in: true, show_filters: true },
    ObjectType { name: "ORGANIZATION PROFILE", plural: Some("ORGANIZATION PROFILES"), scope: Scope::Account, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "ORGANIZATION USER", plural: Some("ORGANIZATION USERS"), scope: Scope::Account, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show], show_in: true, show_filters: true },
    ObjectType { name: "ORGANIZATION USER GROUP", plural: Some("ORGANIZATION USER GROUPS"), scope: Scope::Account, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show], show_in: true, show_filters: true },
    ObjectType { name: "PACKAGES POLICY", plural: Some("PACKAGES POLICIES"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "PASSWORD POLICY", plural: Some("PASSWORD POLICIES"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "PIPE", plural: Some("PIPES"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "POSTGRES INSTANCE", plural: Some("POSTGRES INSTANCES"), scope: Scope::Account, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "PRIVACY POLICY", plural: Some("PRIVACY POLICIES"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "PROCEDURE", plural: Some("PROCEDURES"), scope: Scope::Schema, stored_as: None, signature: true, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "PROJECTION POLICY", plural: Some("PROJECTION POLICIES"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "REPLICATION GROUP", plural: Some("REPLICATION GROUPS"), scope: Scope::Account, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show], show_in: true, show_filters: true },
    ObjectType { name: "RESOURCE MONITOR", plural: Some("RESOURCE MONITORS"), scope: Scope::Account, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show], show_in: true, show_filters: true },
    ObjectType { name: "RESTRICTED SESSION SCOPE", plural: Some("RESTRICTED SESSION SCOPES"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "ROLE", plural: Some("ROLES"), scope: Scope::Account, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show], show_in: true, show_filters: true },
    ObjectType { name: "ROW ACCESS POLICY", plural: Some("ROW ACCESS POLICIES"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "SECRET", plural: Some("SECRETS"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "SECURITY INTEGRATION", plural: None, scope: Scope::Account, stored_as: Some("INTEGRATION"), signature: false, verbs: &[Verb::Alter], show_in: true, show_filters: true },
    ObjectType { name: "SEMANTIC VIEW", plural: Some("SEMANTIC VIEWS"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "SEQUENCE", plural: Some("SEQUENCES"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "SERVICE", plural: Some("SERVICES"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "SESSION POLICY", plural: Some("SESSION POLICIES"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "SHARE", plural: Some("SHARES"), scope: Scope::Account, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "SNAPSHOT", plural: Some("SNAPSHOTS"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe, Verb::Undrop], show_in: true, show_filters: true },
    ObjectType { name: "STAGE", plural: Some("STAGES"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe, Verb::Undrop], show_in: true, show_filters: true },
    ObjectType { name: "STORAGE INTEGRATION", plural: None, scope: Scope::Account, stored_as: Some("INTEGRATION"), signature: false, verbs: &[Verb::Alter], show_in: true, show_filters: true },
    ObjectType { name: "STORAGE LIFECYCLE POLICY", plural: Some("STORAGE LIFECYCLE POLICIES"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "STREAM", plural: Some("STREAMS"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "STREAMLIT", plural: Some("STREAMLITS"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe, Verb::Undrop], show_in: true, show_filters: true },
    ObjectType { name: "TAG", plural: Some("TAGS"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Undrop], show_in: true, show_filters: true },
    ObjectType { name: "TASK", plural: Some("TASKS"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "TASK GRAPH", plural: Some("TASK GRAPHS"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "TYPE", plural: Some("TYPES"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe, Verb::Undrop], show_in: true, show_filters: true },
    ObjectType { name: "USER", plural: Some("USERS"), scope: Scope::Account, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    // In Snowflake `SHOW VARIABLES` lists session variables, not these objects
    // (#98, #114); these are listed by `SHOW SCHEMA VARIABLES`.
    ObjectType { name: "VARIABLE", plural: Some("SCHEMA VARIABLES"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe, Verb::Undrop], show_in: true, show_filters: true },
    ObjectType { name: "VIEW", plural: Some("VIEWS"), scope: Scope::Schema, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "WAREHOUSE", plural: Some("WAREHOUSES"), scope: Scope::Account, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
    ObjectType { name: "ZEROCOPY CONNECTOR", plural: Some("ZEROCOPY CONNECTORS"), scope: Scope::Account, stored_as: None, signature: false, verbs: &[Verb::Alter, Verb::Drop, Verb::Show, Verb::Describe], show_in: true, show_filters: true },
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn longest_match_wins() {
        let (t, n) = by_name(&["MATERIALIZED", "VIEW", "mv"]).unwrap_or_else(|| panic!());
        assert_eq!((t.name, n), ("MATERIALIZED VIEW", 2));
        let (t, n) = by_name(&["VIEW", "v"]).unwrap_or_else(|| panic!());
        assert_eq!((t.name, n), ("VIEW", 1));
        let (t, _) = by_plural(&["FILE", "FORMATS"]).unwrap_or_else(|| panic!());
        assert_eq!(t.name, "FILE FORMAT");
        assert!(
            by_name(&["DATABASE"]).is_none(),
            "databases have their own model"
        );
    }

    /// The registry entries this crate claims, and the statements it parses,
    /// must be the same set.
    #[test]
    fn registry_matches_object_types() {
        #[derive(serde::Deserialize)]
        struct Entry {
            kind: String,
            name: Option<String>,
            level: String,
            #[serde(rename = "crate")]
            krate: Option<String>,
        }
        let entries: Vec<Entry> =
            serde_yaml_ng::from_str(include_str!("../../../registry/features.yaml"))
                .unwrap_or_else(|e| panic!("registry: {e}"));
        let level_of = |name: &str| {
            entries
                .iter()
                .find(|e| e.kind == "command" && e.name.as_deref() == Some(name))
                .map(|e| (e.level.as_str(), e.krate.as_deref()))
        };
        let mut supported = std::collections::BTreeSet::new();
        for t in OBJECT_TYPES {
            supported.insert(format!("CREATE {}", t.name));
            for v in t.verbs {
                supported.insert(match v {
                    Verb::Show => {
                        format!("SHOW {}", t.plural.unwrap_or_else(|| panic!("{}", t.name)))
                    }
                    _ => format!("{} {}", v.keyword(), t.name),
                });
            }
        }
        // `USER` leaves out Snowflake's own.
        for routines in ["FUNCTIONS", "PROCEDURES"] {
            supported.insert(format!("SHOW USER {routines}"));
        }
        for stmt in &supported {
            let found = level_of(stmt);
            assert!(
                matches!(found, Some((l, Some("snowmock-catalog"))) if l != "L0"),
                "{stmt}: registry has {found:?}, expected L1+ owned by snowmock-catalog"
            );
        }
        for e in &entries {
            if e.kind == "command" && e.krate.as_deref() == Some("snowmock-catalog") {
                let name = e.name.as_deref().unwrap_or_default();
                assert!(
                    supported.contains(name),
                    "registry claims {name} but nothing parses it"
                );
            }
        }
    }

    /// Scopes that differed from snowmock's first guess, as recorded on a
    /// real account (#98): `SHOW <plural> IN SCHEMA` is accepted and lists
    /// database and schema names for the schema-level types, while event
    /// routing tables accept only a plain `SHOW`.
    #[test]
    fn scopes_recorded_from_snowflake() {
        let scope = |name: &str| {
            OBJECT_TYPES
                .iter()
                .find(|t| t.name == name)
                .unwrap_or_else(|| panic!("{name}"))
                .scope
        };
        for name in ["GATEWAY", "EXTERNAL AGENT", "RESTRICTED SESSION SCOPE"] {
            assert_eq!(scope(name), Scope::Schema, "{name}");
        }
        assert_eq!(scope("EVENT ROUTING TABLE"), Scope::Account);
    }

    #[test]
    fn table_is_sorted_and_aliases_exist() {
        assert!(OBJECT_TYPES.windows(2).all(|w| w[0].name < w[1].name));
        for t in OBJECT_TYPES {
            if let Some(base) = t.stored_as {
                assert!(OBJECT_TYPES.iter().any(|b| b.name == base), "{}", t.name);
            }
        }
        assert_eq!(OBJECT_TYPES[0].display_name(), "Account");
    }
}
