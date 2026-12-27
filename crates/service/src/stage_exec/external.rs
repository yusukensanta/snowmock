//! What `CREATE STAGE` and `ALTER STAGE` check about an external stage. snowmock
//! keeps its definition only: it doesn't reach cloud storage (ADR 0017).

use std::collections::BTreeMap;

use snowmock_catalog::CatalogObject;
use snowmock_core::{SfError, SfResult};
use snowmock_sql::ObjectAlter;

use super::{not_found, object_name};
use crate::catalog_exec::CatalogExec;

/// Refuses a `URL` that Snowflake refuses (recorded 2026-12-27).
fn check_url(url: &str) -> SfResult<()> {
    let invalid = |code: &str, message: String| {
        Err(SfError::new(
            code,
            "42601",
            format!("SQL compilation error:\n{message}"),
        ))
    };
    let Some((scheme, rest)) = url.split_once("://") else {
        return if url.is_empty() {
            invalid("001011", "invalid URL prefix found in: ''".into())
        } else {
            invalid("001021", format!("invalid URL: {url}"))
        };
    };
    match scheme.to_ascii_lowercase().as_str() {
        // `s3china` and `gcs` are not recorded without an integration here.
        "s3" | "s3china" | "azure" | "gcs" => {}
        "s3gov" => {
            return Err(SfError::new(
                "098905",
                "0A000",
                "SQL compilation error: on non-Government deployments, using an S3GOV storage \
                 location is not allowed.",
            ));
        }
        _ => return invalid("001011", format!("invalid URL prefix found in: '{url}'")),
    }
    if rest.is_empty() || rest.starts_with('/') {
        return Err(SfError::new(
            "091006",
            "22000",
            "Bucket name '' in the stage location is not supported. Valid bucket names must \
             consist of lowercase letters, digits, hyphens '-', and periods '.'.",
        ));
    }
    Ok(())
}

impl CatalogExec<'_> {
    /// Checks the `URL` and the `STORAGE_INTEGRATION` a statement gives a stage.
    pub(crate) fn check_stage_location(
        &self,
        properties: &BTreeMap<String, String>,
    ) -> SfResult<()> {
        if let Some(url) = properties.get("URL") {
            check_url(url)?;
        }
        let Some(name) = properties.get("STORAGE_INTEGRATION") else {
            return Ok(());
        };
        let ty = Self::object_type(&["STORAGE", "INTEGRATION"])?;
        let key = self.object_key(ty, &object_name(name)?, String::new(), "CREATE")?;
        if self.store.object(&key)?.is_none() {
            return Err(not_found("Integration", &key.name));
        }
        Ok(())
    }
}

/// An internal stage has no location to change, and `UNSET` takes neither a URL
/// nor credentials (recorded).
pub(crate) fn check_stage_change(stage: &CatalogObject, action: &ObjectAlter) -> SfResult<()> {
    const OF_A_LOCATION: [&str; 4] = ["URL", "CREDENTIALS", "ENCRYPTION", "STORAGE_INTEGRATION"];
    match action {
        ObjectAlter::Set(properties)
            if !stage.properties.contains_key("URL")
                && OF_A_LOCATION[..3]
                    .iter()
                    .any(|k| properties.contains_key(*k)) =>
        {
            Err(SfError::new(
                "001062",
                "42601",
                "SQL compilation error:\nCannot set URL, credentials, or encryption key of an \
                 internal or temporary stage.",
            ))
        }
        ObjectAlter::Unset(keys)
            if keys
                .iter()
                .any(|k| OF_A_LOCATION[..2].contains(&k.as_str())) =>
        {
            Err(SfError::new(
                "000002",
                "0A000",
                "Unsupported feature 'UNSET'.",
            ))
        }
        _ => Ok(()),
    }
}
