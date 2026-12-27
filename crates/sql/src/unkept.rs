//! The options of a `CREATE` or an `ALTER` that the parser reads and snowmock
//! doesn't keep: they are refused, not dropped (#986). Each statement is taken
//! apart without `..`, so that a field that the parser learns to read can't go
//! unnoticed.

use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{AlterTable, CreateTable, DropBehavior, HiveDistributionStyle, Statement};

/// The first option of a statement that is written and that snowmock doesn't
/// keep.
pub(crate) fn refuse(of: &str, options: &[(&str, bool)]) -> SfResult<()> {
    match options.iter().find(|(_, written)| *written) {
        Some((option, _)) => Err(SfError::not_supported(format!("{of} with {option}"))),
        None => Ok(()),
    }
}

/// Refuses the options of a `CREATE TABLE` that would be dropped. Every field
/// of the parsed statement is named here, so that one that the parser learns to
/// read can't be dropped unnoticed.
#[allow(clippy::too_many_lines)] // One list: every field of the statement.
pub(crate) fn table(ct: &CreateTable, other_options: bool) -> SfResult<()> {
    let CreateTable {
        // What the table is made from.
        name: _,
        columns: _,
        constraints: _,
        query: _,
        like: _,
        clone: _,
        // What is kept, or handled where the statement is compiled.
        or_replace: _,
        if_not_exists: _,
        temporary: _,
        transient: _,
        volatile: _,
        global: _,
        comment: _,
        cluster_by: _,
        copy_grants: _,
        data_retention_time_in_days: _,
        // Its `COMMENT`; others are refused below.
        table_options: _,
        hive_distribution,
        hive_formats,
        external,
        dynamic,
        unlogged,
        iceberg,
        snapshot,
        file_format,
        location,
        sqlite_table_options,
        version,
        on_commit,
        on_cluster,
        primary_key,
        order_by,
        partition_by,
        clustered_by,
        inherits,
        partition_of,
        for_values,
        enable_schema_evolution,
        change_tracking,
        max_data_extension_time_in_days,
        default_ddl_collation,
        with_aggregation_policy,
        with_row_access_policy,
        with_storage_lifecycle_policy,
        with_tags,
        external_volume,
        with_connection,
        base_location,
        catalog,
        catalog_sync,
        storage_serialization_policy,
        target_lag,
        warehouse,
        refresh_mode,
        initialize,
        require_user,
        diststyle,
        distkey,
        sortkey,
        backup,
        multiset,
        fallback,
        with_data,
    } = ct;
    refuse(
        "CREATE TABLE",
        &[
            ("table options other than COMMENT", other_options),
            ("EXTERNAL", *external),
            ("DYNAMIC", *dynamic),
            ("UNLOGGED", *unlogged),
            ("ICEBERG", *iceberg),
            ("SNAPSHOT", *snapshot),
            (
                "Hive clauses",
                *hive_distribution != HiveDistributionStyle::NONE || hive_formats.is_some(),
            ),
            ("a file format", file_format.is_some()),
            ("LOCATION", location.is_some()),
            ("SQLite clauses", !sqlite_table_options.options.is_empty()),
            ("AT | BEFORE", version.is_some() && ct.clone.is_none()),
            ("ON COMMIT", on_commit.is_some()),
            ("ON CLUSTER", on_cluster.is_some()),
            ("PRIMARY KEY after the columns", primary_key.is_some()),
            ("ORDER BY", order_by.is_some()),
            ("PARTITION BY", partition_by.is_some()),
            ("CLUSTERED BY", clustered_by.is_some()),
            ("INHERITS", inherits.is_some()),
            (
                "PARTITION OF",
                partition_of.is_some() || for_values.is_some(),
            ),
            // Off is what a table has anyway (recorded 2026-12-27).
            (
                "ENABLE_SCHEMA_EVOLUTION",
                *enable_schema_evolution == Some(true),
            ),
            ("CHANGE_TRACKING", *change_tracking == Some(true)),
            (
                "MAX_DATA_EXTENSION_TIME_IN_DAYS",
                max_data_extension_time_in_days.is_some(),
            ),
            ("DEFAULT_DDL_COLLATION", default_ddl_collation.is_some()),
            ("AGGREGATION POLICY", with_aggregation_policy.is_some()),
            ("ROW ACCESS POLICY", with_row_access_policy.is_some()),
            (
                "STORAGE LIFECYCLE POLICY",
                with_storage_lifecycle_policy.is_some(),
            ),
            ("TAG", with_tags.is_some()),
            ("EXTERNAL_VOLUME", external_volume.is_some()),
            ("CONNECTION", with_connection.is_some()),
            ("BASE_LOCATION", base_location.is_some()),
            ("CATALOG", catalog.is_some()),
            ("CATALOG_SYNC", catalog_sync.is_some()),
            (
                "STORAGE_SERIALIZATION_POLICY",
                storage_serialization_policy.is_some(),
            ),
            ("TARGET_LAG", target_lag.is_some()),
            ("WAREHOUSE", warehouse.is_some()),
            ("REFRESH_MODE", refresh_mode.is_some()),
            ("INITIALIZE", initialize.is_some()),
            ("REQUIRE USER", *require_user),
            (
                "Redshift clauses",
                diststyle.is_some() || distkey.is_some() || sortkey.is_some() || backup.is_some(),
            ),
            ("MULTISET", multiset.is_some() || fallback.is_some()),
            ("WITH DATA", with_data.is_some()),
        ],
    )
}

/// Refuses `RESTRICT`: a drop here is as with `CASCADE`, which is the default.
pub(crate) fn restrict(behavior: Option<DropBehavior>) -> SfResult<()> {
    refuse(
        "ALTER TABLE ... DROP",
        &[("RESTRICT", behavior == Some(DropBehavior::Restrict))],
    )
}

/// The clauses of an `ALTER TABLE` itself.
pub(crate) fn alter_table(alter: &AlterTable) -> SfResult<()> {
    let AlterTable {
        name: _,
        if_exists: _,
        operations: _,
        end_token: _,
        only,
        location,
        on_cluster,
        table_type,
    } = alter;
    // Those types are objects of their own here, not tables.
    refuse(
        "ALTER TABLE",
        &[
            ("ONLY", *only),
            ("LOCATION", location.is_some()),
            ("ON CLUSTER", on_cluster.is_some()),
            (
                "the type ICEBERG, DYNAMIC or EXTERNAL",
                table_type.is_some(),
            ),
        ],
    )
}

/// The options of a `CREATE DATABASE`.
#[allow(clippy::too_many_lines)] // One list: every field of the statement.
pub(crate) fn database(stmt: &Statement) -> SfResult<()> {
    let Statement::CreateDatabase {
        db_name: _,
        if_not_exists: _,
        or_replace: _,
        transient: _,
        // Refused where the statement is compiled.
        clone: _,
        comment: _,
        data_retention_time_in_days,
        location,
        managed_location,
        max_data_extension_time_in_days,
        external_volume,
        catalog,
        replace_invalid_characters,
        default_ddl_collation,
        storage_serialization_policy,
        default_charset,
        default_collation,
        catalog_sync,
        catalog_sync_namespace_mode,
        catalog_sync_namespace_flatten_delimiter,
        with_tags,
        with_contacts,
    } = stmt
    else {
        return Ok(());
    };
    refuse(
        "CREATE DATABASE",
        &[
            // One day is what every database has here.
            (
                "DATA_RETENTION_TIME_IN_DAYS",
                data_retention_time_in_days.is_some_and(|days| days != 1),
            ),
            ("LOCATION", location.is_some() || managed_location.is_some()),
            (
                "MAX_DATA_EXTENSION_TIME_IN_DAYS",
                max_data_extension_time_in_days.is_some(),
            ),
            ("EXTERNAL_VOLUME", external_volume.is_some()),
            ("CATALOG", catalog.is_some()),
            (
                "REPLACE_INVALID_CHARACTERS",
                replace_invalid_characters.is_some(),
            ),
            ("DEFAULT_DDL_COLLATION", default_ddl_collation.is_some()),
            (
                "STORAGE_SERIALIZATION_POLICY",
                storage_serialization_policy.is_some(),
            ),
            (
                "a default character set or collation",
                default_charset.is_some() || default_collation.is_some(),
            ),
            (
                "CATALOG_SYNC",
                catalog_sync.is_some()
                    || catalog_sync_namespace_mode.is_some()
                    || catalog_sync_namespace_flatten_delimiter.is_some(),
            ),
            ("TAG", with_tags.is_some()),
            ("CONTACT", with_contacts.is_some()),
        ],
    )
}

/// The options of a `CREATE SCHEMA` that the parser reads. Those that it
/// doesn't are read before it (`schema_options.rs`).
pub(crate) fn schema(stmt: &Statement) -> SfResult<()> {
    let Statement::CreateSchema {
        schema_name: _,
        or_replace: _,
        if_not_exists: _,
        with,
        options,
        default_collate_spec,
        clone,
    } = stmt
    else {
        return Ok(());
    };
    refuse(
        "CREATE SCHEMA",
        &[
            ("WITH", with.is_some()),
            ("OPTIONS", options.is_some()),
            ("DEFAULT COLLATE", default_collate_spec.is_some()),
            // Read before the parser (`clone.rs`).
            ("CLONE", clone.is_some()),
        ],
    )
}
