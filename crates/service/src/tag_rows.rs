//! `SHOW TAGS`, with Snowflake's columns (recorded 2026-12-30, #1397). `SHOW TERSE TAGS`
//! has the same ones there. The values are read from the stored definition each time.

use snowmock_catalog::show::{ShowColumn, ShowResult};
use snowmock_catalog::{CatalogObject, typed};
use snowmock_core::{SfType, Value};
use snowmock_sql::tag_columns;

const fn text(name: &'static str) -> ShowColumn {
    ShowColumn {
        name,
        ty: SfType::TEXT,
    }
}

const COLUMNS: &[ShowColumn] = &[
    ShowColumn {
        name: "created_on",
        ty: SfType::TimestampLtz { scale: 3 },
    },
    text("name"),
    text("database_name"),
    text("schema_name"),
    text("owner"),
    text("comment"),
    text("allowed_values"),
    text("owner_role_type"),
    text("propagate"),
    text("on_conflict"),
    text("multi_value"),
];

fn row(tag: &CatalogObject) -> Vec<Value> {
    let definition = tag.definition.as_deref().unwrap_or_default();
    let read = tag_columns(definition);
    // An older version kept a string without its escapes and the doubling of its quotes,
    // and an `ALTER` that isn't applied leaves the text behind.
    let sure = tag.properties.contains_key(typed::AS_WRITTEN);
    let allowed = read.allowed.filter(|_| sure);
    let clause = |name: &str| {
        // No `ALTER` changes `MULTI_VALUE`.
        let known = sure || read.whole && name == "MULTI_VALUE";
        let behind = read
            .others
            .iter()
            .find(|clause| known && clause.key == name);
        let behind = behind.map(|clause| clause.value.as_str());
        tag.properties.get(name).map(String::as_str).or(behind)
    };
    let multi = clause("MULTI_VALUE").is_some_and(|v| v.eq_ignore_ascii_case("TRUE"));
    vec![
        Value::timestamp_ltz(tag.created_on),
        Value::text(tag.key.name.as_str()),
        Value::opt_text(tag.key.database.clone()),
        Value::opt_text(tag.key.schema.clone()),
        Value::text(tag.owner.as_str()),
        Value::text(tag.comment.as_deref().unwrap_or_default()),
        Value::opt_text(allowed.map(|values| serde_json::Value::from(values).to_string())),
        Value::text("ROLE"),
        Value::text(clause("PROPAGATE").unwrap_or("NONE").to_ascii_uppercase()),
        Value::opt_text(clause("ON_CONFLICT").map(str::to_string)),
        Value::text(if multi { "true" } else { "false" }),
    ]
}

pub(crate) fn show(tags: &[CatalogObject]) -> ShowResult {
    ShowResult {
        columns: COLUMNS,
        rows: tags.iter().map(row).collect(),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::Arc;

    use snowmock_catalog::{MemoryStore, MetadataStore, typed};
    use snowmock_core::Value;

    use crate::get_ddl_tests::{run, session, session_on};

    type Session = (crate::Service, String);

    /// The columns from `comment` on, but for `owner_role_type`, of each tag.
    fn shown(s: &Session) -> Vec<[Value; 6]> {
        let result = s.0.execute(&s.1, "show tags in schema d.s").unwrap();
        let names: Vec<&str> = result.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "created_on",
                "name",
                "database_name",
                "schema_name",
                "owner",
                "comment",
                "allowed_values",
                "owner_role_type",
                "propagate",
                "on_conflict",
                "multi_value"
            ]
        );
        let cells = |row: &Vec<Value>| [1, 5, 6, 8, 9, 10].map(|i| row[i].clone());
        result.rows.iter().map(cells).collect()
    }

    fn tag(name: &str, comment: &str, allowed: Option<&str>, multi: &str) -> [Value; 6] {
        [
            Value::text(name),
            Value::text(comment),
            Value::opt_text(allowed.map(str::to_string)),
            Value::text("NONE"),
            Value::Null,
            Value::text(multi),
        ]
    }

    /// Recorded 2026-12-30.
    #[test]
    fn the_columns_of_a_tag() {
        let s = session();
        for sql in [
            "create tag t1 multi_value = true comment = 'c'",
            "create tag t2 allowed_values 'b', 'a', 'b' multi_value = true",
            r#"create tag t3 allowed_values 'é', 'q"q', 's/s', 't\tt', 'c\rc', '\b', '\f', '\u0001', '<&>', '😀', '', ' x '"#,
            r"create tag t4 allowed_values 'It''s', 'x\\y', 'l1\nl2'",
            "create tag \"t 5\" comment = 'x'",
        ] {
            run(&s, sql);
        }
        assert_eq!(
            shown(&s),
            [
                tag("T1", "c", None, "true"),
                tag("T2", "", Some(r#"["b","a"]"#), "true"),
                tag(
                    "T3",
                    "",
                    Some(
                        r#"["é","q\"q","s/s","t\tt","c\rc","\b","\f","\u0001","<&>","😀",""," x "]"#
                    ),
                    "false"
                ),
                tag("T4", "", Some(r#"["It's","x\\y","l1\nl2"]"#), "false"),
                tag("t 5", "x", None, "false"),
            ]
        );
    }

    /// Recorded 2026-12-30.
    #[test]
    fn values_that_were_altered() {
        let s = session();
        run(&s, "create tag t allowed_values 'a'");
        let allowed = || shown(&s)[0][2].clone();
        run(&s, "alter tag t add allowed_values 'b'");
        assert_eq!(allowed(), Value::text(r#"["a","b"]"#));
        run(&s, "alter tag t drop allowed_values 'a', 'b'");
        assert_eq!(allowed(), Value::text("[]"));
        run(&s, "alter tag t unset allowed_values");
        assert_eq!(allowed(), Value::Null);
        // One that isn't applied leaves the values unknown, but not `MULTI_VALUE`.
        run(
            &s,
            "create or replace tag t allowed_values 'a' multi_value = true",
        );
        run(&s, "alter tag t set masking policy p");
        assert_eq!(shown(&s), [tag("T", "", None, "true")]);
        // The clauses behind the values stay.
        run(
            &s,
            "create or replace tag t allowed_values 'a' multi_value = true comment = 'it''s'",
        );
        assert_eq!(shown(&s), [tag("T", "it's", Some(r#"["a"]"#), "true")]);
        run(&s, "alter tag t add allowed_values 'b'");
        assert_eq!(shown(&s), [tag("T", "it's", Some(r#"["a","b"]"#), "true")]);
        run(&s, "alter tag t drop allowed_values 'a', 'b'");
        assert_eq!(shown(&s), [tag("T", "it's", Some("[]"), "true")]);
        run(&s, "alter tag t unset allowed_values");
        assert_eq!(shown(&s), [tag("T", "it's", None, "true")]);
    }

    /// How Snowflake shows these isn't recorded: the clause needs a privilege.
    #[test]
    fn a_tag_that_propagates_shows_its_clauses() {
        let s = session();
        run(
            &s,
            "create tag t allowed_values 'a', 'b' propagate = on_dependency on_conflict = allowed_values_sequence",
        );
        let [_, _, allowed, propagate, conflict, multi] = shown(&s).remove(0);
        assert_eq!(allowed, Value::text(r#"["a","b"]"#));
        assert_eq!(propagate, Value::text("ON_DEPENDENCY"));
        assert_eq!(conflict, Value::text("ALLOWED_VALUES_SEQUENCE"));
        assert_eq!(multi, Value::text("false"));
    }

    /// v0.22.0 and older kept strings in another form, and took an `ALTER` of the values
    /// without an effect.
    #[test]
    fn a_tag_of_an_older_version() {
        let store = Arc::new(MemoryStore::new());
        let s = session_on(store.clone());
        run(&s, "create tag t");
        for definition in [
            "allowed_values 'a', 'b'",
            "allowed_values 'it's', 'b'",
            r"allowed_values 'x\y'",
        ] {
            let mut old = store.objects("TAG", None, None).unwrap().remove(0);
            old.properties.remove(typed::AS_WRITTEN);
            old.definition = Some(definition.into());
            store
                .create_object(old, snowmock_catalog::CreateMode::Replace)
                .unwrap();
            assert_eq!(shown(&s)[0][2], Value::Null, "{definition}");
        }
    }
}
