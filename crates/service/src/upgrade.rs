//! What a data directory of an older version holds, brought to today's form
//! when the service opens it.

use snowmock_catalog::{MetadataStore, routine, typed};
use snowmock_core::{SfError, SfResult, Timestamp};
use snowmock_sql::{
    is_foreign, redact, redact_encryption, redact_kept, redact_kept_list, redact_stored,
    redact_stored_alert, redact_stored_program, upgraded_routine,
};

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

/// Whether the text of a routine names another language than SQL as a string:
/// the one right behind `LANGUAGE`.
fn names_foreign(definition: &str) -> bool {
    let lower = definition.to_ascii_lowercase();
    lower.split_once("language").is_some_and(|(_, after)| {
        let name = after.trim_start().strip_prefix('\'');
        name.and_then(|name| name.split('\'').next())
            .is_some_and(is_foreign)
    })
}

/// Gives why the data directory's files can still hold what no object holds
/// any more.
///
/// Secrets that older versions kept: v0.18.0 and earlier those of stages (ADR
/// 0017), that is `ENCRYPTION` of a stage and the clauses in any text of any
/// object, and v0.19.0 and earlier the `API_KEY` of an API integration (#1174).
/// A procedure or a function
/// keeps its body in a property, a task or a pipe its statement in the
/// definition. v0.20.0 and earlier also kept there the passwords and keys of
/// the statements in such a text (#1180), and v0.22.0 and earlier the secrets that
/// stood in the list of a property or behind a clause without `=` (#1400).
pub(crate) fn secrets(store: &dyn MetadataStore) -> SfResult<Option<SfError>> {
    store.rewrite_object_texts(&mut |kind, properties, definition| {
        // The text of a view is one query, which holds no clause in another way.
        let masked = |text: &str| {
            if kind.ends_with("VIEW") {
                redact(text).into_owned()
            } else {
                redact_stored(text)
            }
        };
        let routine = ROUTINES.contains(&kind);
        let program = routine || ["ALERT", "PIPE", "TASK"].contains(&kind);
        // One of v0.14.13 and earlier: the names of its arguments were not kept.
        let old = routine && !properties.contains_key(routine::PARAMETERS);
        // A language written as a string was kept as none.
        let is_sql = match properties.get(routine::LANGUAGE).map(String::as_str) {
            Some("") => !definition.as_deref().is_some_and(names_foreign),
            language => !language.is_some_and(is_foreign),
        };
        // The body of a routine as it was, and as it is masked.
        let mut body = None;
        let mut changed = false;
        for (key, value) in properties.iter_mut() {
            let kept = if key == "API_KEY" {
                Some("********".to_string()).filter(|kept| kept != value)
            } else if key == "ENCRYPTION" {
                redact_encryption(value)
            } else if program && key == routine::BODY {
                let kept = redact_stored_program(value, true, is_sql, old);
                (kept != *value).then(|| {
                    body = Some((value.clone(), kept.clone()));
                    kept
                })
            } else if kind != "USER" && value.starts_with('(') && value.ends_with(')') {
                // And in the list of a property. A string that looks like one is
                // stored without its quotes: a user has names of any form.
                Some(redact_kept_list(kind, key, &masked(value))).filter(|kept| kept != value)
            } else {
                Some(masked(value)).filter(|kept| kept != value)
            };
            if let Some(kept) = kept {
                *value = kept;
                changed = true;
            }
        }
        if let Some(text) = definition {
            // A routine's definition holds its body as it is read, so a string
            // in quotes there has lost the doubling of its own, and the text
            // can't be read as SQL. So the body is replaced as a whole.
            let kept = match &body {
                Some((was, now)) if text.contains(was.as_str()) => {
                    masked(&text.replace(was.as_str(), now))
                }
                _ if routine && properties.contains_key(routine::BODY) => masked(text),
                // An alert's action can have lost them too, and so can a
                // routine whose text could not be read.
                _ if kind == "ALERT" => redact_stored_alert(text),
                _ if program => redact_stored_program(text, false, true, old),
                _ => masked(text),
            };
            // v0.22.0 and earlier: a secret in another clause than a leading one.
            let written = kind == "VIEW" || properties.contains_key(typed::AS_WRITTEN);
            let kept = redact_kept(kind, &kept, written);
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
    use crate::{Credentials, RequestedContext, Service};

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
                ("INTEGRATION", "I", false),
                ("INTEGRATION", "OLD", true),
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
                } else if kind == "INTEGRATION" {
                    object.properties.insert("API_KEY".into(), secret.clone());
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
        let integration = &store.objects("INTEGRATION", None, None).unwrap()[0];
        assert_eq!(integration.properties["API_KEY"], "********");
        std::fs::remove_file(&file).unwrap();
    }

    /// The texts are those that v0.22.0 stored (#1400).
    #[test]
    fn what_stood_behind_other_clauses_is_masked_on_open() {
        let file =
            std::env::temp_dir().join(format!("snowmock-clauses-{}.sqlite3", std::process::id()));
        let _ = std::fs::remove_file(&file);
        let secret = format!("dummy{:08x}", std::process::id().wrapping_add(4));
        drop(open(&file));
        let object = |kind: &str, definition: Option<String>, list: Option<String>| {
            snowmock_catalog::CatalogObject {
                key: snowmock_catalog::ObjectKey {
                    kind: kind.into(),
                    database: None,
                    schema: None,
                    name: "O".into(),
                    signature: String::new(),
                },
                subtype: None,
                created_on: Timestamp::from_micros(1),
                owner: "SYSADMIN".into(),
                comment: None,
                properties: list
                    .map(|list| ("REST_AUTHENTICATION".to_string(), list))
                    .into_iter()
                    .collect(),
                definition,
            }
        };
        {
            let store = SqliteStore::open(&file).unwrap();
            for made in [
                object(
                    "USER",
                    Some(format!(
                        "comment = 'it's' password = '{secret}'x' b = 'O'B'"
                    )),
                    None,
                ),
                object(
                    "INTEGRATION",
                    None,
                    Some(format!("(type = bearer bearer_token = '{secret}')")),
                ),
                object(
                    "VIEW",
                    Some("as select 1 where token = 'data'".into()),
                    None,
                ),
                object(
                    "NOTEBOOK",
                    None,
                    Some(format!("(a = (password = '{secret}'))")),
                ),
            ] {
                store.create_object(made, CreateMode::Fail).unwrap();
            }
            let headers = format!("('a'='it's', 'Authorization'='Bearer {secret}')");
            let mut webhook = object("SECRET", None, None);
            webhook.properties = [("WEBHOOK_HEADERS".to_string(), headers)].into();
            store.create_object(webhook, CreateMode::Fail).unwrap();
            let gone = object("INTEGRATION", Some(format!("foo token = '{secret}'")), None);
            store.create_object(gone, CreateMode::Replace).unwrap();
        }
        assert!(holds(&file, &secret));
        drop(open(&file));
        assert!(!holds(&file, &secret));
        let texts = || {
            let store = SqliteStore::open(&file).unwrap();
            ["USER", "INTEGRATION", "VIEW"].map(|kind| store.objects(kind, None, None).unwrap())
        };
        let [users, _, views] = texts();
        let text = |o: &snowmock_catalog::CatalogObject| o.definition.clone().unwrap();
        assert_eq!(
            text(&users[0]),
            "comment = 'it's' password = '********' b = 'O'B'"
        );
        assert_eq!(text(&views[0]), "as select 1 where token = 'data'");
        let once = texts();
        drop(open(&file));
        assert_eq!(texts(), once);
        std::fs::remove_file(&file).unwrap();
    }

    /// What this version stored is not masked again when it is opened.
    #[test]
    fn a_text_that_was_masked_as_it_was_stored_stays_over_a_restart() {
        let file =
            std::env::temp_dir().join(format!("snowmock-kept-{}.sqlite3", std::process::id()));
        let _ = std::fs::remove_file(&file);
        let texts = || {
            let store = SqliteStore::open(&file).unwrap();
            ["TASK", "PROCEDURE", "FUNCTION", "ALERT"]
                .map(|kind| store.objects(kind, None, None).unwrap())
        };
        {
            let service = open(&file);
            let user = Credentials {
                account: None,
                user: Some("tester".into()),
            };
            let token = service
                .login(&user, &RequestedContext::default())
                .unwrap()
                .session_token;
            for sql in [
                "create database d",
                "use schema d.public",
                "create task k as alter user u set password = 'x'",
                "create procedure p() returns string language sql as $$ begin \
                 if ('a'='a'and true) then return 'alter user u set password=''x'''; end if; \
                 return 'n'; end $$",
                "create procedure v(language string) returns string language sql as $$ begin \
                 let q := 'alter user u set password=''x'''; return q; end $$",
                "create procedure j() returns string language python \
                 runtime_version = '3.11' packages = ('snowflake-snowpark-python') handler = 'h' \
                 as $$\ndef h(s):\n    s.create(user, token=\"abc\")\n    password = pw\n$$",
                "create function f() returns string as $$ 'alter user u set password = ''x''' $$",
                "create alert a if (exists (select 1)) then insert into log values \
                 ('to fix: alter user b set password=' || current_user() || ' soon')",
                "create alert b if (exists (select 1)) then insert into log values \
                 ('hint: create user x password='), ('alter user u set password=''x''')",
                "create procedure l() returns string language 'javascript' as \
                 $$ q(\"alter user u set password = 'x'\"); $$",
            ] {
                service
                    .execute(&token, sql)
                    .unwrap_or_else(|e| panic!("{sql}: {:?}", e.error));
            }
        }
        let stored = texts();
        drop(open(&file));
        assert_eq!(texts(), stored);
        std::fs::remove_file(&file).unwrap();
    }

    /// v0.20.0 wrote the definition of a routine and of an alert with the body's
    /// quotes no longer doubled.
    #[test]
    fn a_definition_whose_quotes_were_lost_loses_the_secret() {
        let file =
            std::env::temp_dir().join(format!("snowmock-lost-{}.sqlite3", std::process::id()));
        let _ = std::fs::remove_file(&file);
        let secret = format!("dummy{:08x}", std::process::id().wrapping_add(2));
        let s = &secret;
        let quoted = format!("alter user u set password = ''{s}''");
        {
            let mut old = open(&file);
            old.keeps_secrets = true;
            let user = Credentials {
                account: None,
                user: Some("tester".into()),
            };
            let token = old
                .login(&user, &RequestedContext::default())
                .unwrap()
                .session_token;
            for sql in [
                "create database d".to_string(),
                "use schema d.public".to_string(),
                format!(
                    "create procedure a() returns string language sql as 'begin {quoted}; return ''ok''; end'"
                ),
                format!(
                    "create procedure b(x string) returns string language sql comment='c''d' execute as caller as 'begin {quoted}; return ''ok''; end'"
                ),
                format!(
                    "create procedure c() returns string language javascript as 'q(\"{quoted}\");'"
                ),
                format!(
                    "create function e() returns string language javascript as 'return \"{quoted}\";'"
                ),
                format!(
                    "create alert f comment='a''b' if (exists (select 1)) then execute immediate '{quoted}'"
                ),
            ] {
                old.execute(&token, &sql)
                    .unwrap_or_else(|e| panic!("{sql}: {:?}", e.error));
            }
        }
        assert!(holds(&file, &secret));
        drop(open(&file));
        assert!(!holds(&file, &secret));
        std::fs::remove_file(&file).unwrap();
    }

    /// A row whose properties can't be read still loses what its definition
    /// holds, and a directory that can't be rewritten is not served.
    #[test]
    fn what_can_not_be_read_or_rewritten() {
        let file =
            std::env::temp_dir().join(format!("snowmock-locked-{}.sqlite3", std::process::id()));
        let _ = std::fs::remove_file(&file);
        let secret = format!("dummy{:08x}", std::process::id().wrapping_add(3));
        {
            let mut old = open(&file);
            old.keeps_secrets = true;
            let user = Credentials {
                account: None,
                user: Some("tester".into()),
            };
            let token = old
                .login(&user, &RequestedContext::default())
                .unwrap()
                .session_token;
            for sql in [
                "create database d".to_string(),
                "use schema d.public".to_string(),
                format!("create task k as alter user u set password = '{secret}'"),
            ] {
                old.execute(&token, &sql).unwrap();
            }
        }
        let store = SqliteStore::open(&file).unwrap();
        store.refuse_object_changes(true).unwrap();
        let error = open(&file).check_data().unwrap_err();
        assert_eq!(error.code, "SNOWMOCK-0004");
        store.refuse_object_changes(false).unwrap();
        store.damage_object_properties().unwrap();
        drop(store);
        open(&file).check_data().unwrap();
        assert!(!holds(&file, &secret));
        std::fs::remove_file(&file).unwrap();
    }

    /// The directory is made by running statements as v0.18.0 stored them:
    /// compiled as written.
    #[test]
    fn what_statements_stored_as_written_is_masked_on_open() {
        let file =
            std::env::temp_dir().join(format!("snowmock-old-keys-{}.sqlite3", std::process::id()));
        let _ = std::fs::remove_file(&file);
        let secret = format!("dummy{:08x}", std::process::id().wrapping_add(1));
        let s = &secret;
        let creds = format!("credentials=(aws_key_id='{s}')");
        let encryption = format!("encryption=(type='AWS_CSE' master_key='{s}')");
        let stage = "create or replace stage y url='s3://made-up/'";
        {
            let mut old = open(&file);
            old.keeps_secrets = true;
            let user = Credentials {
                account: None,
                user: Some("tester".into()),
            };
            let token = old
                .login(&user, &RequestedContext::default())
                .unwrap()
                .session_token;
            for sql in [
                "create database d".to_string(),
                format!("create stage a url='s3://made-up/' {encryption}"),
                format!("create stage gone url='s3://made-up/' {encryption}"),
                "drop stage gone".to_string(),
                "create table t (a int)".to_string(),
                format!("create task k as copy into t from 's3://made-up/' {creds}"),
                format!("create pipe q as copy into t from 's3://made-up/' {creds}"),
                format!(
                    "create procedure p() returns string language sql as $$ begin {stage} \
                     {encryption}; return 'ok'; end $$"
                ),
                format!(
                    "create procedure j() returns string language javascript as $$ \
                     snowflake.execute({{sqlText: \"{stage} {creds}\"}}); $$"
                ),
                format!(
                    "create function f() returns string language javascript as $$ \
                     return \"{stage} {creds}\"; $$"
                ),
                format!("create task u as alter user u set password = '{s}'"),
                format!("create task dropped as alter user u set password = '{s}'"),
                "drop task dropped".to_string(),
                "create pipe r as copy into t from @a".to_string(),
                format!(
                    "create alert l if (exists (select 1)) then \
                     alter api integration i set api_key='{s}'"
                ),
                format!(
                    "create procedure a() returns string language sql as $$ begin \
                     alter user u set password = '{s}'; return 'ok'; end $$"
                ),
                format!(
                    "create procedure b() returns string language javascript as $$ \
                     q(\"alter user u set password = '{s}'\"); $$"
                ),
            ] {
                old.execute(&token, &sql)
                    .unwrap_or_else(|e| panic!("{sql}: {:?}", e.error));
            }
        }
        // A pipe of another statement than a `COPY` could be made up to v0.25.0.
        let store = SqliteStore::open(&file).unwrap();
        let pipes = store.objects("PIPE", None, None).unwrap();
        let mut pipe = (pipes.into_iter().find(|pipe| pipe.key.name == "R")).unwrap();
        pipe.definition = Some(format!("as create secret c secret_string='{s}'"));
        store.update_object(&pipe.key.clone(), pipe).unwrap();
        drop(store);
        assert!(holds(&file, &secret));
        let texts = || {
            let store = SqliteStore::open(&file).unwrap();
            ["TASK", "PIPE", "ALERT", "PROCEDURE", "FUNCTION"]
                .map(|kind| store.objects(kind, None, None).unwrap())
        };
        drop(open(&file));
        assert!(!holds(&file, &secret));
        // A second open finds nothing left to mask.
        let masked = texts();
        drop(open(&file));
        assert_eq!(texts(), masked);
        std::fs::remove_file(&file).unwrap();
    }
}
