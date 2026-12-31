//! The values that say "recorded" are from a real account (2026-12-25).
#![allow(clippy::unwrap_used)]

use super::*;
use crate::constraint::add as add_constraint;
use crate::typed::{CHANGED_BY, TEXT, UPDATED_ON};
use crate::{Changed, CreateMode, Database, Identity, MemoryStore, ObjectKey, Schema};

const CREATED: Timestamp = Timestamp::from_micros(1_000_000);
const DDL: Timestamp = Timestamp::from_micros(2_000_000);
const ALTERED: Timestamp = Timestamp::from_micros(3_000_000);

fn table(schema: &str, name: &str, kind: TableKind, columns: Vec<ColumnDef>) -> Table {
    Table {
        database: "DB".into(),
        schema: schema.into(),
        name: name.into(),
        kind,
        created_on: CREATED,
        owner: "SYSADMIN".into(),
        comment: Some("a table".into()),
        columns,
        constraints: Vec::new(),
        changed: Some(Changed {
            altered_on: ALTERED,
            ddl_on: DDL,
            ddl_by: Some("ALICE".into()),
        }),
        settings: crate::TableSettings::default(),
    }
}

fn declared(name: &str, ty: SfType, declared: &str) -> ColumnDef {
    ColumnDef {
        declared: Some(declared.into()),
        ..ColumnDef::new(name, ty)
    }
}

/// `DB.S` with a temporary table, a transient one and a secure view, and
/// `DB.A` with a permanent table.
fn store() -> MemoryStore {
    let store = MemoryStore::default();
    let db = Database {
        name: "DB".into(),
        created_on: CREATED,
        owner: "SYSADMIN".into(),
        comment: None,
        transient: false,
        retention_days: None,
    };
    store.create_database(db, CreateMode::Fail).unwrap();
    for (name, comment, transient) in [("S", Some("a schema"), true), ("A", None, false)] {
        let schema = Schema {
            database: "DB".into(),
            name: name.into(),
            created_on: CREATED,
            owner: "SYSADMIN".into(),
            comment: comment.map(Into::into),
            transient,
            retention_days: None,
        };
        store.create_schema(schema, CreateMode::Fail).unwrap();
    }
    let id = ColumnDef {
        nullable: false,
        default: Some("0".into()),
        ..declared(
            "ID",
            SfType::Number {
                precision: 10,
                scale: 2,
            },
            "NUMBER(10,2)",
        )
    };
    let name = ColumnDef {
        comment: Some("who".into()),
        ..declared("NAME", SfType::Varchar { length: 20 }, "VARCHAR(20)")
    };
    let number = ColumnDef {
        identity: Some(Identity {
            start: 5,
            increment: -2,
            order: Some(true),
            next: 5,
        }),
        ..ColumnDef::new("NUMBER", SfType::INTEGER)
    };
    let columns = vec![
        id,
        name,
        declared("NOTE", SfType::TEXT, "STRING"),
        declared("AT", SfType::TimestampNtz { scale: 3 }, "TIMESTAMP_NTZ(3)"),
        declared("D", SfType::Date, "DATE"),
        number,
    ];
    for t in [
        table("S", "T", TableKind::Temporary, columns),
        table("S", "TR", TableKind::Transient, Vec::new()),
        table("A", "OTHER", TableKind::Permanent, Vec::new()),
    ] {
        store.create_table(t, CreateMode::Fail).unwrap();
    }
    let part = PartitionMeta {
        path: "p".into(),
        row_count: 3,
        bytes: 100,
        created_on: CREATED,
        columns: Vec::new(),
    };
    store
        .add_partitions(
            ("DB", "S", "T"),
            vec![part.clone(), part],
            crate::Added::none(),
        )
        .unwrap();
    add(
        &store,
        "VIEW",
        "A_VIEW",
        "",
        &[
            ("MODIFIERS", "SECURE"),
            (TEXT, "create secure view a_view as select 1"),
            (UPDATED_ON, "3000000"),
            (CHANGED_BY, "ALICE"),
        ],
    );
    store
}

/// An object of `kind` in `DB.S`, added to `store`.
fn add(store: &MemoryStore, kind: &str, name: &str, signature: &str, props: &[(&str, &str)]) {
    let object = CatalogObject {
        key: ObjectKey {
            kind: kind.into(),
            database: Some("DB".into()),
            schema: Some("S".into()),
            name: name.into(),
            signature: signature.into(),
        },
        subtype: None,
        created_on: CREATED,
        owner: "SYSADMIN".into(),
        comment: Some("a comment".into()),
        properties: props
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect(),
        definition: None,
    };
    store.create_object(object, CreateMode::Fail).unwrap();
}

/// A value in short: `-` for NULL, the name of one of the times above.
fn short(value: &Value) -> String {
    match value {
        Value::Null => "-".into(),
        Value::Text(text) => text.clone(),
        Value::Boolean(b) => b.to_string(),
        Value::Number { unscaled, scale: 0 } => unscaled.to_string(),
        // The three tables are made at once, and get a microsecond each.
        at if (0..3).any(|n| {
            *at == Value::timestamp_ltz(Timestamp::from_micros(CREATED.as_micros() + n))
        }) =>
        {
            "created".into()
        }
        at if *at == Value::timestamp_ltz(DDL) => "ddl".into(),
        at if *at == Value::timestamp_ltz(ALTERED) => "altered".into(),
        other => panic!("{other:?}"),
    }
}

/// The columns `names` (separated by spaces) of each row of a view, without
/// the rows about `INFORMATION_SCHEMA` itself.
fn select(store: &MemoryStore, name: &str, names: &str) -> Vec<String> {
    let view = view(name).unwrap();
    let at = |name: &str| view.columns.iter().position(|c| c.name == name).unwrap();
    rows(store, "DB", view)
        .unwrap()
        .iter()
        .inspect(|row| assert_eq!(row.len(), view.columns.len()))
        .filter(|row| name == "SCHEMATA" || !row.contains(&Value::text(SCHEMA)))
        .map(|row| {
            names
                .split(' ')
                .map(|n| short(&row[at(n)]))
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

#[test]
fn every_view_has_distinct_columns_and_is_not_also_planned() {
    for v in VIEWS {
        assert!(!is_planned(v.name), "{}", v.name);
        assert_eq!(view(v.name), Some(v));
        for (i, c) in v.columns.iter().enumerate() {
            assert!(
                v.columns[..i].iter().all(|o| o.name != c.name),
                "{}.{}",
                v.name,
                c.name
            );
        }
    }
    assert!(is_planned("PIPES") && !is_planned("NO_SUCH_VIEW"));
}

#[test]
fn columns_that_a_result_calls_not_null_are_never_null() {
    let store = store();
    add(&store, "SEQUENCE", "SEQ", "", &[]);
    add(&store, "STAGE", "STAGE", "", &[]);
    add(&store, "FILE FORMAT", "FF", "", &[]);
    add(&store, "FUNCTION", "F", "()", &[]);
    add(&store, "PROCEDURE", "P", "()", &[]);
    let mut t = store.table("DB", "S", "T").unwrap().unwrap();
    let id = || vec!["ID".to_string()];
    let key = Constraint::new("PK".into(), ConstraintKind::PrimaryKey, id(), CREATED);
    let foreign = ConstraintKind::ForeignKey {
        table: ["DB", "S", "T"].map(String::from),
        key: "PK".into(),
        columns: id(),
        made: CREATED.as_micros(),
    };
    add_constraint(&mut t, key).unwrap();
    add_constraint(&mut t, Constraint::new("FK".into(), foreign, id(), CREATED)).unwrap();
    store.update_table(("DB", "S", "T"), t).unwrap();
    // The session has the rows of the others.
    let of_session = ["APPLICABLE_ROLES", "ENABLED_ROLES"];
    for view in VIEWS.iter().filter(|v| !of_session.contains(&v.name)) {
        let rows = rows(&store, "DB", view).unwrap();
        assert!(!rows.is_empty(), "{}", view.name);
        for row in rows {
            for (column, value) in view.columns.iter().zip(row) {
                assert!(
                    column.nullable || value != Value::Null,
                    "{}.{}",
                    view.name,
                    column.name
                );
            }
        }
    }
}

#[test]
fn schemata_lists_the_schemas_and_information_schema() {
    assert_eq!(
        select(
            &store(),
            "SCHEMATA",
            "CATALOG_NAME SCHEMA_NAME SCHEMA_OWNER IS_TRANSIENT IS_MANAGED_ACCESS RETENTION_TIME \
             CREATED LAST_ALTERED COMMENT REPLICABLE_WITH_FAILOVER_GROUPS OWNER_ROLE_TYPE"
        ),
        [
            "DB|A|SYSADMIN|NO|NO|1|created|created|-|UNSET|ROLE",
            // Recorded.
            "DB|INFORMATION_SCHEMA|-|NO|NO|1|-|-|\
             Views describing the contents of schemas in this database|UNSET|-",
            "DB|S|SYSADMIN|YES|NO|1|created|created|a schema|UNSET|ROLE",
        ]
    );
}

#[test]
fn tables_lists_tables_and_views() {
    // Recorded: the words, the NULLs and the numbers but ROW_COUNT and BYTES.
    let store = store();
    assert_eq!(
        select(
            &store,
            "TABLES",
            "TABLE_SCHEMA TABLE_NAME TABLE_OWNER TABLE_TYPE IS_TRANSIENT IS_TEMPORARY ROW_COUNT \
             BYTES RETENTION_TIME CREATED LAST_ALTERED LAST_DDL LAST_DDL_BY COMMENT"
        ),
        [
            "A|OTHER|SYSADMIN|BASE TABLE|NO|NO|0|0|1|created|altered|ddl|ALICE|a table",
            "S|A_VIEW|SYSADMIN|VIEW|-|NO|-|-|-|created|altered|altered|ALICE|a comment",
            "S|T|SYSADMIN|LOCAL TEMPORARY|-|YES|6|200|0|created|altered|ddl|ALICE|a table",
            "S|TR|SYSADMIN|BASE TABLE|YES|NO|0|0|1|created|altered|ddl|ALICE|a table",
        ]
    );
    let flags = select(
        &store,
        "TABLES",
        "IS_INSERTABLE_INTO IS_TYPED AUTO_CLUSTERING_ON IS_DYNAMIC ERROR_LOGGING CLUSTERING_KEY",
    );
    assert!(flags.iter().all(|f| f == "YES|YES|NO|NO|NO|-"), "{flags:?}");
}

#[test]
fn views_have_their_text() {
    // Recorded: the constants, and that the definition is the statement.
    assert_eq!(
        select(
            &store(),
            "VIEWS",
            "TABLE_CATALOG TABLE_SCHEMA TABLE_NAME VIEW_DEFINITION CHECK_OPTION IS_UPDATABLE \
             INSERTABLE_INTO IS_SECURE LAST_ALTERED LAST_DDL_BY"
        ),
        ["DB|S|A_VIEW|create secure view a_view as select 1|NONE|NO|NO|YES|altered|ALICE"]
    );
}

#[test]
fn the_views_of_the_schema_are_listed() {
    // Recorded: no owner and no times.
    let store = store();
    for name in ["TABLES", "VIEWS"] {
        let view = view(name).unwrap();
        let at = |name: &str| view.columns.iter().position(|c| c.name == name).unwrap();
        let own: Vec<_> = rows(&store, "DB", view)
            .unwrap()
            .into_iter()
            .filter(|row| row[at("TABLE_SCHEMA")] == Value::text(SCHEMA))
            .collect();
        assert_eq!(own.len(), VIEWS.len());
        let names: Vec<String> = own
            .iter()
            .map(|row| short(&row[at("TABLE_NAME")]))
            .collect();
        assert!(names.is_sorted(), "{names:?}");
        for null in ["TABLE_OWNER", "CREATED", "LAST_ALTERED", "LAST_DDL"] {
            assert!(own.iter().all(|row| row[at(null)] == Value::Null));
        }
    }
    // Recorded: the declared type and not the one of a result, and no KIND.
    let view = view("COLUMNS").unwrap();
    let rows = rows(&store, "DB", view).unwrap();
    let line = |column: &str| {
        let row = rows
            .iter()
            .find(|row| row[2] == Value::text("TABLES") && row[3] == Value::text(column))
            .unwrap();
        row[4..13].iter().map(short).collect::<Vec<_>>().join("|")
    };
    assert_eq!(line("TABLE_NAME"), "3|-|NO|TEXT|16777216|67108864|-|-|-");
    assert_eq!(line("ROW_COUNT"), "8|-|YES|NUMBER|-|-|38|10|0");
    assert_eq!(line("IS_TYPED"), "17|-|YES|TEXT|3|12|-|-|-");
}

#[test]
fn columns_lists_each_tables_columns_in_order() {
    let store = store();
    // Recorded for these types.
    assert_eq!(
        select(
            &store,
            "COLUMNS",
            "TABLE_NAME COLUMN_NAME ORDINAL_POSITION COLUMN_DEFAULT IS_NULLABLE DATA_TYPE \
             CHARACTER_MAXIMUM_LENGTH CHARACTER_OCTET_LENGTH NUMERIC_PRECISION \
             NUMERIC_PRECISION_RADIX NUMERIC_SCALE DATETIME_PRECISION DATA_TYPE_ALIAS COMMENT \
             IS_SELF_REFERENCING KIND"
        ),
        [
            "T|ID|1|0|NO|NUMBER|-|-|10|10|2|-|NUMBER(10,2)|-|NO|COLUMN",
            "T|NAME|2|-|YES|TEXT|20|80|-|-|-|-|VARCHAR(20)|who|NO|COLUMN",
            "T|NOTE|3|-|YES|TEXT|16777216|67108864|-|-|-|-|STRING|-|NO|COLUMN",
            "T|AT|4|-|YES|TIMESTAMP_NTZ|-|-|-|-|-|3|TIMESTAMP_NTZ(3)|-|NO|COLUMN",
            "T|D|5|-|YES|DATE|-|-|-|-|-|-|DATE|-|NO|COLUMN",
            "T|NUMBER|6|-|YES|NUMBER|-|-|38|10|0|-|-|-|NO|COLUMN",
        ]
    );
    let identity = select(
        &store,
        "COLUMNS",
        "IS_IDENTITY IDENTITY_GENERATION IDENTITY_START IDENTITY_INCREMENT IDENTITY_CYCLE \
         IDENTITY_ORDERED",
    );
    assert_eq!(identity[0], "NO|-|-|-|-|-");
    assert_eq!(identity[5], "YES|BY DEFAULT|5|-2|NO|YES");
}

#[test]
fn databases_and_sequences() {
    let store = store();
    assert_eq!(
        select(
            &store,
            "DATABASES",
            "DATABASE_NAME DATABASE_OWNER IS_TRANSIENT COMMENT CREATED LAST_ALTERED \
             RETENTION_TIME TYPE REPLICABLE_WITH_FAILOVER_GROUPS OWNER_ROLE_TYPE"
        ),
        ["DB|SYSADMIN|NO|-|created|created|1|STANDARD|UNSET|ROLE"]
    );
    let options = [("START", "5"), ("INCREMENT", "-2"), ("ORDER", "TRUE")];
    add(&store, "SEQUENCE", "SEQ", "", &options);
    // Recorded: a precision of 38, though NEXTVAL has 19.
    assert_eq!(
        select(
            &store,
            "SEQUENCES",
            "SEQUENCE_NAME DATA_TYPE NUMERIC_PRECISION NUMERIC_PRECISION_RADIX NUMERIC_SCALE \
             START_VALUE MINIMUM_VALUE MAXIMUM_VALUE NEXT_VALUE INCREMENT CYCLE_OPTION ORDERED"
        ),
        ["SEQ|NUMBER|38|10|0|5|-9223372036854775808|9223372036854775807|5|-2|NO|YES"]
    );
}

#[test]
fn stages_and_functions() {
    let store = store();
    add(&store, "STAGE", "A", "", &[]);
    let external = [("URL", "s3://bucket/x/"), ("DIRECTORY", "(ENABLE = FALSE)")];
    add(&store, "STAGE", "B", "", &external);
    add(
        &store,
        "STAGE",
        "C",
        "",
        &[("DIRECTORY", "(enable = true)")],
    );
    assert_eq!(
        select(
            &store,
            "STAGES",
            "STAGE_NAME STAGE_URL STAGE_TYPE STAGE_REGION ENDPOINT DIRECTORY_ENABLED"
        ),
        [
            "A|-|Internal Named|-|-|-",
            "B|s3://bucket/x/|External Named|-|-|false",
            "C|-|Internal Named|-|-|true",
        ]
    );
}

#[test]
fn functions_show_what_their_text_says() {
    use crate::routine::{
        ARGUMENTS, BODY, HANDLER, LANGUAGE, NULL_CALL, PACKAGES, RETURNS, RUNTIME_VERSION,
        VOLATILITY,
    };
    let store = store();
    let plain = [
        (ARGUMENTS, "(X NUMBER, Y VARCHAR)"),
        (RETURNS, "NUMBER(38,0)"),
        (BODY, "x + 1"),
    ];
    add(&store, "FUNCTION", "ADD_ONE", "(NUMBER, VARCHAR)", &plain);
    let js = [
        ("MODIFIERS", "SECURE"),
        (ARGUMENTS, "(A FLOAT)"),
        (RETURNS, "VARCHAR(10)"),
        (LANGUAGE, "JAVASCRIPT"),
        (BODY, "return 1;"),
        (VOLATILITY, "IMMUTABLE"),
        (NULL_CALL, "FALSE"),
    ];
    add(&store, "FUNCTION", "JS", "(FLOAT)", &js);
    let py = [
        (ARGUMENTS, "()"),
        (RETURNS, "TABLE (A NUMBER, B VARCHAR)"),
        (LANGUAGE, "PYTHON"),
        (HANDLER, "f"),
        (RUNTIME_VERSION, "3.11"),
        (PACKAGES, "('numpy')"),
    ];
    add(&store, "FUNCTION", "PY", "()", &py);
    assert_eq!(
        select(
            &store,
            "FUNCTIONS",
            "FUNCTION_NAME ARGUMENT_SIGNATURE DATA_TYPE CHARACTER_MAXIMUM_LENGTH \
             CHARACTER_OCTET_LENGTH NUMERIC_PRECISION NUMERIC_PRECISION_RADIX NUMERIC_SCALE \
             FUNCTION_LANGUAGE FUNCTION_DEFINITION VOLATILITY IS_NULL_CALL IS_SECURE HANDLER \
             RUNTIME_VERSION PACKAGES"
        ),
        [
            "ADD_ONE|(X NUMBER, Y VARCHAR)|NUMBER(38,0)|-|-|38|10|0|SQL|x + 1|VOLATILE|YES|NO\
             |-|-|-",
            "JS|(A FLOAT)|VARCHAR(10)|10|40|-|-|-|JAVASCRIPT|return 1;|IMMUTABLE|NO|YES|-|-|-",
            r#"PY|()|TABLE (A NUMBER, B VARCHAR)|-|-|-|-|-|PYTHON|-|VOLATILE|YES|NO|f|3.11|["numpy"]"#,
        ]
    );
}

#[test]
fn file_formats_show_the_defaults_of_their_type() {
    let store = store();
    let csv = [
        ("TYPE", "csv"),
        ("FIELD_DELIMITER", "|"),
        ("SKIP_HEADER", "1"),
        ("NULL_IF", "('a', 'it's')"),
        ("TRIM_SPACE", "TRUE"),
    ];
    add(&store, "FILE FORMAT", "A", "", &csv);
    add(&store, "FILE FORMAT", "B", "", &[]);
    for kind in ["JSON", "AVRO", "ORC", "PARQUET", "XML"] {
        add(&store, "FILE FORMAT", kind, "", &[("TYPE", kind)]);
    }
    // Recorded, but for the list and the options of A.
    assert_eq!(
        select(
            &store,
            "FILE_FORMATS",
            "FILE_FORMAT_NAME FILE_FORMAT_TYPE RECORD_DELIMITER FIELD_DELIMITER SKIP_HEADER \
             DATE_FORMAT TIME_FORMAT TIMESTAMP_FORMAT BINARY_FORMAT ESCAPE \
             ESCAPE_UNENCLOSED_FIELD TRIM_SPACE FIELD_OPTIONALLY_ENCLOSED_BY NULL_IF COMPRESSION \
             ERROR_ON_COLUMN_COUNT_MISMATCH"
        ),
        [
            r#"A|CSV|~|||1|AUTO|AUTO|AUTO|HEX|NONE|\|true|NONE|["a","it's"]|AUTO|true"#,
            "AVRO|AVRO|-|-|-|-|-|-|-|-|-|false|-|[]|AUTO|-",
            r#"B|CSV|~|,|0|AUTO|AUTO|AUTO|HEX|NONE|\|false|NONE|["\\N"]|AUTO|true"#,
            "JSON|JSON|-|-|-|AUTO|AUTO|AUTO|HEX|-|-|false|-|[]|AUTO|-",
            "ORC|ORC|-|-|-|-|-|-|-|-|-|false|-|[]|-|-",
            "PARQUET|PARQUET|-|-|-|-|-|-|-|-|-|false|-|[]|AUTO|-",
            "XML|XML|-|-|-|-|-|-|-|-|-|-|-|-|AUTO|-",
        ]
        .map(|line| line.replace('~', "\n"))
    );
}
