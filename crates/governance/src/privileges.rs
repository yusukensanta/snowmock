//! Which privileges exist for which kind of object.
//!
//! What `ALL` grants was recorded on a Snowflake account for most kinds
//! (`docs/internals/grants.md` lists them). The other lists follow the
//! privilege reference
//! (<https://docs.snowflake.com/en/user-guide/security-access-control-privileges>)
//! and the syntax of `GRANT <privileges>`
//! (<https://docs.snowflake.com/en/sql-reference/sql/grant-privilege>). A kind
//! is the catalog's storage type of an object (`TABLE`, `FILE FORMAT`,
//! `INTEGRATION`), or `ACCOUNT`. `OWNERSHIP` is in no list: it is not granted
//! like other privileges.

/// The privileges of one kind of object.
struct Privileges {
    kind: &'static str,
    /// What `ALL [PRIVILEGES]` grants, in the order `SHOW GRANTS` lists them
    /// after it. Empty when snowmock does not know: `ALL` is then refused.
    all: &'static [&'static str],
    /// Privileges that can be granted by name and are not part of `ALL`.
    more: &'static [&'static str],
}

/// A table, and what a view and a materialized view have too.
const TABLE: &[&str] = &[
    "APPLY COMMENT",
    "APPLYBUDGET",
    "DELETE",
    "DELETE ERROR TABLE",
    "EVOLVE SCHEMA",
    "INSERT",
    "REBUILD",
    "REFERENCES",
    "SELECT",
    "SELECT ERROR TABLE",
    "TRUNCATE",
    "UPDATE",
];

const KINDS: &[Privileges] = &[
    Privileges {
        kind: "ACCOUNT",
        all: &[
            "APPLY AGGREGATION POLICY",
            "APPLY AUTHENTICATION POLICY",
            "APPLY BACKUP RETENTION LOCK",
            "APPLY CONTACT",
            "APPLY DATA MOVEMENT POLICY",
            "APPLY FEATURE POLICY",
            "APPLY INGRESS POLICY",
            "APPLY JOIN POLICY",
            "APPLY LEGAL HOLD",
            "APPLY MAINTENANCE POLICY",
            "APPLY MASKING POLICY",
            "APPLY MULTI PARTY APPROVAL POLICY",
            "APPLY PACKAGES POLICY",
            "APPLY PASSWORD POLICY",
            "APPLY PRIVACY POLICY",
            "APPLY PROJECTION POLICY",
            "APPLY RESOURCE GROUP",
            "APPLY ROW ACCESS POLICY",
            "APPLY SESSION POLICY",
            "APPLY STORAGE LIFECYCLE POLICY",
            "APPLY TAG",
            "APPLY TOKENIZATION POLICY",
            "ATTACH POLICY",
            "AUDIT",
            "BIND SERVICE ENDPOINT",
            "CANCEL QUERY",
            "CREATE ACCOUNT",
            "CREATE AI GATEWAY",
            "CREATE API INTEGRATION",
            "CREATE APPLICATION",
            "CREATE APPLICATION PACKAGE",
            "CREATE CATALOG INTEGRATION",
            "CREATE COLLABORATION",
            "CREATE COMPUTE POOL",
            "CREATE CUSTOM RUNTIME ENVIRONMENT",
            "CREATE DATA CONNECTIVITY PROXY",
            "CREATE DATABASE",
            "CREATE DATASTREAM SYSTEM",
            "CREATE EXTERNAL ACCESS INTEGRATION",
            "CREATE EXTERNAL CONSUMER",
            "CREATE EXTERNAL VOLUME",
            "CREATE FAILOVER GROUP",
            "CREATE INTEGRATION",
            "CREATE KAFKA SYSTEM",
            "CREATE LISTING",
            "CREATE MANAGED VPC",
            "CREATE MIGRATION",
            "CREATE NETWORK POLICY",
            "CREATE OPENFLOW DATA PLANE INTEGRATION",
            "CREATE OPENFLOW DEPLOYMENT",
            "CREATE OPENFLOW RUNTIME INTEGRATION",
            "CREATE ORGANIZATION LISTING",
            "CREATE POSTGRES INSTANCE",
            "CREATE PREVIEW APPLICATION",
            "CREATE PROVISIONED THROUGHPUT",
            "CREATE REPLICATION GROUP",
            "CREATE ROLE",
            "CREATE SECURITY INTEGRATION",
            "CREATE SHARE",
            "CREATE SNOWFLAKE INTELLIGENCE",
            "CREATE UPSTREAM REPOSITORY",
            "CREATE USER",
            "CREATE WAREHOUSE",
            "DELETE LINEAGE",
            "EXECUTE AGENT TASK",
            "EXECUTE ALERT",
            "EXECUTE AUTO CLASSIFICATION",
            "EXECUTE DATA METRIC FUNCTION",
            "EXECUTE MANAGED ALERT",
            "EXECUTE MANAGED TASK",
            "EXECUTE SPARK APPLICATION",
            "EXECUTE TASK",
            "IMPORT COLLABORATION",
            "IMPORT ORGANIZATION LISTING",
            "IMPORT ORGANIZATION USER GROUPS",
            "IMPORT SHARE",
            "INGEST LINEAGE",
            // As Snowflake spells it. No statement can name it: `ON` ends the list.
            "MANAGE ACCESS ON",
            "MANAGE ACCOUNT SUPPORT CASES",
            "MANAGE AI ACCESS BLOCKS",
            "MANAGE APPLICATION SPECIFICATIONS",
            "MANAGE ARTIFACT PUBLICATION",
            "MANAGE BILLING",
            "MANAGE BILLING SUBSCRIPTIONS",
            "MANAGE CALLER GRANTS",
            "MANAGE CORTEX EXTENSION SECURITY SCAN",
            "MANAGE DATA QUALITY",
            "MANAGE EVENT SHARING",
            "MANAGE FIREWALL_CONFIGURATION",
            "MANAGE GRANTS",
            "MANAGE LISTING AUTO FULFILLMENT",
            "MANAGE METADATA CONNECTORS",
            "MANAGE ORGANIZATION ACCESS",
            "MANAGE ORGANIZATION SUPPORT CASES",
            "MANAGE POLARIS CONNECTIONS",
            "MANAGE POSTGRES PRIVATE CONNECTIVITY",
            "MANAGE SERVICE CALLER ACCESS",
            "MANAGE SHARE TARGET",
            "MANAGE TENANTS",
            "MANAGE USER SUPPORT CASES",
            "MANAGE VISIBILITY",
            "MANAGE WAREHOUSES",
            "MODIFY EVENT TABLE",
            "MODIFY LOG EVENT LEVEL",
            "MODIFY LOG LEVEL",
            "MODIFY METRIC LEVEL",
            "MODIFY SESSION LOG EVENT LEVEL",
            "MODIFY SESSION LOG LEVEL",
            "MODIFY SESSION METRIC LEVEL",
            "MODIFY SESSION TRACE LEVEL",
            "MODIFY TRACE LEVEL",
            "MONITOR",
            "MONITOR CORTEX EXTENSIONS",
            "MONITOR EXECUTION",
            "MONITOR ROLE",
            "MONITOR SECURITY",
            "MONITOR SPARK APPLICATION",
            "MONITOR USAGE",
            "MONITOR USER",
            "OVERRIDE SHARE RESTRICTIONS",
            "PROVISION APPLICATION",
            "PURCHASE DATA EXCHANGE LISTING",
            "READ AI ACCESS BLOCKS",
            "READ PRIVATE IMAGE",
            "READ SESSION",
            "READ UNREDACTED AI OBSERVABILITY EVENTS TABLE",
            "READ UNREDACTED ERROR TABLE",
            "REPLICATE",
            "RESOLVE ALL",
            "SKIP CORTEX GUARD ACCOUNT ENFORCEMENT",
            "USE AI FUNCTIONS",
            "USE CORTEX TRAINING",
            "VIEW LINEAGE",
        ],
        more: &["CREATE DATA EXCHANGE LISTING"],
    },
    Privileges {
        kind: "ALERT",
        all: &["MONITOR", "OPERATE"],
        more: &[],
    },
    Privileges {
        kind: "DATABASE",
        all: &[
            "APPLY COMMENT",
            "APPLYBUDGET",
            "CREATE DATABASE ROLE",
            "CREATE SCHEMA",
            "EXECUTE AUTO CLASSIFICATION",
            "MODIFY",
            "MONITOR",
            "USAGE",
        ],
        more: &[
            "IMPORTED PRIVILEGES",
            "MANAGE DATA QUALITY",
            "MANAGE GRANTS",
        ],
    },
    Privileges {
        kind: "DYNAMIC TABLE",
        all: &["MONITOR", "OPERATE", "SELECT"],
        more: &["DELETE", "INSERT", "TRUNCATE", "UPDATE"],
    },
    Privileges {
        kind: "EVENT TABLE",
        all: &["APPLYBUDGET", "DELETE", "REFERENCES", "SELECT", "TRUNCATE"],
        more: &["INGEST TELEMETRY"],
    },
    Privileges {
        kind: "EXTERNAL TABLE",
        all: &["REFERENCES", "SELECT"],
        more: &[],
    },
    Privileges {
        kind: "EXTERNAL VOLUME",
        all: &["USAGE"],
        more: &[],
    },
    Privileges {
        kind: "FAILOVER GROUP",
        all: &["FAILOVER", "MODIFY", "MONITOR", "REPLICATE"],
        more: &[],
    },
    Privileges {
        kind: "FILE FORMAT",
        all: &["USAGE"],
        more: &[],
    },
    Privileges {
        kind: "FUNCTION",
        all: &["APPLY COMMENT", "MONITOR", "USAGE"],
        more: &[],
    },
    Privileges {
        kind: "ICEBERG TABLE",
        all: &[
            "APPLYBUDGET",
            "DELETE",
            "INSERT",
            "REFERENCES",
            "SELECT",
            "TRUNCATE",
            "UPDATE",
        ],
        more: &[],
    },
    Privileges {
        kind: "INTEGRATION",
        all: &["USAGE", "USE_ANY_ROLE"],
        more: &["MONITOR", "OPERATE"],
    },
    Privileges {
        kind: "MASKING POLICY",
        all: &["APPLY"],
        more: &[],
    },
    Privileges {
        kind: "MATERIALIZED VIEW",
        all: TABLE,
        more: &[],
    },
    Privileges {
        kind: "NETWORK POLICY",
        all: &[],
        more: &["USAGE"],
    },
    Privileges {
        kind: "PIPE",
        all: &["APPLY COMMENT", "APPLYBUDGET", "MONITOR", "OPERATE"],
        more: &[],
    },
    Privileges {
        kind: "PROCEDURE",
        all: &["APPLY COMMENT", "MONITOR", "USAGE"],
        more: &[],
    },
    Privileges {
        kind: "REPLICATION GROUP",
        all: &["MODIFY", "MONITOR", "REPLICATE"],
        more: &[],
    },
    Privileges {
        kind: "RESOURCE MONITOR",
        all: &["MODIFY", "MONITOR"],
        more: &[],
    },
    Privileges {
        kind: "ROW ACCESS POLICY",
        all: &["APPLY"],
        more: &[],
    },
    Privileges {
        kind: "SCHEMA",
        all: &[
            "ADD SEARCH OPTIMIZATION",
            "ADD SEMANTIC VIEW MATERIALIZATION",
            "APPLY COMMENT",
            "APPLYBUDGET",
            "CREATE AGENT",
            "CREATE AGENT TASK",
            "CREATE AGGREGATION POLICY",
            "CREATE ALERT",
            "CREATE APPLICATION SERVICE",
            "CREATE ARTIFACT REPOSITORY",
            "CREATE AUTHENTICATION POLICY",
            "CREATE BACKUP POLICY",
            "CREATE BACKUP SET",
            "CREATE COLLABORATION CODE OFFERING",
            "CREATE COLLABORATION DATA OFFERING",
            "CREATE COLLABORATION TEMPLATE OFFERING",
            "CREATE CONTACT",
            "CREATE CORTEX EXTENSION",
            "CREATE CORTEX SEARCH SERVICE",
            "CREATE DATA METRIC FUNCTION",
            "CREATE DATA MOVEMENT POLICY",
            "CREATE DATA MOVEMENT RULE",
            "CREATE DATASET",
            "CREATE DBT PROJECT",
            "CREATE DCM PROJECT",
            "CREATE DYNAMIC TABLE",
            "CREATE EVENT TABLE",
            "CREATE EXPERIMENT",
            "CREATE EXTERNAL AGENT",
            "CREATE EXTERNAL MCP SERVER",
            "CREATE EXTERNAL TABLE",
            "CREATE FEATURE POLICY",
            "CREATE FILE FORMAT",
            "CREATE FUNCTION",
            "CREATE GATEWAY",
            "CREATE GIT REPOSITORY",
            "CREATE HTTP RULE",
            "CREATE HYBRID TABLE",
            "CREATE ICEBERG TABLE",
            "CREATE IMAGE REPOSITORY",
            "CREATE INGRESS POLICY",
            "CREATE INTERACTIVE TABLE",
            "CREATE JOIN POLICY",
            "CREATE MAINTENANCE POLICY",
            "CREATE MANAGED MCP SERVER",
            "CREATE MASKING POLICY",
            "CREATE MATERIALIZED VIEW",
            "CREATE MCP SERVER",
            "CREATE METADATA CONNECTOR",
            "CREATE MODEL",
            "CREATE MODEL MONITOR",
            "CREATE MULTI PARTY APPROVAL POLICY",
            "CREATE NETWORK RULE",
            "CREATE NOTEBOOK",
            "CREATE NOTEBOOK PROJECT",
            "CREATE ONLINE FEATURE TABLE",
            "CREATE OPENFLOW CONNECTOR",
            "CREATE OPENFLOW RUNTIME",
            "CREATE PACKAGES POLICY",
            "CREATE PASSWORD POLICY",
            "CREATE PIPE",
            "CREATE PRIVACY POLICY",
            "CREATE PROCEDURE",
            "CREATE PROJECTION POLICY",
            "CREATE RESOURCE GROUP",
            "CREATE RESTRICTED SESSION SCOPE",
            "CREATE ROW ACCESS POLICY",
            "CREATE SECRET",
            "CREATE SEMANTIC VIEW",
            "CREATE SEQUENCE",
            "CREATE SERVICE",
            "CREATE SERVICE CLASS",
            "CREATE SESSION POLICY",
            "CREATE SNAPSHOT",
            "CREATE STAGE",
            "CREATE STORAGE LIFECYCLE POLICY",
            "CREATE STREAM",
            "CREATE STREAMLIT",
            "CREATE TABLE",
            "CREATE TAG",
            "CREATE TASK",
            "CREATE TEMPORARY TABLE",
            "CREATE TOKENIZATION POLICY",
            "CREATE TYPE",
            "CREATE VARIABLE",
            "CREATE VIEW",
            "CREATE WORKSPACE",
            "CREATE ZEROCOPY CONNECTOR",
            "EXECUTE AUTO CLASSIFICATION",
            "MODIFY",
            "MONITOR",
            "USAGE",
        ],
        more: &["MANAGE DATA QUALITY", "MANAGE GRANTS"],
    },
    Privileges {
        kind: "SECRET",
        all: &["MODIFY", "READ", "USAGE"],
        more: &[],
    },
    Privileges {
        kind: "SEQUENCE",
        all: &["USAGE"],
        more: &[],
    },
    Privileges {
        kind: "STREAM",
        all: &["SELECT"],
        more: &[],
    },
    Privileges {
        kind: "TABLE",
        all: TABLE,
        more: &[],
    },
    Privileges {
        kind: "TAG",
        all: &["APPLY", "APPLYBUDGET", "MODIFY", "MONITOR", "READ"],
        more: &[],
    },
    Privileges {
        kind: "TASK",
        all: &["APPLY COMMENT", "APPLYBUDGET", "MONITOR", "OPERATE"],
        more: &[],
    },
    Privileges {
        kind: "USER",
        all: &[
            "IMPERSONATE",
            "MODIFY PROGRAMMATIC AUTHENTICATION METHODS",
            "MONITOR",
        ],
        more: &[],
    },
    Privileges {
        kind: "VIEW",
        all: &[
            "APPLY COMMENT",
            "APPLYBUDGET",
            "DELETE",
            "DELETE ERROR TABLE",
            "EVOLVE SCHEMA",
            "INSERT",
            "REBUILD",
            "REFERENCES",
            "SELECT",
            "SELECT ERROR TABLE",
            "TRUNCATE",
            "UPDATE",
            "VIEW EXPANDED QUERY PROFILE",
        ],
        more: &[],
    },
    Privileges {
        kind: "WAREHOUSE",
        all: &[
            "APPLYBUDGET",
            "MANAGE ATTACHED TABLES",
            "MODIFY",
            "MONITOR",
            "OPERATE",
            "USAGE",
        ],
        more: &[],
    },
];

/// Privileges of a stage. `ALL` grants `USAGE` only on an external stage.
const STAGE: &[&str] = &["READ", "USAGE", "WRITE"];

fn find(kind: &str) -> Option<&'static Privileges> {
    KINDS.iter().find(|k| k.kind == kind)
}

/// Whether snowmock has the privileges of this kind of object. A privilege on
/// any other kind is refused as not supported.
#[must_use]
pub fn knows(kind: &str) -> bool {
    kind == "STAGE" || find(kind).is_some()
}

/// How a privilege and a kind of object go together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fit {
    /// The privilege can be granted on the kind.
    Grantable,
    /// It is a privilege, of other kinds.
    OtherKind,
    /// `CREATE <type>` of a type that no kind has a privilege for.
    NoSuchType,
    /// No kind has it: not a privilege at all, as far as snowmock knows.
    NoSuchPrivilege,
}

/// How `privilege` (upper-case, single spaces) goes with an object of `kind`.
#[must_use]
pub fn fit(kind: &str, privilege: &str) -> Fit {
    let of = |k: &Privileges| k.all.contains(&privilege) || k.more.contains(&privilege);
    if (kind == "STAGE" && STAGE.contains(&privilege)) || find(kind).is_some_and(of) {
        Fit::Grantable
    } else if STAGE.contains(&privilege) || KINDS.iter().any(of) {
        Fit::OtherKind
    } else if privilege.starts_with("CREATE ") {
        Fit::NoSuchType
    } else {
        Fit::NoSuchPrivilege
    }
}

/// What `ALL [PRIVILEGES]` grants on an object of `kind`, or `None` when
/// snowmock has no list for it. `external` says whether a stage is external.
#[must_use]
pub fn all(kind: &str, external: bool) -> Option<&'static [&'static str]> {
    match kind {
        "STAGE" if external => Some(STAGE),
        "STAGE" => Some(&["READ", "WRITE"]),
        _ => find(kind).map(|k| k.all).filter(|all| !all.is_empty()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_are_sorted_and_disjoint() {
        for k in KINDS {
            assert!(k.all.is_sorted(), "{}", k.kind);
            assert!(k.more.is_sorted(), "{}", k.kind);
            assert!(k.all.iter().all(|p| !k.more.contains(p)), "{}", k.kind);
            assert!(!k.all.contains(&"OWNERSHIP") && !k.more.contains(&"OWNERSHIP"));
        }
        assert!(KINDS.is_sorted_by_key(|k| k.kind));
    }

    #[test]
    fn privileges_by_kind() {
        for (kind, privilege, expected) in [
            ("TABLE", "SELECT", Fit::Grantable),
            ("TABLE", "USAGE", Fit::OtherKind),
            ("TABLE", "CREATE TABLE", Fit::OtherKind),
            ("TABLE", "FLY", Fit::NoSuchPrivilege),
            ("VIEW", "DELETE", Fit::Grantable),
            ("STAGE", "READ", Fit::Grantable),
            ("STAGE", "SELECT", Fit::OtherKind),
            ("SCHEMA", "CREATE TABLE", Fit::Grantable),
            ("SCHEMA", "CREATE WAREHOUSE", Fit::OtherKind),
            ("SCHEMA", "CREATE BANANA", Fit::NoSuchType),
            ("SCHEMA", "CREATE ", Fit::NoSuchType),
            ("ACCOUNT", "CREATE WAREHOUSE", Fit::Grantable),
            ("ACCOUNT", "CREATE TABLE", Fit::OtherKind),
            ("ACCOUNT", "CREATE BANANA", Fit::NoSuchType),
            ("ACCOUNT", "MANAGE GRANTS", Fit::Grantable),
            ("DATABASE", "CREATE DATABASE ROLE", Fit::Grantable),
        ] {
            assert_eq!(fit(kind, privilege), expected, "{privilege} on {kind}");
        }
        assert!(!knows("ROLE"));
        assert_eq!(all("STAGE", true), Some(&["READ", "USAGE", "WRITE"][..]));
        assert_eq!(all("STAGE", false), Some(&["READ", "WRITE"][..]));
        assert_eq!(all("NETWORK POLICY", false), None);
    }
}
