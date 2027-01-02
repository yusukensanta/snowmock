//! The catalog: metadata for databases, schemas, tables and every other object type.
//!
//! Part of the cloud services layer. Objects live in a [`MetadataStore`]
//! ([`MemoryStore`] or [`SqliteStore`]); [`show`] turns them into `SHOW` and
//! `DESCRIBE` output with Snowflake's exact columns.
//!
//! Tables are metadata only until the storage layer lands in M2.

pub mod constraint;
pub mod grant;
pub mod history;
pub mod information_schema;
pub mod load;
pub mod memory;
pub mod model;
pub mod object;
pub mod object_types;
pub mod parameters;
pub mod partition;
pub mod retention;
pub mod routine;
pub mod sequence;
pub mod show;
pub mod sqlite;
pub mod store;
pub mod stream_log;
pub mod typed;

pub use grant::{CurrentGrants, Grant, Grantee, NewOwner, Revoke, Securable};
pub use history::{
    Author, Definition, Moment, NamedChange, SchemaPast, TableChange, TableEvent, TableHistory,
    TablePast, TransactionEnd, Writing,
};
pub use load::{History, LoadedFile, Partitions};
pub use memory::MemoryStore;
pub use model::{
    Changed, ColumnDef, CreateMode, Created, Database, Identity, Schema, Table, TableKind,
    TableSettings, already_exists, does_not_exist, not_to_restore,
};
pub use object::{CatalogObject, ObjectKey};
pub use object_types::{ObjectType, Scope, Verb};
pub use partition::{ColumnStats, PartitionMeta};
pub use sqlite::SqliteStore;
pub use store::{DroppedVersion, MetadataStore, TableVersion, TextChange};
pub use stream_log::{Added, StreamId, StreamOffset, StreamRead, StreamRows};

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod history_tests;

/// Conformance tests every [`MetadataStore`] must pass, run against each implementation.
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod conformance {
    use std::collections::BTreeMap;

    use snowmock_core::{SfType, Timestamp};

    use super::*;
    use crate::retention;

    fn db(name: &str) -> Database {
        Database {
            name: name.into(),
            created_on: Timestamp::from_micros(1),
            owner: "SYSADMIN".into(),
            comment: None,
            transient: false,
            retention_days: None,
        }
    }

    fn schema(db: &str, name: &str) -> Schema {
        Schema {
            database: db.into(),
            name: name.into(),
            created_on: Timestamp::from_micros(2),
            owner: "SYSADMIN".into(),
            comment: Some("raw data".into()),
            transient: true,
            retention_days: None,
        }
    }

    fn table(db: &str, sc: &str, name: &str) -> Table {
        Table {
            database: db.into(),
            schema: sc.into(),
            name: name.into(),
            kind: TableKind::Transient,
            created_on: Timestamp::from_micros(3),
            owner: "SYSADMIN".into(),
            comment: None,
            columns: vec![
                ColumnDef {
                    id: 1,
                    nullable: false,
                    primary_key: true,
                    identity: Some(crate::Identity {
                        start: 10,
                        increment: 5,
                        order: Some(true),
                        next: 20,
                    }),
                    ..ColumnDef::new("ID", SfType::INTEGER)
                },
                ColumnDef {
                    id: 2,
                    default: Some("'n/a'".into()),
                    comment: Some("free text".into()),
                    declared: Some("STRING(30)".into()),
                    ..ColumnDef::new("NOTE", SfType::Varchar { length: 30 })
                },
            ],
            constraints: vec![constraint::Constraint::new(
                "PK".into(),
                constraint::ConstraintKind::PrimaryKey,
                vec!["ID".into()],
                Timestamp::from_micros(3),
            )],
            changed: Some(Changed {
                altered_on: Timestamp::from_micros(5),
                ddl_on: Timestamp::from_micros(4),
                ddl_by: Some("ALICE".into()),
            }),
            settings: TableSettings {
                cluster_by: Some("LINEAR(ID)".into()),
                linear_written: true,
                cluster_columns: vec!["ID".into()],
                recluster_suspended: true,
                retention_days: Some(0),
                change_tracking: true,
                schema_evolution: true,
            },
        }
    }

    fn run_all(store: &dyn MetadataStore) {
        databases(store);
        schemas_and_tables(store);
        replace_and_cascade(store);
        update_table(store);
        follow_renamed(store);
        objects(store);
        object_cascade(store);
        partitions(store);
        streams(store);
        loads(store);
        grants(store);
        retention_times(store);
    }

    /// A database and a schema keep their retention time, also while they are
    /// dropped, and a table without one of its own has theirs.
    fn retention_times(store: &dyn MetadataStore) {
        store.create_database(db("RT"), CreateMode::Fail).unwrap();
        store
            .create_schema(schema("RT", "S"), CreateMode::Fail)
            .unwrap();
        assert!(store.set_retention("RT", None, Some(5)).unwrap());
        assert!(!store.set_retention("RT", Some("NONE"), Some(5)).unwrap());
        let days = || {
            let database = store.database("RT").unwrap().unwrap().retention_days;
            let schema = store.schema("RT", "S").unwrap().unwrap().retention_days;
            (database, schema)
        };
        assert_eq!(days(), (Some(5), None));
        let mut t = table("RT", "S", "T");
        t.settings.retention_days = None;
        store.create_table(t.clone(), CreateMode::Fail).unwrap();
        let of_t = || retention::of_table(store, &t).unwrap();
        // The schema of these tests is transient: one day at most.
        assert_eq!(of_t(), 1);
        assert!(store.set_retention("RT", Some("S"), Some(0)).unwrap());
        assert_eq!(of_t(), 0);
        store.drop_database("RT").unwrap();
        store.undrop_database("RT").unwrap();
        assert_eq!(days(), (Some(5), Some(0)));
        // With no days it is not kept.
        store
            .drop_table("RT", "S", "T", Timestamp::from_micros(2))
            .unwrap();
        assert_eq!(store.dropped_on("RT", "S", "T").unwrap(), None);
        assert!(store.set_retention("RT", Some("S"), None).unwrap());
        assert_eq!(days(), (Some(5), None));
    }

    fn databases(store: &dyn MetadataStore) {
        assert_eq!(
            store.create_database(db("B"), CreateMode::Fail).unwrap(),
            Created::New
        );
        assert_eq!(
            store.create_database(db("A"), CreateMode::Fail).unwrap(),
            Created::New
        );
        assert_eq!(
            store
                .create_database(db("A"), CreateMode::Fail)
                .unwrap_err()
                .code,
            "002002"
        );
        assert_eq!(
            store
                .create_database(db("A"), CreateMode::IfNotExists)
                .unwrap(),
            Created::AlreadyExisted
        );
        let names: Vec<String> = store
            .databases()
            .unwrap()
            .into_iter()
            .map(|d| d.name)
            .collect();
        assert_eq!(names, ["A", "B"]);
        assert_eq!(store.database("A").unwrap(), Some(db("A")));
        assert!(store.drop_database("B").unwrap());
        assert!(!store.drop_database("B").unwrap());
        assert_eq!(store.database("B").unwrap(), None);
    }

    fn schemas_and_tables(store: &dyn MetadataStore) {
        store.create_database(db("D"), CreateMode::Fail).unwrap();
        assert_eq!(
            store
                .create_schema(schema("MISSING", "S"), CreateMode::Fail)
                .unwrap_err()
                .code,
            "002003"
        );
        store
            .create_schema(schema("D", "S"), CreateMode::Fail)
            .unwrap();
        assert_eq!(store.schema("D", "S").unwrap(), Some(schema("D", "S")));
        assert_eq!(
            store
                .create_table(table("D", "NOPE", "T"), CreateMode::Fail)
                .unwrap_err()
                .code,
            "002003"
        );
        store
            .create_table(table("D", "S", "T2"), CreateMode::Fail)
            .unwrap();
        store
            .create_table(table("D", "S", "T1"), CreateMode::Fail)
            .unwrap();
        assert_eq!(
            store.table("D", "S", "T1").unwrap(),
            Some(table("D", "S", "T1"))
        );
        let names: Vec<String> = store
            .tables(Some("D"), None)
            .unwrap()
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert_eq!(names, ["T1", "T2"]);
        assert!(
            store
                .drop_table("D", "S", "T2", Timestamp::from_micros(1))
                .unwrap()
        );
        assert!(
            !store
                .drop_table("D", "S", "T2", Timestamp::from_micros(1))
                .unwrap()
        );
    }

    fn replace_and_cascade(store: &dyn MetadataStore) {
        store.create_database(db("R"), CreateMode::Fail).unwrap();
        store
            .create_schema(schema("R", "S"), CreateMode::Fail)
            .unwrap();
        store
            .create_table(table("R", "S", "T"), CreateMode::Fail)
            .unwrap();
        // OR REPLACE on the database drops everything inside it.
        assert_eq!(
            store.create_database(db("R"), CreateMode::Replace).unwrap(),
            Created::Replaced
        );
        assert_eq!(store.schema("R", "S").unwrap(), None);
        store
            .create_schema(schema("R", "S"), CreateMode::Fail)
            .unwrap();
        store
            .create_table(table("R", "S", "T"), CreateMode::Fail)
            .unwrap();
        // Dropping a schema drops its tables.
        assert!(store.drop_schema("R", "S").unwrap());
        assert_eq!(store.tables(Some("R"), None).unwrap(), vec![]);
    }

    fn follow_renamed(store: &dyn MetadataStore) {
        use crate::constraint::{Constraint, ConstraintKind, Renamed};
        let name = |table: &str| ["K", "S", table].map(String::from);
        store.create_database(db("K"), CreateMode::Fail).unwrap();
        store
            .create_schema(schema("K", "S"), CreateMode::Fail)
            .unwrap();
        let foreign = |fk: &str, parent: &str, key: &str| {
            let kind = ConstraintKind::ForeignKey {
                table: name(parent),
                key: key.into(),
                columns: vec!["ID".into()],
                made: 3,
            };
            let at = Timestamp::from_micros(4);
            Constraint::new(fk.into(), kind, vec!["ID".into()], at)
        };
        let mut child = table("K", "S", "CHILD");
        child.constraints = vec![
            foreign("A", "P", "PK"),
            foreign("B", "P", "U"),
            foreign("C", "OTHER", "PK"),
        ];
        store.create_table(child.clone(), CreateMode::Fail).unwrap();
        let found = || store.table("K", "S", "CHILD").unwrap().unwrap();
        assert_eq!(found(), child);
        let renamed = Renamed {
            old: name("P"),
            new: name("Q"),
            key: Some(("PK".into(), "NEW".into())),
            column: None,
            made: vec![3],
            remade: None,
        };
        // Keys of another table that has the name.
        let other = Renamed {
            made: vec![1, 4],
            ..renamed.clone()
        };
        store.follow_renamed(&other).unwrap();
        assert_eq!(found(), child);
        store.follow_renamed(&renamed).unwrap();
        child.constraints[0] = foreign("A", "Q", "NEW");
        child.constraints[1] = foreign("B", "Q", "U");
        assert_eq!(found(), child);
        store.drop_database("K").unwrap();
    }

    fn update_table(store: &dyn MetadataStore) {
        store.create_database(db("U"), CreateMode::Fail).unwrap();
        store
            .create_schema(schema("U", "S"), CreateMode::Fail)
            .unwrap();
        store
            .create_table(table("U", "S", "T"), CreateMode::Fail)
            .unwrap();
        store
            .create_table(table("U", "S", "OTHER"), CreateMode::Fail)
            .unwrap();

        store
            .create_table(table("U", "S", "TOUCHED"), CreateMode::Fail)
            .unwrap();
        let touched = ("U", "S", "TOUCHED");
        store
            .touch_table(touched, Timestamp::from_micros(9))
            .unwrap();
        let found = store.table("U", "S", "TOUCHED").unwrap().unwrap();
        let mut expected = table("U", "S", "TOUCHED");
        expected.changed.as_mut().unwrap().altered_on = Timestamp::from_micros(9);
        assert_eq!(found, expected);
        store
            .touch_table(("U", "S", "GONE"), Timestamp::from_micros(9))
            .unwrap();
        // An earlier time doesn't take the later one back.
        store
            .touch_table(touched, Timestamp::from_micros(7))
            .unwrap();
        store
            .update_table(touched, table("U", "S", "TOUCHED"))
            .unwrap();
        assert_eq!(
            store.table("U", "S", "TOUCHED").unwrap(),
            Some(expected.clone())
        );
        store.replace_defaults("'n/a'", "'none'").unwrap();
        expected.columns[1].default = Some("'none'".into());
        assert_eq!(store.table("U", "S", "TOUCHED").unwrap(), Some(expected));
        assert!(
            store
                .drop_table("U", "S", "TOUCHED", Timestamp::from_micros(1))
                .unwrap()
        );

        let mut t = table("U", "S", "T");
        t.columns.push(ColumnDef::new("EXTRA", SfType::Boolean));
        store.update_table(("U", "S", "T"), t.clone()).unwrap();
        assert_eq!(
            store.table("U", "S", "T").unwrap().unwrap().columns.len(),
            3
        );

        let mut renamed = t.clone();
        renamed.name = "OTHER".into();
        assert_eq!(
            store
                .update_table(("U", "S", "T"), renamed)
                .unwrap_err()
                .code,
            "002002"
        );
        let mut renamed = t;
        renamed.name = "T_NEW".into();
        store.update_table(("U", "S", "T"), renamed).unwrap();
        assert_eq!(store.table("U", "S", "T").unwrap(), None);
        assert!(store.table("U", "S", "T_NEW").unwrap().is_some());
        assert_eq!(
            store
                .update_table(("U", "S", "GONE"), table("U", "S", "GONE"))
                .unwrap_err()
                .code,
            "002003"
        );
    }

    fn object(
        kind: &str,
        db: Option<&str>,
        sc: Option<&str>,
        name: &str,
        at: i64,
    ) -> CatalogObject {
        CatalogObject {
            key: ObjectKey {
                kind: kind.into(),
                database: db.map(Into::into),
                schema: sc.map(Into::into),
                name: name.into(),
                signature: String::new(),
            },
            subtype: None,
            created_on: Timestamp::from_micros(at),
            owner: "SYSADMIN".into(),
            comment: None,
            properties: [("WAREHOUSE_SIZE".to_string(), "XSMALL".to_string())].into(),
            definition: None,
        }
    }

    fn part(path: &str, rows: u64) -> PartitionMeta {
        PartitionMeta {
            path: path.into(),
            row_count: rows,
            bytes: 100,
            created_on: Timestamp::from_micros(1),
            columns: vec![ColumnStats {
                id: 1,
                name: "ID".into(),
                min: Some("1".into()),
                max: Some("9".into()),
                null_count: 0,
            }],
        }
    }

    fn partitions(store: &dyn MetadataStore) {
        store.create_database(db("PDB"), CreateMode::Fail).unwrap();
        store
            .create_schema(schema("PDB", "S"), CreateMode::Fail)
            .unwrap();
        store
            .create_table(table("PDB", "S", "T"), CreateMode::Fail)
            .unwrap();
        let key = ("PDB", "S", "T");
        assert_eq!(store.partitions(key).unwrap(), Vec::new());
        store
            .add_partitions(key, vec![part("a", 2), part("b", 3)], Added::none())
            .unwrap();
        store
            .add_partitions(key, vec![part("c", 1)], Added::none())
            .unwrap();
        let paths: Vec<String> = store
            .partitions(key)
            .unwrap()
            .into_iter()
            .map(|p| p.path)
            .collect();
        assert_eq!(
            paths,
            ["a", "b", "c"],
            "insertion order is the table version"
        );
        assert_eq!(
            store.partitions(key).unwrap()[0],
            part("a", 2),
            "stats round-trip"
        );
        assert_eq!(
            store
                .add_partitions(("PDB", "S", "NOPE"), vec![part("x", 1)], Added::none())
                .unwrap_err()
                .code,
            "002003"
        );

        // A new version replaces the list, when the one it was made from is
        // still current.
        let stale = ["a".to_string(), "b".to_string()];
        assert!(
            !store
                .replace_partitions(key, Some(&stale), vec![part("z", 1)], Added::none())
                .unwrap()
        );
        assert_eq!(store.partitions(key).unwrap().len(), 3);
        let current = ["a".to_string(), "b".to_string(), "c".to_string()];
        assert!(
            store
                .replace_partitions(
                    key,
                    Some(&current),
                    vec![part("e", 4), part("f", 1)],
                    Added::none()
                )
                .unwrap()
        );
        assert_eq!(store.partitions(key).unwrap(), [part("e", 4), part("f", 1)]);
        assert!(
            store
                .replace_partitions(
                    key,
                    None,
                    vec![part("a", 2), part("b", 3), part("c", 1)],
                    Added::none()
                )
                .unwrap()
        );
        assert_eq!(
            store
                .replace_partitions(("PDB", "S", "NOPE"), None, Vec::new(), Added::none())
                .unwrap_err()
                .code,
            "002003"
        );

        // Rename carries partitions; drop and replace remove them.
        let mut renamed = store.table("PDB", "S", "T").unwrap().unwrap();
        renamed.name = "T2".into();
        store.update_table(key, renamed).unwrap();
        assert_eq!(store.partitions(key).unwrap(), Vec::new());
        assert_eq!(store.partitions(("PDB", "S", "T2")).unwrap().len(), 3);
        store
            .create_table(table("PDB", "S", "T2"), CreateMode::Replace)
            .unwrap();
        assert_eq!(store.partitions(("PDB", "S", "T2")).unwrap(), Vec::new());
        store
            .add_partitions(("PDB", "S", "T2"), vec![part("d", 1)], Added::none())
            .unwrap();
        store.drop_schema("PDB", "S").unwrap();
        store
            .create_schema(schema("PDB", "S"), CreateMode::Fail)
            .unwrap();
        store
            .create_table(table("PDB", "S", "T2"), CreateMode::Fail)
            .unwrap();
        assert_eq!(
            store.partitions(("PDB", "S", "T2")).unwrap(),
            Vec::new(),
            "gone with the schema"
        );
    }

    fn stream(schema: &str, name: &str) -> ObjectKey {
        ObjectKey {
            kind: "STREAM".into(),
            database: Some("STDB".into()),
            schema: Some(schema.into()),
            name: name.into(),
            signature: String::new(),
        }
    }

    /// Makes a stream on a table of `STDB`.
    fn make_stream(store: &dyn MetadataStore, key: &ObjectKey, table: (&str, &str, &str)) {
        make_stream_at(store, key, table, 9);
    }

    fn make_stream_at(
        store: &dyn MetadataStore,
        key: &ObjectKey,
        table: (&str, &str, &str),
        at: i64,
    ) {
        let made = CatalogObject {
            key: key.clone(),
            subtype: None,
            created_on: Timestamp::from_micros(at),
            owner: "SYSADMIN".into(),
            comment: None,
            properties: BTreeMap::new(),
            definition: Some("on table t append_only = true".into()),
        };
        store.create_object(made, CreateMode::Replace).unwrap();
        store
            .start_stream(key, table, Timestamp::from_micros(9))
            .unwrap();
    }

    /// The paths that a stream has to give, or why it can't.
    fn given(store: &dyn MetadataStore, key: &ObjectKey) -> String {
        match store.stream_rows(key, None, None).unwrap() {
            StreamRows::Since { parts, .. } => {
                let paths: Vec<String> = parts.into_iter().map(|p| p.path).collect();
                paths.join(" ")
            }
            other => format!("{other:?}"),
        }
    }

    const LOGGED: (&str, &str, &str) = ("STDB", "S", "T");
    const RENAMED: (&str, &str, &str) = ("STDB", "S", "T2");

    /// Adds a partition for each path, with new rows only.
    fn add(
        store: &dyn MetadataStore,
        table: (&str, &str, &str),
        paths: &[&str],
        mark: Option<u32>,
    ) {
        let parts: Vec<_> = paths.iter().map(|p| part(p, 1)).collect();
        let added = Added::all(&parts);
        let added = match mark {
            Some(mark) => added.in_transaction(mark),
            None => added,
        };
        store.add_partitions(table, parts, added).unwrap();
    }

    /// The log of the rows that were added (ADR 0020).
    fn streams(store: &dyn MetadataStore) {
        streams_get_what_is_added(store);
        streams_follow_their_table(store);
        streams_let_entries_go(store);
        streams_are_consumed(store);
        streams_are_consumed_in_a_transaction(store);
        streams_that_are_gone_or_replaced(store);
    }

    fn streams_get_what_is_added(store: &dyn MetadataStore) {
        store.create_database(db("STDB"), CreateMode::Fail).unwrap();
        for name in ["S", "X"] {
            store
                .create_schema(schema("STDB", name), CreateMode::Fail)
                .unwrap();
        }
        let mut kept = table("STDB", "S", "T");
        kept.settings.retention_days = Some(1);
        store.create_table(kept, CreateMode::Fail).unwrap();
        let (a, b) = (stream("X", "A"), stream("X", "B"));

        // Nothing is logged without a stream.
        add(store, LOGGED, &["old"], None);
        assert_eq!(store.logged_partitions(LOGGED).unwrap(), []);
        make_stream(store, &a, LOGGED);
        assert_eq!(given(store, &a), "");
        add(store, LOGGED, &["l1", "l2"], None);
        make_stream(store, &b, LOGGED);
        add(store, LOGGED, &["l3"], None);
        assert_eq!(given(store, &a), "l1 l2 l3");
        assert_eq!(given(store, &b), "l3");
        assert_eq!(given(store, &stream("X", "NONE")), "NoOffset");

        // A rewrite adds only what it says, and what it removes stays.
        let new = vec![part("again", 3), part("l4", 1)];
        let added = Added::all(&new[1..]);
        assert!(store.replace_partitions(LOGGED, None, new, added).unwrap());
        assert_eq!(given(store, &b), "l3 l4");
        let parts = vec![part("l5", 1)];
        let (expected, added) = (Some(&["other".to_string()][..]), Added::all(&parts));
        let stale = Partitions::Replace {
            expected,
            parts,
            added,
        };
        let none = || History::Add(Vec::new());
        assert!(!store.write_table(LOGGED, stale, none()).unwrap());
        assert_eq!(given(store, &b), "l3 l4");
        let empty = Partitions::Replace {
            expected: None,
            parts: Vec::new(),
            added: Added::none(),
        };
        assert!(store.write_table(LOGGED, empty, none()).unwrap());
        assert_eq!(given(store, &b), "l3 l4");

        // Two transactions: nobody sees an entry before its own ends, and then
        // it is behind those that came meanwhile.
        add(store, LOGGED, &["t1", "t2"], Some(1));
        add(store, LOGGED, &["u1"], Some(2));
        add(store, LOGGED, &["l6"], None);
        assert_eq!(given(store, &b), "l3 l4 l6");
        assert_eq!(store.logged_partitions(LOGGED).unwrap().len(), 8);
        make_stream(store, &stream("X", "LATE"), LOGGED);
        store.settle_added(1, &["t2".to_string()]).unwrap();
        assert_eq!(given(store, &b), "l3 l4 l6 t1");
        assert_eq!(given(store, &stream("X", "LATE")), "t1");
        store.settle_added(2, &["u1".to_string()]).unwrap();
        store.settle_added(3, &[]).unwrap();
        assert_eq!(given(store, &b), "l3 l4 l6 t1");
        store
            .drop_object(&stream("X", "LATE"), Timestamp::from_micros(9))
            .unwrap();
    }

    fn streams_follow_their_table(store: &dyn MetadataStore) {
        let b = stream("X", "B");
        // The offset stays through an ALTER, also with another name.
        let mut altered = store.object(&b).unwrap().unwrap();
        altered.comment = Some("changed".into());
        altered.key = stream("X", "B2");
        store.update_object(&b, altered).unwrap();
        let b = stream("X", "B2");
        assert_eq!(given(store, &b), "l3 l4 l6 t1");

        // The table keeps its log under another name.
        let mut renamed = store.table("STDB", "S", "T").unwrap().unwrap();
        renamed.name = "T2".into();
        store.update_table(LOGGED, renamed).unwrap();
        store
            .create_table(table("STDB", "S", "T"), CreateMode::Fail)
            .unwrap();
        add(store, LOGGED, &["another table's"], None);
        add(store, RENAMED, &["l7"], None);
        assert_eq!(given(store, &b), "l3 l4 l6 t1 l7");

        // Dropped and back, also as the second of two of its name.
        let at = Timestamp::from_micros(10);
        assert!(store.drop_table("STDB", "S", "T2", at).unwrap());
        assert_eq!(given(store, &b), "Gone");
        let mut kept = table("STDB", "S", "T2");
        kept.settings.retention_days = Some(1);
        store.create_table(kept, CreateMode::Fail).unwrap();
        add(store, RENAMED, &["of the new one"], None);
        assert_eq!(given(store, &b), "Gone");
        assert!(store.drop_table("STDB", "S", "T2", at).unwrap());
        store.undrop_table("STDB", "S", "T2").unwrap();
        assert_eq!(given(store, &b), "Gone");
        store.drop_table("STDB", "S", "T2", at).unwrap();
        // The older one is under the newer: only the last dropped comes back.
        store.undrop_table("STDB", "S", "T2").unwrap();
        assert_eq!(given(store, &b), "Gone");
        let mut away = store.table("STDB", "S", "T2").unwrap().unwrap();
        away.name = "AWAY".into();
        store.update_table(RENAMED, away).unwrap();
        store.undrop_table("STDB", "S", "T2").unwrap();
        assert_eq!(given(store, &b), "l3 l4 l6 t1 l7");
        add(store, RENAMED, &["l8"], None);
        assert_eq!(given(store, &b), "l3 l4 l6 t1 l7 l8");

        // With its schema, and with its database, and the stream with those.
        store.drop_schema("STDB", "S").unwrap();
        assert_eq!(given(store, &b), "Gone");
        store.undrop_schema("STDB", "S").unwrap();
        store.drop_schema("STDB", "X").unwrap();
        assert_eq!(given(store, &b), "NoOffset");
        add(store, RENAMED, &["l9"], None);
        store.undrop_schema("STDB", "X").unwrap();
        store.drop_database("STDB").unwrap();
        store.undrop_database("STDB").unwrap();
        assert_eq!(given(store, &b), "l3 l4 l6 t1 l7 l8 l9");
        assert_eq!(
            given(store, &stream("X", "A")),
            "l1 l2 l3 l4 l6 t1 l7 l8 l9"
        );
    }

    const CONSUMED: (&str, &str, &str) = ("STDB", "C", "T");

    /// What a statement reads of the stream, to the end of the log.
    fn read(store: &dyn MetadataStore, key: &ObjectKey, mark: Option<u32>) -> (StreamRead, String) {
        let made = store.object(key).unwrap().unwrap().created_on;
        let StreamRows::Since {
            parts, from, to, ..
        } = store.stream_rows(key, None, mark).unwrap()
        else {
            panic!("{} can't be read", key.name)
        };
        let paths: Vec<String> = parts.into_iter().map(|p| p.path).collect();
        let stream = StreamId {
            key: key.clone(),
            made,
        };
        (StreamRead { stream, from, to }, paths.join(" "))
    }

    fn logged(store: &dyn MetadataStore) -> usize {
        store.logged_partitions(CONSUMED).unwrap().len()
    }

    fn streams_are_consumed(store: &dyn MetadataStore) {
        let now = Timestamp::from_micros(10);
        let create = schema("STDB", "C");
        store.create_schema(create, CreateMode::Fail).unwrap();
        let create = table("STDB", "C", "T");
        store.create_table(create, CreateMode::Fail).unwrap();
        let (a, b) = (stream("C", "A"), stream("C", "B"));
        make_stream_at(store, &a, CONSUMED, 101);
        make_stream_at(store, &b, CONSUMED, 102);
        add(store, CONSUMED, &["c1", "c2"], None);
        let (first, paths) = read(store, &a, None);
        assert_eq!(paths, "c1 c2");

        // What comes after the read is not consumed, and the other stream has all.
        add(store, CONSUMED, &["c3"], None);
        assert!(store.consume_stream(&first, now, None).unwrap());
        assert_eq!(given(store, &a), "c3");
        assert_eq!(given(store, &b), "c1 c2 c3");
        assert_eq!(logged(store), 3);

        // Somebody else was first: nothing moves.
        assert!(!store.consume_stream(&first, now, None).unwrap());
        assert_eq!(given(store, &a), "c3");

        // Once both have consumed them, the entries go.
        let (all, _) = read(store, &b, None);
        assert!(store.consume_stream(&all, now, None).unwrap());
        assert_eq!(
            (given(store, &a), given(store, &b)),
            ("c3".into(), String::new())
        );
        assert_eq!(logged(store), 1);

        // Nothing to read is consumed too, and changes nothing.
        let (none, _) = read(store, &b, None);
        assert!(store.consume_stream(&none, now, None).unwrap());
        assert_eq!(given(store, &a), "c3");

        // One that was renamed since is the same stream, and one that was
        // replaced or dropped has nothing to move.
        let mut other = stream("C", "OTHER");
        let made = store.object(&a).unwrap().unwrap();
        let (left, _) = read(store, &a, None);
        let mut gone = left.clone();
        gone.stream.made = Timestamp::from_micros(8);
        assert!(store.consume_stream(&gone, now, None).unwrap());
        assert_eq!(given(store, &a), "c3");
        std::mem::swap(&mut gone.stream.key, &mut other);
        assert!(store.consume_stream(&gone, now, None).unwrap());
        store.drop_object(&b, now).unwrap();
        let renamed = CatalogObject {
            key: stream("C", "A2"),
            created_on: Timestamp::from_micros(7),
            ..made
        };
        let mut left = left;
        left.stream.made = renamed.created_on;
        store.update_object(&a, renamed).unwrap();
        assert!(store.consume_stream(&left, now, None).unwrap());
        assert_eq!(given(store, &stream("C", "A2")), "");
        assert_eq!(logged(store), 0);
        store.drop_object(&stream("C", "A2"), now).unwrap();
    }

    fn streams_are_consumed_in_a_transaction(store: &dyn MetadataStore) {
        let now = Timestamp::from_micros(10);
        let a = stream("C", "A");
        make_stream_at(store, &a, CONSUMED, 103);
        add(store, CONSUMED, &["d1"], None);
        let (first, _) = read(store, &a, None);

        // The stream gives the same as before, to the transaction and to the
        // others, which can't consume it.
        assert!(store.consume_stream(&first, now, Some(7)).unwrap());
        assert_eq!(read(store, &a, Some(7)), (first.clone(), "d1".into()));
        let (other, paths) = read(store, &a, Some(8));
        assert_eq!(paths, "d1");
        assert!(!store.consume_stream(&other, now, Some(8)).unwrap());
        assert_eq!(logged(store), 1);
        add(store, CONSUMED, &["d2"], None);
        assert_eq!(read(store, &a, Some(7)).1, "d1");
        // It moves the offset once.
        assert!(store.consume_stream(&first, now, Some(7)).unwrap());
        assert_eq!(given(store, &a), "d1 d2");

        // Back, and what came meanwhile stays.
        assert_eq!(store.settle_streams(8, &[]).unwrap(), []);
        let own = [first.stream.clone()];
        assert_eq!(store.settle_streams(7, &own).unwrap(), []);
        assert_eq!(given(store, &a), "d1 d2");

        // Kept: the entries go.
        let (all, _) = read(store, &a, None);
        assert!(store.consume_stream(&all, now, Some(7)).unwrap());
        assert_eq!(store.settle_streams(7, &[]).unwrap(), []);
        assert_eq!((given(store, &a), logged(store)), (String::new(), 0));

        // It goes back under another name too.
        add(store, CONSUMED, &["d3"], None);
        let (read_3, _) = read(store, &a, None);
        assert!(store.consume_stream(&read_3, now, Some(7)).unwrap());
        let mut renamed = store.object(&a).unwrap().unwrap();
        renamed.key = stream("C", "A3");
        store.update_object(&a, renamed).unwrap();
        let a = stream("C", "A3");
        assert_eq!(read(store, &a, Some(7)).1, "d3");
        assert_eq!(store.settle_streams(7, &own).unwrap(), []);
        assert_eq!(given(store, &a), "d3");
        let (read_3, _) = read(store, &a, None);
        assert!(store.consume_stream(&read_3, now, None).unwrap());

        // One that gave nothing is the transaction's too: another one can't
        // consume what comes later, and nothing has to go back.
        let (none, _) = read(store, &a, Some(7));
        assert!(store.consume_stream(&none, now, Some(7)).unwrap());
        add(store, CONSUMED, &["d4"], None);
        let (read_4, paths) = read(store, &a, None);
        assert_eq!(paths, "d4");
        for other in [None, Some(8)] {
            assert!(!store.consume_stream(&read_4, now, other).unwrap());
        }
        assert_eq!(store.settle_streams(7, &[none.stream]).unwrap(), []);
        assert!(store.consume_stream(&read_4, now, None).unwrap());
        assert_eq!((given(store, &a), logged(store)), (String::new(), 0));

        // A stream that is gone by then has nothing to go back to, and the
        // entries go with it.
        add(store, CONSUMED, &["d5"], None);
        let (read_5, _) = read(store, &a, None);
        assert!(store.consume_stream(&read_5, now, Some(7)).unwrap());
        make_stream_at(store, &stream("C", "Z"), CONSUMED, 104);
        store.drop_object(&a, now).unwrap();
        assert_eq!(store.settle_streams(7, &[read_5.stream]).unwrap(), []);
        assert_eq!(logged(store), 0);
        store.drop_object(&stream("C", "Z"), now).unwrap();
    }

    fn streams_that_are_gone_or_replaced(store: &dyn MetadataStore) {
        let now = Timestamp::from_micros(10);
        let create = |name: &str| {
            let create = schema("STDB", name);
            store.create_schema(create, CreateMode::Fail).unwrap();
        };
        create("O");
        let a = stream("O", "A");
        make_stream_at(store, &a, CONSUMED, 105);
        add(store, CONSUMED, &["e1"], None);

        // With its schema away the stream is still there, and its offset moves.
        let (first, _) = read(store, &a, None);
        let own = [first.stream.clone()];
        assert!(store.consume_stream(&first, now, Some(7)).unwrap());
        store.drop_schema("STDB", "O").unwrap();
        assert_eq!(store.settle_streams(7, &own).unwrap(), []);
        store.undrop_schema("STDB", "O").unwrap();
        assert_eq!(given(store, &a), "e1");
        store.drop_schema("STDB", "O").unwrap();
        assert!(store.consume_stream(&first, now, None).unwrap());
        store.undrop_schema("STDB", "O").unwrap();
        assert_eq!(given(store, &a), "");

        // Known by two names, and named twice: it goes back once.
        add(store, CONSUMED, &["e2"], None);
        let (second, _) = read(store, &a, None);
        assert!(store.consume_stream(&second, now, Some(7)).unwrap());
        let mut renamed = store.object(&a).unwrap().unwrap();
        renamed.key = stream("O", "A2");
        store.update_object(&a, renamed).unwrap();
        let (again, paths) = read(store, &stream("O", "A2"), Some(7));
        assert_eq!(paths, "e2");
        assert!(store.consume_stream(&again, now, Some(7)).unwrap());
        let back = [again.stream.clone(), second.stream, again.stream.clone()];
        assert_eq!(store.settle_streams(7, &back).unwrap(), []);
        assert_eq!(given(store, &stream("O", "A2")), "e2");
        let (again, _) = read(store, &stream("O", "A2"), None);
        assert!(store.consume_stream(&again, now, Some(7)).unwrap());
        assert_eq!(store.settle_streams(7, &back[..1]).unwrap(), []);
        assert_eq!(given(store, &stream("O", "A2")), "e2");

        // Another one that was made at the same moment isn't taken for it, nor
        // one that has replaced it.
        let (y, z) = (stream("O", "Y"), stream("O", "Z"));
        make_stream_at(store, &y, CONSUMED, 106);
        add(store, CONSUMED, &["e3"], None);
        make_stream_at(store, &z, CONSUMED, 106);
        add(store, CONSUMED, &["e4"], None);
        let (of_y, _) = read(store, &y, None);
        assert!(store.consume_stream(&of_y, now, Some(7)).unwrap());
        store.drop_object(&y, now).unwrap();
        assert_eq!(read(store, &z, Some(7)).1, "e4");
        make_stream_at(store, &y, CONSUMED, 106);
        assert_eq!(store.settle_streams(7, &[of_y.stream]).unwrap(), []);
        assert_eq!(
            (given(store, &y), given(store, &z)),
            (String::new(), "e4".into())
        );
        store.drop_schema("STDB", "O").unwrap();
    }

    fn streams_let_entries_go(store: &dyn MetadataStore) {
        let (a, b) = (stream("X", "A"), stream("X", "B2"));
        let at = Timestamp::from_micros(10);
        // An entry goes with the last stream that needs it.
        let count = || store.logged_partitions(RENAMED).unwrap().len();
        assert_eq!(count(), 9);
        store.drop_object(&a, at).unwrap();
        assert_eq!(given(store, &a), "NoOffset");
        assert_eq!(count(), 7);
        make_stream(store, &b, RENAMED);
        assert_eq!(given(store, &b), "");
        assert_eq!(count(), 0);
        add(store, RENAMED, &["l10"], None);
        // A transaction logs each table, and what no stream needs goes.
        add(store, LOGGED, &["w1"], Some(4));
        assert_eq!(store.logged_partitions(LOGGED).unwrap().len(), 1);
        store.settle_added(4, &[]).unwrap();
        assert_eq!(store.logged_partitions(LOGGED).unwrap(), []);
        assert_eq!(given(store, &b), "l10");

        // Replaced: another table.
        let mut other = table("STDB", "S", "T2");
        other.settings.retention_days = Some(0);
        store.create_table(other, CreateMode::Replace).unwrap();
        assert_eq!(given(store, &b), "Gone");
        store.drop_object(&b, at).unwrap();
        assert_eq!(given(store, &b), "NoOffset");
    }

    fn loaded(file: &str, md5: &str) -> crate::LoadedFile {
        crate::LoadedFile {
            file: file.into(),
            md5: md5.into(),
            rows: 2,
            loaded_on: Timestamp::from_micros(7),
        }
    }

    fn loads(store: &dyn MetadataStore) {
        store.create_database(db("LDB"), CreateMode::Fail).unwrap();
        store
            .create_schema(schema("LDB", "S"), CreateMode::Fail)
            .unwrap();
        store
            .create_table(table("LDB", "S", "T"), CreateMode::Fail)
            .unwrap();
        let key = ("LDB", "S", "T");
        assert_eq!(store.loads(key).unwrap(), Vec::new());
        store
            .record_loads(key, vec![loaded("s/a.csv", "m1"), loaded("s/b.csv", "m2")])
            .unwrap();
        // The same file with other content is another load.
        store
            .record_loads(key, vec![loaded("s/a.csv", "m3")])
            .unwrap();
        assert_eq!(
            store.loads(key).unwrap(),
            [
                loaded("s/a.csv", "m1"),
                loaded("s/b.csv", "m2"),
                loaded("s/a.csv", "m3")
            ]
        );
        assert_eq!(
            store
                .record_loads(("LDB", "S", "NOPE"), vec![loaded("x", "m")])
                .unwrap_err()
                .code,
            "002003"
        );

        // Clearing empties one table's history and no other's.
        store
            .create_table(table("LDB", "S", "OTHER"), CreateMode::Fail)
            .unwrap();
        store
            .record_loads(("LDB", "S", "OTHER"), vec![loaded("s/a.csv", "m1")])
            .unwrap();
        store.clear_loads(("LDB", "S", "OTHER")).unwrap();
        store.clear_loads(("LDB", "S", "OTHER")).unwrap();
        assert_eq!(store.loads(("LDB", "S", "OTHER")).unwrap(), Vec::new());
        assert_eq!(store.loads(key).unwrap().len(), 3);
        assert_eq!(
            store.clear_loads(("LDB", "S", "NOPE")).unwrap_err().code,
            "002003"
        );

        // Rename carries the history; replace and drop remove it.
        let mut renamed = store.table("LDB", "S", "T").unwrap().unwrap();
        renamed.name = "T2".into();
        store.update_table(key, renamed).unwrap();
        assert_eq!(store.loads(key).unwrap(), Vec::new());
        assert_eq!(store.loads(("LDB", "S", "T2")).unwrap().len(), 3);
        store
            .create_table(table("LDB", "S", "T2"), CreateMode::Replace)
            .unwrap();
        assert_eq!(store.loads(("LDB", "S", "T2")).unwrap(), Vec::new());
        store
            .record_loads(("LDB", "S", "T2"), vec![loaded("s/c.csv", "m")])
            .unwrap();
        store
            .drop_table("LDB", "S", "T2", Timestamp::from_micros(1))
            .unwrap();
        store
            .create_table(table("LDB", "S", "T2"), CreateMode::Fail)
            .unwrap();
        assert_eq!(
            store.loads(("LDB", "S", "T2")).unwrap(),
            Vec::new(),
            "gone with the table"
        );
    }

    fn objects(store: &dyn MetadataStore) {
        let wh = object("WAREHOUSE", None, None, "WH", 10);
        assert_eq!(
            store.create_object(wh.clone(), CreateMode::Fail).unwrap(),
            Created::New
        );
        assert_eq!(
            store
                .create_object(wh.clone(), CreateMode::Fail)
                .unwrap_err()
                .code,
            "002002"
        );
        assert_eq!(
            store
                .create_object(wh.clone(), CreateMode::IfNotExists)
                .unwrap(),
            Created::AlreadyExisted
        );
        assert_eq!(store.object(&wh.key).unwrap(), Some(wh.clone()));

        // A schema-level object needs its schema.
        let stage = object("STAGE", Some("ODB"), Some("NOPE"), "S1", 11);
        store.create_database(db("ODB"), CreateMode::Fail).unwrap();
        assert_eq!(
            store
                .create_object(stage.clone(), CreateMode::Fail)
                .unwrap_err()
                .code,
            "002003"
        );
        store
            .create_schema(schema("ODB", "NOPE"), CreateMode::Fail)
            .unwrap();
        store
            .create_object(stage.clone(), CreateMode::Fail)
            .unwrap();
        assert_eq!(
            store.objects("STAGE", Some("ODB"), None).unwrap(),
            vec![stage.clone()]
        );
        assert_eq!(
            store.objects("STAGE", Some("OTHER"), None).unwrap(),
            Vec::new()
        );

        // OR REPLACE keeps the old version for UNDROP; UNDROP needs the name free.
        let mut v2 = wh.clone();
        v2.created_on = Timestamp::from_micros(20);
        assert_eq!(
            store
                .create_object(v2.clone(), CreateMode::Replace)
                .unwrap(),
            Created::Replaced
        );
        assert_eq!(store.undrop_object(&wh.key).unwrap_err().code, "002002");
        assert!(
            store
                .drop_object(&wh.key, Timestamp::from_micros(30))
                .unwrap()
        );
        assert!(
            !store
                .drop_object(&wh.key, Timestamp::from_micros(31))
                .unwrap()
        );
        assert_eq!(store.object(&wh.key).unwrap(), None);
        store.undrop_object(&wh.key).unwrap();
        assert_eq!(
            store.object(&wh.key).unwrap(),
            Some(v2),
            "most recent drop comes back"
        );

        // Rename via update; the target must be free.
        let mut renamed = wh.clone();
        renamed.key.name = "WH2".into();
        renamed.comment = Some("x".into());
        store.update_object(&wh.key, renamed.clone()).unwrap();
        assert_eq!(store.object(&wh.key).unwrap(), None);
        assert_eq!(
            store.objects("WAREHOUSE", None, None).unwrap(),
            vec![renamed.clone()]
        );
        store.create_object(wh.clone(), CreateMode::Fail).unwrap();
        assert_eq!(
            store.update_object(&wh.key, renamed).unwrap_err().code,
            "002002"
        );
        let missing = object("WAREHOUSE", None, None, "GONE", 1);
        assert_eq!(
            store
                .update_object(&missing.key, missing.clone())
                .unwrap_err()
                .code,
            "002003"
        );
        assert_eq!(
            store.undrop_object(&missing.key).unwrap_err().code,
            "002003"
        );
    }

    fn object_cascade(store: &dyn MetadataStore) {
        store.create_database(db("CDB"), CreateMode::Fail).unwrap();
        store
            .create_schema(schema("CDB", "S"), CreateMode::Fail)
            .unwrap();
        let tag = object("TAG", Some("CDB"), Some("S"), "T", 1);
        let role = object("DATABASE ROLE", Some("CDB"), None, "R", 1);
        store.create_object(tag.clone(), CreateMode::Fail).unwrap();
        store.create_object(role.clone(), CreateMode::Fail).unwrap();
        store.drop_schema("CDB", "S").unwrap();
        assert_eq!(store.object(&tag.key).unwrap(), None);
        assert_eq!(store.object(&role.key).unwrap(), Some(role.clone()));
        store.drop_database("CDB").unwrap();
        assert_eq!(store.object(&role.key).unwrap(), None);
        store.create_database(db("CDB"), CreateMode::Fail).unwrap();
        assert_eq!(
            store.undrop_object(&role.key).unwrap_err().code,
            "002003",
            "gone with its database"
        );
    }

    fn granted(privilege: &str, on: Securable, role: &str) -> Grant {
        Grant {
            privilege: privilege.into(),
            on,
            grantee: Grantee::Role(role.into()),
            grant_option: false,
            granted_by: "SYSADMIN".into(),
            created_on: Timestamp::from_micros(5),
        }
    }

    /// What `role` holds, as `PRIVILEGE on NAME` in the order granted.
    fn held(store: &dyn MetadataStore, role: &str) -> Vec<String> {
        store
            .grants()
            .unwrap()
            .into_iter()
            .filter(|g| g.grantee == Grantee::Role(role.into()))
            .map(|g| {
                let on = match g.on {
                    Securable::Account => "ACCOUNT".to_string(),
                    Securable::Object(key) => format!("{} {}", key.kind, key.qualified()),
                    Securable::Future { kind, .. } => format!("FUTURE {kind}"),
                };
                format!("{} on {on}", g.privilege)
            })
            .collect()
    }

    fn grants(store: &dyn MetadataStore) {
        grant_and_revoke(store);
        grants_follow_tables(store);
        future_grants(store);
        grants_follow_objects(store);
        grants_go_with_containers(store);
        a_new_object_has_no_old_grants(store);
        grants_wait_for_undrop(store);
        ownership(store);
        database_role_grants(store);
    }

    /// A database role holds grants and is granted like a role, and both follow
    /// it and its database.
    fn database_role_grants(store: &dyn MetadataStore) {
        store.create_database(db("RDB"), CreateMode::Fail).unwrap();
        let role = object("DATABASE ROLE", Some("RDB"), None, "DR", 1);
        store.create_object(role.clone(), CreateMode::Fail).unwrap();
        let holds = Grant {
            grantee: Grantee::database_role("RDB", "DR"),
            ..granted("USAGE", Securable::database("RDB"), "")
        };
        let granted_to = granted("USAGE", Securable::database_role("RDB", "DR"), "HOLDER");
        store
            .grant(vec![holds.clone(), granted_to.clone()])
            .unwrap();
        let of_it = || -> Vec<Grant> {
            let both = [&holds.on, &granted_to.on];
            let all = store.grants().unwrap().into_iter();
            all.filter(|g| {
                both.contains(&&g.on) || matches!(g.grantee, Grantee::DatabaseRole { .. })
            })
            .collect()
        };
        assert_eq!(of_it(), [holds.clone(), granted_to.clone()]);

        // Both come back with the database.
        store.drop_database("RDB").unwrap();
        assert_eq!(of_it(), []);
        store.undrop_database("RDB").unwrap();
        assert_eq!(of_it(), [holds.clone(), granted_to.clone()]);

        // A database role holds nothing outside its database: not what a copy
        // would give it, and not what it held on a table that moved away.
        let elsewhere = Grant {
            grantee: Grantee::database_role("RDB", "DR"),
            ..granted("SELECT", Securable::table("OTHER", "S", "T"), "")
        };
        store.grant(vec![elsewhere]).unwrap();
        assert_eq!(of_it(), [holds.clone(), granted_to.clone()]);
        let moving = Grant {
            grantee: Grantee::database_role("RDB", "DR"),
            ..granted(
                "SELECT",
                Securable::Object(object("STAGE", Some("RDB"), Some("S"), "M", 1).key),
                "",
            )
        };
        let stage = object("STAGE", Some("RDB"), Some("S"), "M", 1);
        store
            .create_schema(schema("RDB", "S"), CreateMode::Fail)
            .unwrap();
        store
            .create_database(db("OTHER"), CreateMode::Fail)
            .unwrap();
        store
            .create_schema(schema("OTHER", "S"), CreateMode::Fail)
            .unwrap();
        store
            .create_object(stage.clone(), CreateMode::Fail)
            .unwrap();
        store.grant(vec![moving]).unwrap();
        assert_eq!(of_it().len(), 3);
        let mut moved = stage.clone();
        moved.key.database = Some("OTHER".into());
        store.update_object(&stage.key, moved).unwrap();
        assert_eq!(of_it(), [holds.clone(), granted_to.clone()]);

        // A rename takes them along.
        let mut renamed = role.clone();
        renamed.key.name = "DR2".into();
        store.update_object(&role.key, renamed.clone()).unwrap();
        let all = store.grants().unwrap();
        assert!(
            all.iter()
                .any(|g| g.grantee == Grantee::database_role("RDB", "DR2"))
        );
        assert!(
            all.iter()
                .any(|g| g.on == Securable::database_role("RDB", "DR2"))
        );

        store
            .drop_object(&renamed.key, Timestamp::from_micros(3))
            .unwrap();
        assert_eq!(of_it(), []);
        let left = store.grants().unwrap();
        assert!(
            !left
                .iter()
                .any(|g| matches!(g.grantee, Grantee::DatabaseRole { .. }))
        );
        assert!(
            !left
                .iter()
                .any(|g| g.on == Securable::database_role("RDB", "DR2"))
        );
        store.drop_database("RDB").unwrap();
    }

    fn grant_and_revoke(store: &dyn MetadataStore) {
        store.create_database(db("GDB"), CreateMode::Fail).unwrap();
        store
            .create_schema(schema("GDB", "S"), CreateMode::Fail)
            .unwrap();
        store
            .create_table(table("GDB", "S", "T"), CreateMode::Fail)
            .unwrap();
        let t = Securable::table("GDB", "S", "T");
        let r = Grantee::Role("GR".into());

        // The same grant twice is one grant, with the grant option of either.
        store
            .grant(vec![granted("SELECT", t.clone(), "GR")])
            .unwrap();
        store
            .grant(vec![Grant {
                grant_option: true,
                created_on: Timestamp::from_micros(6),
                ..granted("SELECT", t.clone(), "GR")
            }])
            .unwrap();
        // Another grantor's is another grant.
        let other = Grant {
            granted_by: "OTHER".into(),
            ..granted("SELECT", t.clone(), "GR")
        };
        store.grant(vec![other.clone()]).unwrap();
        let all = store.grants().unwrap();
        let mine: Vec<&Grant> = all.iter().filter(|g| g.grantee == r).collect();
        assert_eq!(mine.len(), 2);
        assert!(mine[0].grant_option, "the option is added");
        assert_eq!(mine[0].created_on, Timestamp::from_micros(5));
        assert_eq!(*mine[1], other, "round-trips");

        let revoke = |option_only: bool| {
            let what = Revoke {
                privilege: "SELECT".into(),
                on: t.clone(),
                grantee: r.clone(),
                granted_by: None,
                option_only,
            };
            // The counts are in the order of the list.
            let not_held = Revoke {
                privilege: "INSERT".into(),
                ..what.clone()
            };
            let changed = store.revoke(&[not_held, what]).unwrap();
            assert_eq!(changed[0], 0);
            changed[1]
        };
        // Revoking the option leaves the privilege; revoking takes every grantor's.
        assert_eq!(revoke(true), 1);
        assert_eq!(held(store, "GR").len(), 2);
        assert!(store.grants().unwrap().iter().all(|g| !g.grant_option));
        store
            .grant(vec![granted("INSERT", t.clone(), "GR")])
            .unwrap();
        let by_other = |privilege: &str| Revoke {
            privilege: privilege.into(),
            on: t.clone(),
            grantee: r.clone(),
            granted_by: Some("OTHER".into()),
            option_only: false,
        };
        let changed = store.revoke(&[by_other("INSERT"), by_other("SELECT")]);
        assert_eq!(changed.unwrap(), [0, 1], "only that grantor's");
        store
            .revoke(&[Revoke {
                granted_by: None,
                ..by_other("INSERT")
            }])
            .unwrap();
        store.grant(vec![other]).unwrap();
        assert_eq!(revoke(false), 2);
        assert_eq!(revoke(false), 0);
        assert_eq!(held(store, "GR"), Vec::<String>::new());
    }

    /// Grants move with a renamed table and go with a dropped or replaced one.
    fn grants_follow_tables(store: &dyn MetadataStore) {
        let t = Securable::table("GDB", "S", "T");
        store.grant(vec![granted("SELECT", t, "GR")]).unwrap();
        store
            .grant(vec![granted("USAGE", Securable::Account, "GR")])
            .unwrap();
        let mut renamed = table("GDB", "S", "T");
        renamed.name = "T2".into();
        renamed.settings.retention_days = Some(7);
        store.update_table(("GDB", "S", "T"), renamed).unwrap();
        let stored = store.table("GDB", "S", "T2").unwrap().unwrap();
        assert_eq!(stored.settings.retention_days, Some(7));
        assert_eq!(
            held(store, "GR"),
            ["SELECT on TABLE GDB.S.T2", "USAGE on ACCOUNT"]
        );
        store
            .create_table(table("GDB", "S", "T2"), CreateMode::IfNotExists)
            .unwrap();
        assert_eq!(held(store, "GR").len(), 2, "left alone, grants stay");
        store
            .create_table(table("GDB", "S", "T2"), CreateMode::Replace)
            .unwrap();
        assert_eq!(held(store, "GR"), ["USAGE on ACCOUNT"]);
        store
            .grant(vec![granted(
                "SELECT",
                Securable::table("GDB", "S", "T2"),
                "GR",
            )])
            .unwrap();
        // `COPY GRANTS` puts grants in the place of those on one object.
        let key = crate::grant::table_key("GDB", "S", "T2");
        let on = Securable::Object(key.clone());
        store
            .grant(vec![granted("SELECT", on.clone(), "GR")])
            .unwrap();
        store
            .set_grants_on(&key, vec![granted("INSERT", on, "GR")])
            .unwrap();
        assert_eq!(
            held(store, "GR"),
            ["USAGE on ACCOUNT", "INSERT on TABLE GDB.S.T2"]
        );
        store
            .drop_table("GDB", "S", "T2", Timestamp::from_micros(1))
            .unwrap();
        assert_eq!(held(store, "GR"), ["USAGE on ACCOUNT"]);
    }

    /// Future grants become grants on what is created later: the schema's, or
    /// the database's when the schema has none for the type.
    fn future_grants(store: &dyn MetadataStore) {
        let future = |kind: &str, schema: Option<&str>| Securable::Future {
            kind: kind.into(),
            database: "GDB".into(),
            schema: schema.map(Into::into),
        };
        for (privilege, on) in [
            ("SELECT", future("TABLE", None)),
            ("INSERT", future("TABLE", Some("S"))),
            ("USAGE", future("SCHEMA", None)),
            ("USAGE", future("STAGE", Some("S"))),
        ] {
            store.grant(vec![granted(privilege, on, "FR")]).unwrap();
        }
        store
            .create_table(table("GDB", "S", "NEW"), CreateMode::Fail)
            .unwrap();
        store
            .create_schema(schema("GDB", "S2"), CreateMode::Fail)
            .unwrap();
        store
            .create_table(table("GDB", "S2", "NEW"), CreateMode::Fail)
            .unwrap();
        let stage = object("STAGE", Some("GDB"), Some("S"), "ST", 7);
        store.create_object(stage, CreateMode::Fail).unwrap();
        assert_eq!(
            held(store, "FR")[4..],
            [
                "INSERT on TABLE GDB.S.NEW",
                "USAGE on SCHEMA GDB.S2",
                "SELECT on TABLE GDB.S2.NEW",
                "USAGE on STAGE GDB.S.ST"
            ]
        );
    }

    /// An object of every kind of table a store has gets a new owner, with its
    /// grants.
    fn ownership(store: &dyn MetadataStore) {
        store
            .create_database(db("OWNDB"), CreateMode::Fail)
            .unwrap();
        store
            .create_schema(schema("OWNDB", "S"), CreateMode::Fail)
            .unwrap();
        store
            .create_table(table("OWNDB", "S", "T"), CreateMode::Fail)
            .unwrap();
        let stage = object("STAGE", Some("OWNDB"), Some("S"), "ST", 7);
        store
            .create_object(stage.clone(), CreateMode::Fail)
            .unwrap();
        let keys = [
            grant::account_key("DATABASE", "OWNDB"),
            grant::schema_key("OWNDB", "S"),
            grant::table_key("OWNDB", "S", "T"),
            stage.key.clone(),
        ];
        let owners = || {
            [
                store.database("OWNDB").unwrap().unwrap().owner,
                store.schema("OWNDB", "S").unwrap().unwrap().owner,
                store.table("OWNDB", "S", "T").unwrap().unwrap().owner,
                store.object(&stage.key).unwrap().unwrap().owner,
            ]
        };
        let old = owners();
        let transfer = |key: &ObjectKey, owner: &str, grants| NewOwner {
            key: key.clone(),
            owner: owner.into(),
            grants,
        };

        // The new owner is the grantor of what the old one granted, once.
        let on_table = Securable::Object(keys[2].clone());
        let by = |grantor: &str, privilege: &str| Grant {
            granted_by: grantor.into(),
            ..granted(privilege, on_table.clone(), "OR")
        };
        store
            .grant(vec![
                by(&old[2], "SELECT"),
                by("OWN", "SELECT"),
                by("THIRD", "INSERT"),
            ])
            .unwrap();
        let all: Vec<NewOwner> = keys
            .iter()
            .map(|k| transfer(k, "OWN", CurrentGrants::Copy))
            .collect();
        store.transfer(&all).unwrap();
        assert_eq!(owners(), ["OWN"; 4]);
        let on_it = || -> Vec<(String, String)> {
            let all = store.grants().unwrap().into_iter();
            all.filter(|g| g.on == on_table)
                .map(|g| (g.privilege, g.granted_by))
                .collect()
        };
        assert_eq!(
            on_it(),
            [
                ("SELECT".into(), "OWN".into()),
                ("INSERT".into(), "THIRD".into())
            ]
        );

        // One that does not exist: nothing changes.
        let missing = grant::table_key("OWNDB", "S", "MISSING");
        let err = store
            .transfer(&[
                transfer(&keys[2], "OTHER", CurrentGrants::Revoke),
                transfer(&missing, "OTHER", CurrentGrants::Revoke),
            ])
            .unwrap_err();
        assert_eq!(err.code, "002003");
        assert_eq!(owners(), ["OWN"; 4]);
        assert_eq!(on_it().len(), 2);
        store
            .transfer(&[transfer(&keys[2], "OTHER", CurrentGrants::Revoke)])
            .unwrap();
        assert_eq!(owners(), ["OWN", "OWN", "OTHER", "OWN"]);
        assert_eq!(on_it(), []);

        // A dropped object comes back with the new owner.
        let at = Timestamp::from_micros(8);
        store.drop_object(&stage.key, at).unwrap();
        store.reassign("OWN", "LAST").unwrap();
        store.undrop_object(&stage.key).unwrap();
        assert_eq!(owners(), ["LAST", "LAST", "OTHER", "LAST"]);
        store.drop_database("OWNDB").unwrap();
    }

    /// The store takes a grant on what doesn't exist (its object can be dropped
    /// by another session meanwhile). It must not show up on a later object.
    fn a_new_object_has_no_old_grants(store: &dyn MetadataStore) {
        let table_on = Securable::table("GDB2", "S", "LATE");
        let stage = object("STAGE", Some("GDB2"), Some("S"), "LATE", 7);
        store
            .grant(vec![
                granted("USAGE", Securable::database("GDB2"), "LR"),
                granted("USAGE", Securable::schema("GDB2", "S"), "LR"),
            ])
            .unwrap();
        store.create_database(db("GDB2"), CreateMode::Fail).unwrap();
        store
            .create_schema(schema("GDB2", "S"), CreateMode::Fail)
            .unwrap();
        store
            .grant(vec![
                granted("SELECT", table_on, "LR"),
                granted("READ", Securable::Object(stage.key.clone()), "LR"),
            ])
            .unwrap();
        store
            .create_table(table("GDB2", "S", "LATE"), CreateMode::IfNotExists)
            .unwrap();
        store.create_object(stage, CreateMode::IfNotExists).unwrap();
        assert_eq!(held(store, "LR"), Vec::<String>::new());
        store.drop_database("GDB2").unwrap();
    }

    /// Each dropped version keeps its own grants, which follow the roles that hold them.
    fn grants_wait_for_undrop(store: &dyn MetadataStore) {
        let at = Timestamp::from_micros;
        let read = |on: &ObjectKey, role: &str| {
            let on = Securable::Object(on.clone());
            store.grant(vec![granted("READ", on, role)]).unwrap();
        };
        store.create_database(db("UDB"), CreateMode::Fail).unwrap();
        store
            .create_schema(schema("UDB", "S"), CreateMode::Fail)
            .unwrap();
        for role in ["U1", "U2"] {
            let role = object("ROLE", None, None, role, 1);
            store.create_object(role, CreateMode::Fail).unwrap();
        }
        let first = object("STAGE", Some("UDB"), Some("S"), "ST", 1);
        let second = object("STAGE", Some("UDB"), Some("S"), "ST", 2);
        store
            .create_object(first.clone(), CreateMode::Fail)
            .unwrap();
        for role in ["U1", "U2", "U3"] {
            read(&first.key, role);
        }
        store
            .create_object(second.clone(), CreateMode::Replace)
            .unwrap();
        assert_eq!(held(store, "U1"), Vec::<String>::new());
        read(&second.key, "U1");
        store.drop_object(&second.key, at(3)).unwrap();

        // While both are dropped: a role gets another name, and one is dropped and
        // made again.
        let one = object("ROLE", None, None, "U1", 1);
        let new = object("ROLE", None, None, "U1NEW", 1);
        store.update_object(&one.key, new).unwrap();
        let two = object("ROLE", None, None, "U2", 1);
        store.drop_object(&two.key, at(4)).unwrap();
        store.create_object(two, CreateMode::Fail).unwrap();
        // Not on the version that comes back.
        read(&second.key, "U3");

        let of_all = || ["U1", "U1NEW", "U2", "U3"].map(|role| held(store, role).len());
        store.undrop_object(&second.key).unwrap();
        assert_eq!(of_all(), [0, 1, 0, 0]);
        let mut away = second.clone();
        away.key.name = "AWAY".into();
        store.update_object(&second.key, away).unwrap();
        store.undrop_object(&first.key).unwrap();
        assert_eq!(of_all(), [0, 2, 0, 1]);

        // A dropped database takes what is in it for good.
        store.drop_object(&first.key, at(5)).unwrap();
        store.drop_database("UDB").unwrap();
        assert_eq!(of_all(), [0, 0, 0, 0]);
    }

    fn grants_follow_objects(store: &dyn MetadataStore) {
        // An object's grants go with it and come back with UNDROP; a renamed
        // object keeps them.
        let stage = object("STAGE", Some("GDB"), Some("S"), "ST", 7);
        let mut moved = stage.clone();
        moved.key.name = "ST2".into();
        store.update_object(&stage.key, moved.clone()).unwrap();
        assert_eq!(held(store, "FR")[7], "USAGE on STAGE GDB.S.ST2");
        store
            .drop_object(&moved.key, Timestamp::from_micros(8))
            .unwrap();
        assert_eq!(held(store, "FR").len(), 7);
        store.undrop_object(&moved.key).unwrap();
        assert_eq!(held(store, "FR")[7], "USAGE on STAGE GDB.S.ST2");

        // A role's grants, and the grants of the role to others, go with it; a
        // renamed role and a renamed user keep theirs.
        let role = object("ROLE", None, None, "GR", 1);
        let user = object("USER", None, None, "GU", 1);
        store.create_object(role.clone(), CreateMode::Fail).unwrap();
        store.create_object(user.clone(), CreateMode::Fail).unwrap();
        store
            .grant(vec![Grant {
                grantee: Grantee::User("GU".into()),
                ..granted("USAGE", Securable::role("GR"), "")
            }])
            .unwrap();
        store
            .grant(vec![granted("USAGE", Securable::role("GR"), "PARENT")])
            .unwrap();
        let mut role2 = role.clone();
        role2.key.name = "GR2".into();
        store.update_object(&role.key, role2.clone()).unwrap();
        let mut user2 = user.clone();
        user2.key.name = "GU2".into();
        store.update_object(&user.key, user2.clone()).unwrap();
        assert_eq!(held(store, "GR2"), ["USAGE on ACCOUNT"]);
        assert_eq!(held(store, "PARENT"), ["USAGE on ROLE GR2"]);
        let to_users = || -> Vec<Grantee> {
            let all = store.grants().unwrap();
            let grantees = all.into_iter().map(|g| g.grantee);
            grantees.filter(|g| matches!(g, Grantee::User(_))).collect()
        };
        assert_eq!(to_users(), [Grantee::User("GU2".into())]);
        store
            .drop_object(&user2.key, Timestamp::from_micros(9))
            .unwrap();
        assert_eq!(to_users(), []);
        store
            .drop_object(&role2.key, Timestamp::from_micros(9))
            .unwrap();
        assert_eq!(held(store, "GR2"), Vec::<String>::new());
        assert_eq!(held(store, "PARENT"), Vec::<String>::new());
    }

    /// A schema takes the grants on it and in it; a database takes the rest.
    fn grants_go_with_containers(store: &dyn MetadataStore) {
        store
            .grant(vec![granted("USAGE", Securable::schema("GDB", "S"), "FR")])
            .unwrap();
        store
            .grant(vec![granted("USAGE", Securable::database("GDB"), "FR")])
            .unwrap();
        store.drop_schema("GDB", "S").unwrap();
        assert_eq!(
            held(store, "FR"),
            [
                "SELECT on FUTURE TABLE",
                "USAGE on FUTURE SCHEMA",
                "USAGE on SCHEMA GDB.S2",
                "SELECT on TABLE GDB.S2.NEW",
                "USAGE on DATABASE GDB"
            ]
        );
        store
            .create_database(db("GDB"), CreateMode::Replace)
            .unwrap();
        assert_eq!(held(store, "FR"), Vec::<String>::new());
    }

    #[test]
    fn memory_store_conforms() {
        run_all(&MemoryStore::new());
    }

    #[test]
    fn sqlite_store_conforms() {
        run_all(&SqliteStore::in_memory().unwrap());
    }

    #[test]
    fn sqlite_store_persists_across_reopen() {
        let dir = std::env::temp_dir().join(format!("snowmock-catalog-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("metadata.sqlite3");
        let _ = std::fs::remove_file(&path);
        // One of each kind of securable and grantee.
        let grants = vec![
            Grant {
                grant_option: true,
                ..granted("SELECT", Securable::table("P", "S", "T"), "R")
            },
            granted("USAGE", Securable::database("P"), "R"),
            granted("MONITOR USAGE", Securable::Account, "R"),
            granted(
                "SELECT",
                Securable::Future {
                    kind: "TABLE".into(),
                    database: "P".into(),
                    schema: None,
                },
                "R",
            ),
            Grant {
                grantee: Grantee::User("U".into()),
                ..granted("USAGE", Securable::role("R"), "")
            },
        ];
        {
            let store = SqliteStore::open(&path).unwrap();
            store.create_database(db("P"), CreateMode::Fail).unwrap();
            store
                .create_schema(schema("P", "S"), CreateMode::Fail)
                .unwrap();
            store
                .create_table(table("P", "S", "T"), CreateMode::Fail)
                .unwrap();
            store.grant(grants.clone()).unwrap();
        }
        let store = SqliteStore::open(&path).unwrap();
        assert_eq!(store.grants().unwrap(), grants);
        assert_eq!(
            store.table("P", "S", "T").unwrap(),
            Some(table("P", "S", "T"))
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_file_keeps_the_grants_of_dropped_objects() {
        let dir = std::env::temp_dir().join(format!("snowmock-undrop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("metadata.sqlite3");
        let _ = std::fs::remove_file(&path);
        let stage = object("STAGE", Some("D"), Some("S"), "ST", 1);
        let on = Securable::Object(stage.key.clone());
        {
            let store = SqliteStore::open(&path).unwrap();
            store.create_database(db("D"), CreateMode::Fail).unwrap();
            store
                .create_schema(schema("D", "S"), CreateMode::Fail)
                .unwrap();
            store
                .create_object(stage.clone(), CreateMode::Fail)
                .unwrap();
            store.grant(vec![granted("READ", on, "G")]).unwrap();
            store
                .drop_object(&stage.key, Timestamp::from_micros(2))
                .unwrap();
        }
        let kept = || -> i64 {
            let file = rusqlite::Connection::open(&path).unwrap();
            let count = "SELECT count(*) FROM dropped_grants";
            file.query_row(count, [], |r| r.get(0)).unwrap()
        };
        assert_eq!(kept(), 1);
        let store = SqliteStore::open(&path).unwrap();
        assert_eq!(held(&store, "G"), Vec::<String>::new());
        store.undrop_object(&stage.key).unwrap();
        assert_eq!(held(&store, "G"), ["READ on STAGE D.S.ST"]);
        assert_eq!(kept(), 0);
        store
            .drop_object(&stage.key, Timestamp::from_micros(3))
            .unwrap();
        assert_eq!(kept(), 1);
        // The schema is kept for `UNDROP`, and its dropped versions with it.
        store.drop_schema("D", "S").unwrap();
        assert_eq!(kept(), 1);
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_file_without_the_last_changes_is_read() {
        let dir = std::env::temp_dir().join(format!("snowmock-old-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("metadata.sqlite3");
        let _ = std::fs::remove_file(&path);
        let old = rusqlite::Connection::open(&path).unwrap();
        old.execute_batch(
            "CREATE TABLE databases (name TEXT PRIMARY KEY, created_on INTEGER NOT NULL, \
             owner TEXT NOT NULL, comment TEXT, transient INTEGER NOT NULL);
             CREATE TABLE schemas (database TEXT NOT NULL, name TEXT NOT NULL, \
             created_on INTEGER NOT NULL, owner TEXT NOT NULL, comment TEXT, \
             transient INTEGER NOT NULL, PRIMARY KEY (database, name));
             CREATE TABLE tables (database TEXT NOT NULL, schema TEXT NOT NULL, \
             name TEXT NOT NULL, kind TEXT NOT NULL, created_on INTEGER NOT NULL, \
             owner TEXT NOT NULL, comment TEXT, columns TEXT NOT NULL, \
             PRIMARY KEY (database, schema, name));
             INSERT INTO databases VALUES ('D', 1, 'R', NULL, 0);
             INSERT INTO schemas VALUES ('D', 'S', 1, 'R', NULL, 0);
             INSERT INTO tables VALUES ('D', 'S', 'T', 'TABLE', 1, 'R', NULL, '[]');",
        )
        .unwrap();
        drop(old);
        for days in [None, Some(3)] {
            let store = SqliteStore::open(&path).unwrap();
            assert_eq!(store.table("D", "S", "T").unwrap().unwrap().changed, None);
            assert_eq!(store.database("D").unwrap().unwrap().retention_days, days);
            store.set_retention("D", None, Some(3)).unwrap();
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
