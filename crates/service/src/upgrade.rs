//! What a data directory of an older version holds, brought to today's form
//! when the service opens it.

use snowmock_catalog::{MetadataStore, routine};
use snowmock_core::{SfResult, Timestamp};
use snowmock_sql::upgraded_routine;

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
