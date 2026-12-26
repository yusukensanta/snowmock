//! The columns of the `INFORMATION_SCHEMA` views, recorded on 2026-12-25.
//!
//! A column has two types on Snowflake: the one that a query's result reports
//! ([`ViewColumn::ty`]) and the one that `INFORMATION_SCHEMA.COLUMNS` and
//! `DESCRIBE VIEW` say it was declared with ([`ViewColumn::declared`]).

use snowmock_core::SfType;

use super::ViewColumn;

/// The type of a text column without a length of its own in a result: 128 MiB.
const LONG: SfType = chars(134_217_728);

const fn chars(length: u32) -> SfType {
    SfType::Varchar { length }
}

const fn digits(precision: u8) -> SfType {
    SfType::Number {
        precision,
        scale: 0,
    }
}

/// A column with its type in a result and whether it can be NULL there, and
/// the same as declared.
const fn column(
    name: &'static str,
    (ty, nullable): (SfType, bool),
    (declared, declared_nullable): (SfType, bool),
) -> ViewColumn {
    ViewColumn {
        name,
        ty,
        nullable,
        declared,
        declared_nullable,
    }
}

/// Text that is declared `NOT NULL`; a result says it can be NULL.
const fn name(name: &'static str) -> ViewColumn {
    column(name, (LONG, true), (SfType::TEXT, false))
}

const fn text(name: &'static str) -> ViewColumn {
    column(name, (LONG, true), (SfType::TEXT, true))
}

const fn number(name: &'static str) -> ViewColumn {
    column(name, (digits(38), true), (digits(9), true))
}

/// The radix of a precision: 10 or NULL.
const fn radix(name: &'static str) -> ViewColumn {
    column(name, (digits(2), true), (digits(9), true))
}

const fn ltz(name: &'static str) -> ViewColumn {
    column(
        name,
        (SfType::TimestampLtz { scale: 3 }, true),
        (SfType::TimestampLtz { scale: 9 }, true),
    )
}

/// `YES` or `NO`.
const fn flag(name: &'static str) -> ViewColumn {
    column(name, (chars(3), false), (chars(3), true))
}

/// A column of the SQL standard that is always NULL.
const fn unused(name: &'static str) -> ViewColumn {
    column(name, (chars(0), true), (SfType::TEXT, true))
}

pub(super) const APPLICABLE_ROLES: &[ViewColumn] = &[
    name("GRANTEE"),
    name("ROLE_NAME"),
    name("ROLE_OWNER"),
    column("IS_GRANTABLE", (chars(2), false), (chars(3), true)),
];

pub(super) const ENABLED_ROLES: &[ViewColumn] = &[name("ROLE_NAME"), name("ROLE_OWNER")];

pub(super) const DATABASES: &[ViewColumn] = &[
    name("DATABASE_NAME"),
    name("DATABASE_OWNER"),
    flag("IS_TRANSIENT"),
    text("COMMENT"),
    ltz("CREATED"),
    ltz("LAST_ALTERED"),
    number("RETENTION_TIME"),
    column("TYPE", (chars(19), false), (SfType::TEXT, false)),
    text("REPLICABLE_WITH_FAILOVER_GROUPS"),
    text("OWNER_ROLE_TYPE"),
];

pub(super) const SCHEMATA: &[ViewColumn] = &[
    name("CATALOG_NAME"),
    name("SCHEMA_NAME"),
    name("SCHEMA_OWNER"),
    flag("IS_TRANSIENT"),
    flag("IS_MANAGED_ACCESS"),
    number("RETENTION_TIME"),
    unused("DEFAULT_CHARACTER_SET_CATALOG"),
    unused("DEFAULT_CHARACTER_SET_SCHEMA"),
    unused("DEFAULT_CHARACTER_SET_NAME"),
    unused("SQL_PATH"),
    ltz("CREATED"),
    ltz("LAST_ALTERED"),
    text("COMMENT"),
    text("REPLICABLE_WITH_FAILOVER_GROUPS"),
    text("OWNER_ROLE_TYPE"),
];

pub(super) const TABLES: &[ViewColumn] = &[
    name("TABLE_CATALOG"),
    name("TABLE_SCHEMA"),
    name("TABLE_NAME"),
    name("TABLE_OWNER"),
    name("TABLE_TYPE"),
    column("IS_TRANSIENT", (LONG, true), (chars(3), true)),
    text("CLUSTERING_KEY"),
    column("ROW_COUNT", (digits(38), true), (digits(38), true)),
    column("BYTES", (digits(38), true), (digits(38), true)),
    number("RETENTION_TIME"),
    unused("SELF_REFERENCING_COLUMN_NAME"),
    unused("REFERENCE_GENERATION"),
    unused("USER_DEFINED_TYPE_CATALOG"),
    unused("USER_DEFINED_TYPE_SCHEMA"),
    unused("USER_DEFINED_TYPE_NAME"),
    flag("IS_INSERTABLE_INTO"),
    flag("IS_TYPED"),
    unused("COMMIT_ACTION"),
    ltz("CREATED"),
    ltz("LAST_ALTERED"),
    ltz("LAST_DDL"),
    text("LAST_DDL_BY"),
    flag("AUTO_CLUSTERING_ON"),
    text("COMMENT"),
    flag("IS_TEMPORARY"),
    flag("IS_ICEBERG"),
    flag("IS_DYNAMIC"),
    flag("IS_IMMUTABLE"),
    flag("IS_HYBRID"),
    flag("ROW_TIMESTAMP_ON"),
    flag("ERROR_LOGGING"),
    flag("IS_INTERACTIVE"),
    flag("IS_CLUSTER_BY_AUTO"),
];

pub(super) const VIEWS: &[ViewColumn] = &[
    name("TABLE_CATALOG"),
    name("TABLE_SCHEMA"),
    name("TABLE_NAME"),
    name("TABLE_OWNER"),
    name("VIEW_DEFINITION"),
    column("CHECK_OPTION", (chars(4), false), (SfType::TEXT, true)),
    column("IS_UPDATABLE", (chars(2), false), (chars(3), true)),
    column("INSERTABLE_INTO", (chars(2), false), (chars(3), true)),
    flag("IS_SECURE"),
    ltz("CREATED"),
    ltz("LAST_ALTERED"),
    ltz("LAST_DDL"),
    text("LAST_DDL_BY"),
    text("COMMENT"),
];

pub(super) const COLUMNS: &[ViewColumn] = &[
    name("TABLE_CATALOG"),
    name("TABLE_SCHEMA"),
    name("TABLE_NAME"),
    name("COLUMN_NAME"),
    number("ORDINAL_POSITION"),
    name("COLUMN_DEFAULT"),
    flag("IS_NULLABLE"),
    name("DATA_TYPE"),
    number("CHARACTER_MAXIMUM_LENGTH"),
    number("CHARACTER_OCTET_LENGTH"),
    number("NUMERIC_PRECISION"),
    radix("NUMERIC_PRECISION_RADIX"),
    number("NUMERIC_SCALE"),
    number("DATETIME_PRECISION"),
    unused("INTERVAL_TYPE"),
    number("INTERVAL_PRECISION"),
    unused("CHARACTER_SET_CATALOG"),
    unused("CHARACTER_SET_SCHEMA"),
    unused("CHARACTER_SET_NAME"),
    unused("COLLATION_CATALOG"),
    unused("COLLATION_SCHEMA"),
    text("COLLATION_NAME"),
    unused("DOMAIN_CATALOG"),
    unused("DOMAIN_SCHEMA"),
    unused("DOMAIN_NAME"),
    unused("UDT_CATALOG"),
    unused("UDT_SCHEMA"),
    unused("UDT_NAME"),
    unused("SCOPE_CATALOG"),
    unused("SCOPE_SCHEMA"),
    unused("SCOPE_NAME"),
    column("MAXIMUM_CARDINALITY", (chars(0), true), (digits(9), true)),
    text("DTD_IDENTIFIER"),
    column("IS_SELF_REFERENCING", (chars(2), false), (chars(3), true)),
    flag("IS_IDENTITY"),
    text("IDENTITY_GENERATION"),
    column("IDENTITY_START", (digits(38), true), (SfType::TEXT, true)),
    column(
        "IDENTITY_INCREMENT",
        (digits(38), true),
        (SfType::TEXT, true),
    ),
    unused("IDENTITY_MAXIMUM"),
    unused("IDENTITY_MINIMUM"),
    text("IDENTITY_CYCLE"),
    column("IDENTITY_ORDERED", (LONG, true), (chars(3), true)),
    text("SCHEMA_EVOLUTION_RECORD"),
    text("DATA_TYPE_ALIAS"),
    text("COMMENT"),
    text("EXPRESSION"),
    text("KIND"),
];

pub(super) const SEQUENCES: &[ViewColumn] = &[
    name("SEQUENCE_CATALOG"),
    name("SEQUENCE_SCHEMA"),
    name("SEQUENCE_NAME"),
    name("SEQUENCE_OWNER"),
    column("DATA_TYPE", (chars(6), false), (SfType::TEXT, false)),
    column("NUMERIC_PRECISION", (digits(2), false), (digits(9), false)),
    column(
        "NUMERIC_PRECISION_RADIX",
        (digits(2), false),
        (digits(9), false),
    ),
    column("NUMERIC_SCALE", (digits(1), false), (digits(9), false)),
    text("START_VALUE"),
    column("MINIMUM_VALUE", (chars(20), false), (SfType::TEXT, true)),
    column("MAXIMUM_VALUE", (chars(19), false), (SfType::TEXT, true)),
    text("NEXT_VALUE"),
    text("INCREMENT"),
    column("CYCLE_OPTION", (chars(2), false), (chars(3), true)),
    ltz("CREATED"),
    ltz("LAST_ALTERED"),
    flag("ORDERED"),
    text("COMMENT"),
];

pub(super) const STAGES: &[ViewColumn] = &[
    name("STAGE_CATALOG"),
    name("STAGE_SCHEMA"),
    name("STAGE_NAME"),
    text("STAGE_URL"),
    text("STAGE_REGION"),
    text("STAGE_TYPE"),
    text("STAGE_OWNER"),
    text("COMMENT"),
    ltz("CREATED"),
    ltz("LAST_ALTERED"),
    text("ENDPOINT"),
    column(
        "DIRECTORY_ENABLED",
        (SfType::Boolean, true),
        (SfType::Boolean, true),
    ),
];

pub(super) const FILE_FORMATS: &[ViewColumn] = &[
    name("FILE_FORMAT_CATALOG"),
    name("FILE_FORMAT_SCHEMA"),
    name("FILE_FORMAT_NAME"),
    name("FILE_FORMAT_OWNER"),
    name("FILE_FORMAT_TYPE"),
    column("RECORD_DELIMITER", (LONG, true), (chars(1), true)),
    column("FIELD_DELIMITER", (LONG, true), (chars(1), true)),
    number("SKIP_HEADER"),
    text("DATE_FORMAT"),
    text("TIME_FORMAT"),
    text("TIMESTAMP_FORMAT"),
    text("BINARY_FORMAT"),
    column("ESCAPE", (LONG, true), (chars(1), true)),
    column("ESCAPE_UNENCLOSED_FIELD", (LONG, true), (chars(1), true)),
    text("TRIM_SPACE"),
    text("FIELD_OPTIONALLY_ENCLOSED_BY"),
    text("NULL_IF"),
    text("COMPRESSION"),
    text("ERROR_ON_COLUMN_COUNT_MISMATCH"),
    ltz("CREATED"),
    ltz("LAST_ALTERED"),
    text("COMMENT"),
];

pub(super) const FUNCTIONS: &[ViewColumn] = &[
    name("FUNCTION_CATALOG"),
    name("FUNCTION_SCHEMA"),
    name("FUNCTION_NAME"),
    name("FUNCTION_OWNER"),
    name("ARGUMENT_SIGNATURE"),
    name("DATA_TYPE"),
    number("CHARACTER_MAXIMUM_LENGTH"),
    number("CHARACTER_OCTET_LENGTH"),
    number("NUMERIC_PRECISION"),
    radix("NUMERIC_PRECISION_RADIX"),
    number("NUMERIC_SCALE"),
    name("FUNCTION_LANGUAGE"),
    text("FUNCTION_DEFINITION"),
    text("VOLATILITY"),
    flag("IS_NULL_CALL"),
    flag("IS_SECURE"),
    ltz("CREATED"),
    ltz("LAST_ALTERED"),
    text("COMMENT"),
    flag("IS_EXTERNAL"),
    text("API_INTEGRATION"),
    text("CONTEXT_HEADERS"),
    number("MAX_BATCH_ROWS"),
    text("REQUEST_TRANSLATOR"),
    text("RESPONSE_TRANSLATOR"),
    text("COMPRESSION"),
    text("IMPORTS"),
    text("HANDLER"),
    text("TARGET_PATH"),
    text("RUNTIME_VERSION"),
    text("PACKAGES"),
    text("INSTALLED_PACKAGES"),
    flag("IS_MEMOIZABLE"),
    text("EXTERNAL_ACCESS_INTEGRATIONS"),
    text("SECRETS"),
    flag("IS_DATA_METRIC"),
    flag("IS_AGGREGATE"),
    text("ARTIFACT_REPOSITORY"),
];

pub(super) const TABLE_CONSTRAINTS: &[ViewColumn] = &[
    name("CONSTRAINT_CATALOG"),
    name("CONSTRAINT_SCHEMA"),
    name("CONSTRAINT_NAME"),
    name("TABLE_CATALOG"),
    name("TABLE_SCHEMA"),
    name("TABLE_NAME"),
    name("CONSTRAINT_TYPE"),
    flag("IS_DEFERRABLE"),
    flag("INITIALLY_DEFERRED"),
    flag("ENFORCED"),
    text("COMMENT"),
    ltz("CREATED"),
    ltz("LAST_ALTERED"),
    flag("RELY"),
];

pub(super) const REFERENTIAL_CONSTRAINTS: &[ViewColumn] = &[
    name("CONSTRAINT_CATALOG"),
    name("CONSTRAINT_SCHEMA"),
    name("CONSTRAINT_NAME"),
    name("UNIQUE_CONSTRAINT_CATALOG"),
    name("UNIQUE_CONSTRAINT_SCHEMA"),
    name("UNIQUE_CONSTRAINT_NAME"),
    name("MATCH_OPTION"),
    name("UPDATE_RULE"),
    name("DELETE_RULE"),
    text("COMMENT"),
    ltz("CREATED"),
    ltz("LAST_ALTERED"),
];

pub(super) const PROCEDURES: &[ViewColumn] = &[
    name("PROCEDURE_CATALOG"),
    name("PROCEDURE_SCHEMA"),
    name("PROCEDURE_NAME"),
    name("PROCEDURE_OWNER"),
    name("ARGUMENT_SIGNATURE"),
    name("DATA_TYPE"),
    number("CHARACTER_MAXIMUM_LENGTH"),
    number("CHARACTER_OCTET_LENGTH"),
    number("NUMERIC_PRECISION"),
    radix("NUMERIC_PRECISION_RADIX"),
    number("NUMERIC_SCALE"),
    name("PROCEDURE_LANGUAGE"),
    text("PROCEDURE_DEFINITION"),
    ltz("CREATED"),
    ltz("LAST_ALTERED"),
    text("COMMENT"),
    text("EXTERNAL_ACCESS_INTEGRATIONS"),
    text("SECRETS"),
    text("RUNTIME_VERSION"),
    text("PACKAGES"),
    text("INSTALLED_PACKAGES"),
    text("ARTIFACT_REPOSITORY"),
];

pub(super) const INFORMATION_SCHEMA_CATALOG_NAME: &[ViewColumn] = &[name("CATALOG_NAME")];
