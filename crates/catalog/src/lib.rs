//! The catalog: metadata for databases, schemas and tables.
//!
//! Part of the cloud services layer. Objects live in a [`MetadataStore`]
//! ([`MemoryStore`] or [`SqliteStore`]); [`show`] turns them into `SHOW` and
//! `DESCRIBE` output with Snowflake's exact columns.
//!
//! Tables are metadata only until the storage layer lands in M2.

pub mod memory;
pub mod model;
pub mod show;
pub mod sqlite;
pub mod store;

pub use memory::MemoryStore;
pub use model::{
    ColumnDef, CreateMode, Created, Database, Schema, Table, TableKind, already_exists,
    does_not_exist,
};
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
                    nullable: false,
                    primary_key: true,
                    ..ColumnDef::new("ID", SfType::INTEGER)
                },
                ColumnDef {
                    default: Some("'n/a'".into()),
                    comment: Some("free text".into()),
                    ..ColumnDef::new("NOTE", SfType::Varchar { length: 30 })
                },
            ],
        }
    }

    fn run_all(store: &dyn MetadataStore) {
        databases(store);
        schemas_and_tables(store);
        replace_and_cascade(store);
        update_table(store);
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
}
