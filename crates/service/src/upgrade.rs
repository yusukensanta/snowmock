//! What a data directory of an older version holds, brought to today's form
//! when the service opens it.

use snowmock_catalog::{MetadataStore, routine};
use snowmock_core::{SfResult, Timestamp};
use snowmock_sql::{redact_encryption, redact_stored, upgraded_routine};

/// The types of objects that are functions or procedures.
const ROUTINES: &[&str] = &[
    "DATA METRIC FUNCTION",
    "EXTERNAL FUNCTION",
    "FUNCTION",
    "PROCEDURE",
];

/// Functions and procedures that v0.14.13 and earlier stored (#945): their
/// signatures are spelled as today's, and what their text says is kept with
/// them. Of two that then are one, the one made last stays, or the one made
/// since then. A call of one stays
/// refused, since the names of its arguments were not kept.
pub(crate) fn routines(store: &dyn MetadataStore, now: Timestamp) -> SfResult<()> {
    let mut upgraded_here = Vec::new();
    for kind in ROUTINES {
        for listed in store.objects(kind, None, None)? {
            // Read again: one that was upgraded before it can have taken its
            // place. Every routine made since has its types.
            let Some(mut object) = store.object(&listed.key)? else {
                continue;
            };
            if object.properties.contains_key(routine::TYPES) {
                continue;
            }
            let definition = object.definition.as_deref().unwrap_or_default();
            let Some(upgraded) = upgraded_routine(&object.key.signature, definition) else {
                continue;
            };
            let old = object.key.clone();
            object.key.signature = upgraded.signature;
            if object.key != old
                && let Some(other) = store.object(&object.key)?
            {
                // One made since can be called, so it stays in any case.
                let made_since = other.properties.contains_key(routine::TYPES)
                    && !upgraded_here.contains(&other.key);
                if made_since || other.created_on >= object.created_on {
                    store.drop_object(&old, now)?;
                    continue;
                }
                store.drop_object(&object.key, now)?;
            }
            object.properties.extend(upgraded.properties);
            object.comment = object.comment.or(upgraded.comment);
            upgraded_here.push(object.key.clone());
            store.update_object(&old, object)?;
        }
    }
    Ok(())
}

/// Secrets of stages that v0.17.0 and earlier kept: `ENCRYPTION` of a stage, and
/// the clauses in the text of a task, a pipe or a procedure (ADR 0017).
pub(crate) fn secrets(store: &dyn MetadataStore) -> SfResult<()> {
    store.rewrite_object_texts(&mut |kind, properties, definition| {
        let mut changed = false;
        if kind == "STAGE"
            && let Some(value) = properties.get_mut("ENCRYPTION")
            && let Some(kept) = redact_encryption(value)
        {
            *value = kept;
            changed = true;
        }
        if let Some(text) = definition {
            let kept = redact_stored(text);
            if kept != *text {
                *text = kept;
                changed = true;
            }
        }
        changed
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use snowmock_catalog::{CreateMode, SqliteStore};
    use snowmock_core::VirtualClock;

    use super::*;
    use crate::Service;

    fn holds(file: &Path, text: &str) -> bool {
        let bytes = std::fs::read(file).unwrap();
        bytes.windows(text.len()).any(|w| w == text.as_bytes())
    }

    fn open(file: &Path) -> Service {
        let clock = Arc::new(VirtualClock::starting_at(Timestamp::from_micros(1)));
        Service::with_catalog(clock, Arc::new(SqliteStore::open(file).unwrap()))
    }

    #[test]
    fn a_data_directory_of_an_older_version_loses_the_keys_it_holds() {
        let file =
            std::env::temp_dir().join(format!("snowmock-keys-{}.sqlite3", std::process::id()));
        let _ = std::fs::remove_file(&file);
        // Built here, so that no text in the repository looks like a key.
        let secret = format!("dummy{:08x}", std::process::id());
        drop(open(&file));
        {
            let store = SqliteStore::open(&file).unwrap();
            let database = snowmock_catalog::Database {
                name: "D".into(),
                created_on: Timestamp::from_micros(1),
                owner: "SYSADMIN".into(),
                comment: None,
                transient: false,
                retention_days: None,
            };
            store.create_database(database, CreateMode::Fail).unwrap();
            let schema = snowmock_catalog::Schema {
                database: "D".into(),
                name: "PUBLIC".into(),
                created_on: Timestamp::from_micros(1),
                owner: "SYSADMIN".into(),
                comment: None,
                transient: false,
                retention_days: None,
            };
            store.create_schema(schema, CreateMode::Fail).unwrap();
            for (kind, name, dropped) in [
                ("STAGE", "KEPT", false),
                ("STAGE", "GONE", true),
                ("TASK", "T", false),
            ] {
                let mut object = snowmock_catalog::CatalogObject {
                    key: snowmock_catalog::ObjectKey {
                        kind: kind.into(),
                        database: Some("D".into()),
                        schema: Some("PUBLIC".into()),
                        name: name.into(),
                        signature: String::new(),
                    },
                    subtype: None,
                    created_on: Timestamp::from_micros(1),
                    owner: "SYSADMIN".into(),
                    comment: None,
                    properties: std::collections::BTreeMap::new(),
                    definition: None,
                };
                if kind == "STAGE" {
                    let value = format!("(MASTER_KEY='{secret}' TYPE='AWS_CSE')");
                    object.properties.insert("ENCRYPTION".into(), value);
                } else {
                    object.definition = Some(format!(
                        "create stage s url='s3://b/' credentials=(aws_key_id='{secret}')"
                    ));
                }
                let key = object.key.clone();
                store.create_object(object, CreateMode::Fail).unwrap();
                if dropped {
                    store.drop_object(&key, Timestamp::from_micros(2)).unwrap();
                }
            }
        }
        assert!(holds(&file, &secret));
        let service = open(&file);
        assert!(!holds(&file, &secret));
        drop(service);
        let store = SqliteStore::open(&file).unwrap();
        let stage = &store.objects("STAGE", None, None).unwrap()[0];
        assert_eq!(
            stage.properties["ENCRYPTION"],
            "(MASTER_KEY='********' TYPE='AWS_CSE')"
        );
        std::fs::remove_file(&file).unwrap();
    }
}
