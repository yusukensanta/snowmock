//! Which privileges exist for which kind of object.
//!
//! The lists follow Snowflake's privilege reference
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

const TABLE: &[&str] = &[
    "APPLYBUDGET",
    "DELETE",
    "EVOLVE SCHEMA",
    "INSERT",
    "REFERENCES",
    "SELECT",
    "TRUNCATE",
    "UPDATE",
];

const KINDS: &[Privileges] = &[
    Privileges {
        kind: "ALERT",
        all: &["MONITOR", "OPERATE"],
        more: &[],
    },
    Privileges {
        kind: "DATABASE",
        all: &[
            "APPLYBUDGET",
            "CREATE DATABASE ROLE",
            "CREATE SCHEMA",
            "MODIFY",
            "MONITOR",
            "USAGE",
        ],
        more: &[
            "EXECUTE AUTO CLASSIFICATION",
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
        all: &[],
        more: &["APPLY"],
    },
    Privileges {
        kind: "MATERIALIZED VIEW",
        all: &["APPLYBUDGET", "REFERENCES", "SELECT"],
        more: &[],
    },
    Privileges {
        kind: "NETWORK POLICY",
        all: &[],
        more: &["USAGE"],
    },
    Privileges {
        kind: "PIPE",
        all: &["APPLYBUDGET", "MONITOR", "OPERATE"],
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
        all: &[],
        more: &["APPLY"],
    },
    Privileges {
        kind: "SCHEMA",
        all: &[
            "ADD SEARCH OPTIMIZATION",
            "APPLYBUDGET",
            "CREATE ALERT",
            "CREATE DYNAMIC TABLE",
            "CREATE EVENT TABLE",
            "CREATE EXTERNAL TABLE",
            "CREATE FILE FORMAT",
            "CREATE FUNCTION",
            "CREATE ICEBERG TABLE",
            "CREATE MASKING POLICY",
            "CREATE MATERIALIZED VIEW",
            "CREATE NETWORK RULE",
            "CREATE PIPE",
            "CREATE PROCEDURE",
            "CREATE ROW ACCESS POLICY",
            "CREATE SECRET",
            "CREATE SEQUENCE",
            "CREATE STAGE",
            "CREATE STREAM",
            "CREATE TABLE",
            "CREATE TAG",
            "CREATE TASK",
            "CREATE VIEW",
            "MODIFY",
            "MONITOR",
            "USAGE",
        ],
        more: &[
            "EXECUTE AUTO CLASSIFICATION",
            "MANAGE DATA QUALITY",
            "MANAGE GRANTS",
        ],
    },
    Privileges {
        kind: "SECRET",
        all: &[],
        more: &["MODIFY", "READ", "USAGE"],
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
        more: &["SELECT ERROR TABLE"],
    },
    Privileges {
        kind: "TAG",
        all: &[],
        more: &["APPLY", "READ"],
    },
    Privileges {
        kind: "TASK",
        all: &["APPLYBUDGET", "MONITOR", "OPERATE"],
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
        all: &["REFERENCES", "SELECT"],
        more: &[],
    },
    Privileges {
        kind: "WAREHOUSE",
        all: &["APPLYBUDGET", "MODIFY", "MONITOR", "OPERATE", "USAGE"],
        more: &["MANAGE ATTACHED TABLES"],
    },
];

/// Privileges of a stage. Which of them `ALL` grants depends on whether the
/// stage is internal (`READ`, `WRITE`) or external (`USAGE`).
const STAGE: &[&str] = &["READ", "USAGE", "WRITE"];

/// Global privileges (`ON ACCOUNT`) with a fixed name. A privilege to create
/// something (`CREATE <type>`) is accepted for any type, here and on a schema.
const ACCOUNT: &[&str] = &[
    "APPLY AGGREGATION POLICY",
    "APPLY AUTHENTICATION POLICY",
    "APPLY JOIN POLICY",
    "APPLY MASKING POLICY",
    "APPLY PACKAGES POLICY",
    "APPLY PASSWORD POLICY",
    "APPLY PRIVACY POLICY",
    "APPLY PROJECTION POLICY",
    "APPLY ROW ACCESS POLICY",
    "APPLY SESSION POLICY",
    "APPLY TAG",
    "ATTACH POLICY",
    "AUDIT",
    "BIND SERVICE ENDPOINT",
    "CANCEL QUERY",
    "EXECUTE ALERT",
    "EXECUTE DATA METRIC FUNCTION",
    "EXECUTE MANAGED ALERT",
    "EXECUTE MANAGED TASK",
    "EXECUTE TASK",
    "IMPORT ORGANIZATION LISTING",
    "IMPORT SHARE",
    "MANAGE ACCOUNT SUPPORT CASES",
    "MANAGE DATA QUALITY",
    "MANAGE GRANTS",
    "MANAGE USER SUPPORT CASES",
    "MANAGE WAREHOUSES",
    "MODIFY LOG LEVEL",
    "MODIFY METRIC LEVEL",
    "MODIFY SESSION LOG LEVEL",
    "MODIFY SESSION METRIC LEVEL",
    "MODIFY SESSION TRACE LEVEL",
    "MODIFY TRACE LEVEL",
    "MONITOR",
    "MONITOR EXECUTION",
    "MONITOR SECURITY",
    "MONITOR USAGE",
    "OVERRIDE SHARE RESTRICTIONS",
    "PURCHASE DATA EXCHANGE LISTING",
    "READ SESSION",
    "RESOLVE ALL",
    "VIEW LINEAGE",
];

fn find(kind: &str) -> Option<&'static Privileges> {
    KINDS.iter().find(|k| k.kind == kind)
}

/// Whether snowmock has the privileges of this kind of object. A privilege on
/// any other kind is refused as not supported.
#[must_use]
pub fn knows(kind: &str) -> bool {
    kind == "ACCOUNT" || kind == "STAGE" || find(kind).is_some()
}

/// Whether `privilege` (upper-case, single spaces) can be granted on an object
/// of `kind`.
#[must_use]
pub fn grantable(kind: &str, privilege: &str) -> bool {
    let creates = privilege.starts_with("CREATE ") && privilege.len() > "CREATE ".len();
    match kind {
        "ACCOUNT" => creates || ACCOUNT.contains(&privilege),
        "STAGE" => STAGE.contains(&privilege),
        "SCHEMA" if creates => true,
        _ => find(kind).is_some_and(|k| k.all.contains(&privilege) || k.more.contains(&privilege)),
    }
}

/// What `ALL [PRIVILEGES]` grants on an object of `kind`, or `None` when
/// snowmock has no list for it. `external` says whether a stage is external.
#[must_use]
pub fn all(kind: &str, external: bool) -> Option<&'static [&'static str]> {
    match kind {
        "STAGE" if external => Some(&["USAGE"]),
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
        assert!(ACCOUNT.is_sorted());
    }

    #[test]
    fn privileges_by_kind() {
        assert!(grantable("TABLE", "SELECT"));
        assert!(!grantable("TABLE", "USAGE"));
        assert!(grantable("SCHEMA", "CREATE TABLE"));
        assert!(grantable("SCHEMA", "CREATE SOMETHING NEW"));
        assert!(!grantable("SCHEMA", "CREATE "));
        assert!(grantable("ACCOUNT", "CREATE WAREHOUSE"));
        assert!(grantable("ACCOUNT", "MANAGE GRANTS"));
        assert!(!grantable("DATABASE", "CREATE TABLE"));
        assert!(!grantable("ROLE", "USAGE"));
        assert!(!knows("ROLE"));
        assert_eq!(all("VIEW", false), Some(&["REFERENCES", "SELECT"][..]));
        assert_eq!(all("STAGE", true), Some(&["USAGE"][..]));
        assert_eq!(all("STAGE", false), Some(&["READ", "WRITE"][..]));
        assert_eq!(all("TAG", false), None);
        assert_eq!(all("ACCOUNT", false), None);
    }
}
