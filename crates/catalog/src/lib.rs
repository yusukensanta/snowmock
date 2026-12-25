//! The catalog: metadata for databases, schemas, tables and every other object type.
//!
//! Part of the cloud services layer. Objects live in a [`MetadataStore`]
//! ([`MemoryStore`] or [`SqliteStore`]); [`show`] turns them into `SHOW` and
//! `DESCRIBE` output with Snowflake's exact columns.
//!
//! Tables are metadata only until the storage layer lands in M2.

pub mod constraint;
pub mod information_schema;
pub mod load;
pub mod memory;
pub mod model;
pub mod object;
pub mod object_types;
pub mod parameters;
pub mod partition;
pub mod routine;
pub mod sequence;
pub mod show;
pub mod sqlite;
pub mod store;
pub mod typed;

pub use load::LoadedFile;
pub use memory::MemoryStore;
pub use model::{
    Changed, ColumnDef, CreateMode, Created, Database, Identity, Schema, Table, TableKind,
    already_exists, does_not_exist,
};
pub use object::{CatalogObject, ObjectKey};
pub use object_types::{ObjectType, Scope, Verb};
pub use partition::{ColumnStats, PartitionMeta};
pub use sqlite::SqliteStore;
pub use store::MetadataStore;

/// Conformance tests every [`MetadataStore`] must pass, run against each implementation.
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod conformance {
    use snowmock_core::{SfType, Timestamp};

    use super::*;

    fn db(name: &str) -> Database {
        Database {
            name: name.into(),
            created_on: Timestamp::from_micros(1),
            owner: "SYSADMIN".into(),
            comment: None,
            transient: false,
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
        }
    }

    fn run_all(store: &dyn MetadataStore) {
        databases(store);
        schemas_and_tables(store);
        replace_and_cascade(store);
        update_table(store);
        objects(store);
        object_cascade(store);
        partitions(store);
        loads(store);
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
        assert!(store.drop_table("D", "S", "T2").unwrap());
        assert!(!store.drop_table("D", "S", "T2").unwrap());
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
        assert!(store.drop_table("U", "S", "TOUCHED").unwrap());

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
            .add_partitions(key, vec![part("a", 2), part("b", 3)])
            .unwrap();
        store.add_partitions(key, vec![part("c", 1)]).unwrap();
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
                .add_partitions(("PDB", "S", "NOPE"), vec![part("x", 1)])
                .unwrap_err()
                .code,
            "002003"
        );

        // A new version replaces the list, when the one it was made from is
        // still current.
        let stale = ["a".to_string(), "b".to_string()];
        assert!(
            !store
                .replace_partitions(key, Some(&stale), vec![part("z", 1)])
                .unwrap()
        );
        assert_eq!(store.partitions(key).unwrap().len(), 3);
        let current = ["a".to_string(), "b".to_string(), "c".to_string()];
        assert!(
            store
                .replace_partitions(key, Some(&current), vec![part("e", 4), part("f", 1)])
                .unwrap()
        );
        assert_eq!(store.partitions(key).unwrap(), [part("e", 4), part("f", 1)]);
        assert!(
            store
                .replace_partitions(key, None, vec![part("a", 2), part("b", 3), part("c", 1)])
                .unwrap()
        );
        assert_eq!(
            store
                .replace_partitions(("PDB", "S", "NOPE"), None, Vec::new())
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
            .add_partitions(("PDB", "S", "T2"), vec![part("d", 1)])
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
        store.drop_table("LDB", "S", "T2").unwrap();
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
        {
            let store = SqliteStore::open(&path).unwrap();
            store.create_database(db("P"), CreateMode::Fail).unwrap();
            store
                .create_schema(schema("P", "S"), CreateMode::Fail)
                .unwrap();
            store
                .create_table(table("P", "S", "T"), CreateMode::Fail)
                .unwrap();
        }
        let store = SqliteStore::open(&path).unwrap();
        assert_eq!(
            store.table("P", "S", "T").unwrap(),
            Some(table("P", "S", "T"))
        );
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
        for _ in 0..2 {
            let store = SqliteStore::open(&path).unwrap();
            assert_eq!(store.table("D", "S", "T").unwrap().unwrap().changed, None);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
