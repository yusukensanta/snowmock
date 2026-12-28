//! Functions and procedures that v0.14.13 stored (#945). The rows are those
//! that its released binary wrote for the `CREATE` statements beside them.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;

use snowmock_catalog::{
    CatalogObject, CreateMode, Database, MemoryStore, MetadataStore, ObjectKey, Schema, SqliteStore,
};
use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

/// Kind, name, stored signature and stored text.
const ROWS: &[(&str, &str, &str, &str)] = &[
    // fd(x int default 2, y array default [1])
    (
        "FUNCTION",
        "FD",
        "(NUMBER, ARRAY)",
        "returns int language javascript as 'return 1;'",
    ),
    // p1(a float)
    (
        "PROCEDURE",
        "P1",
        "(FLOAT)",
        "returns varchar language javascript as $$ return 'x'; $$",
    ),
    // fv(x vector(float,3))
    ("FUNCTION", "FV", "(VECTOR(FLOAT,3))", "returns int as '1'"),
    // fq(x varchar, y double precision default 1, z timestamp with time zone)
    (
        "FUNCTION",
        "FQ",
        "(VARCHAR, DOUBLE PRECISION DEFAULT 1, TIMESTAMP_TZ)",
        "returns table (a int, b varchar) comment='c one' as $$ select 1, 'it''s' $$",
    ),
    // fs(a int) ... as 'select ''q'' || a'
    (
        "FUNCTION",
        "FS",
        "(NUMBER)",
        "returns varchar strict immutable as 'select 'q' || a'",
    ),
    // fc("my arg" int) ... execute as caller
    (
        "PROCEDURE",
        "FC",
        r#"(ARG" INT)"#,
        "returns int language sql execute as caller as 'begin return 1; end'",
    ),
];

fn key(kind: &str, name: &str, signature: &str) -> ObjectKey {
    ObjectKey {
        kind: kind.into(),
        database: Some("D".into()),
        schema: Some("PUBLIC".into()),
        name: name.into(),
        signature: signature.into(),
    }
}

fn old(store: &dyn MetadataStore, kind: &str, name: &str, signature: &str, definition: &str) {
    let object = CatalogObject {
        key: key(kind, name, signature),
        subtype: None,
        created_on: Timestamp::from_micros(0),
        owner: "PUBLIC".into(),
        comment: None,
        properties: BTreeMap::new(),
        definition: Some(definition.into()),
    };
    store.create_object(object, CreateMode::Fail).unwrap();
}

/// As [`old`], made at a time of its own.
fn made(store: &dyn MetadataStore, name: &str, signature: &str, definition: &str, at: i64) {
    old(store, "FUNCTION", name, signature, definition);
    let key = key("FUNCTION", name, signature);
    let mut object = store.object(&key).unwrap().unwrap();
    object.created_on = Timestamp::from_micros(at);
    store.update_object(&key, object).unwrap();
}

fn definition(s: &Session, name: &str) -> Vec<String> {
    let sql = format!("select * from information_schema.functions where function_name = '{name}'");
    s.rows(&sql, &["FUNCTION_DEFINITION"])
}

fn seed(store: &dyn MetadataStore) {
    let database = Database {
        name: "D".into(),
        created_on: Timestamp::from_micros(0),
        owner: "PUBLIC".into(),
        comment: None,
        transient: false,
        retention_days: None,
    };
    store.create_database(database, CreateMode::Fail).unwrap();
    let schema = Schema {
        database: "D".into(),
        name: "PUBLIC".into(),
        created_on: Timestamp::from_micros(0),
        owner: "PUBLIC".into(),
        comment: None,
        transient: false,
        retention_days: None,
    };
    store.create_schema(schema, CreateMode::Fail).unwrap();
    for (kind, name, signature, definition) in ROWS {
        old(store, kind, name, signature, definition);
    }
}

struct Session {
    svc: Service,
    token: String,
}

impl Session {
    fn over(store: Arc<dyn MetadataStore>) -> Self {
        let clock = VirtualClock::starting_at(Timestamp::from_micros(0));
        let svc = Service::with_catalog(Arc::new(clock), store);
        let credentials = Credentials {
            account: None,
            user: Some("tester".into()),
        };
        let login = svc.login(&credentials, &RequestedContext::default());
        let token = login.unwrap().session_token;
        svc.execute(&token, "use schema d.public").unwrap();
        Self { svc, token }
    }

    /// The rows, each as the named columns.
    fn rows(&self, sql: &str, columns: &[&str]) -> Vec<String> {
        let out = match self.svc.execute(&self.token, sql) {
            Ok(out) => out,
            Err(e) => return vec![e.error.code],
        };
        let at = |name: &&str| out.columns.iter().position(|c| c.name == **name).unwrap();
        let at: Vec<usize> = columns.iter().map(at).collect();
        let cell = |value: &Value| match value {
            Value::Text(text) => text.clone(),
            Value::Null => "NULL".into(),
            other => format!("{other:?}"),
        };
        let row = |row: &Vec<Value>| {
            let cells: Vec<String> = at.iter().map(|i| cell(&row[*i])).collect();
            cells.join("|")
        };
        out.rows.iter().map(row).collect()
    }
}

#[test]
fn they_are_listed_with_what_their_text_says() {
    let store = Arc::new(MemoryStore::default());
    seed(store.as_ref());
    let s = Session::over(store);
    let columns = [
        "FUNCTION_NAME",
        "ARGUMENT_SIGNATURE",
        "DATA_TYPE",
        "FUNCTION_LANGUAGE",
        "FUNCTION_DEFINITION",
    ];
    let listed = s.rows(
        "select * from information_schema.functions order by function_name",
        &columns,
    );
    assert_eq!(
        listed,
        [
            "FD|(NUMBER, ARRAY)|NUMBER(38,0)|JAVASCRIPT|return 1;",
            "FQ|(VARCHAR, FLOAT, TIMESTAMP_TZ)|TABLE (A NUMBER, B VARCHAR)|SQL| select 1, 'it''s' ",
            "FS|(NUMBER)|VARCHAR(134217728)|SQL|select 'q' || a",
            "FV|(VECTOR(FLOAT, 3))|NUMBER(38,0)|SQL|1",
        ]
    );
    let arguments = s.rows("show user functions in schema", &["name", "arguments"]);
    assert_eq!(
        arguments[1],
        "FQ|FQ(VARCHAR, DEFAULT FLOAT, TIMESTAMP_TZ) RETURN TABLE (A NUMBER, B VARCHAR)"
    );
    let procedures = s.rows(
        "select * from information_schema.procedures order by procedure_name",
        &["PROCEDURE_NAME", "ARGUMENT_SIGNATURE", "PROCEDURE_LANGUAGE"],
    );
    assert_eq!(procedures, ["FC|(NUMBER)|SQL", "P1|(FLOAT)|JAVASCRIPT"]);
}

#[test]
fn one_with_a_vector_argument_is_found_and_dropped() {
    let store = Arc::new(MemoryStore::default());
    seed(store.as_ref());
    let s = Session::over(store);
    s.rows("drop function fv(vector(float, 3))", &[]);
    assert_eq!(
        s.rows("describe function fv(vector(float,3))", &[]),
        ["002003"]
    );
    let names = s.rows("show user functions in schema", &["name"]);
    assert!(!names.contains(&"FV".to_string()), "{names:?}");
}

/// A call stays refused: the names of the arguments were not kept.
#[test]
fn a_call_still_asks_to_create_it_again() {
    let store = Arc::new(MemoryStore::default());
    seed(store.as_ref());
    let s = Session::over(store);
    assert_eq!(s.rows("select fs(1)", &[]), ["SNOWMOCK-0001"]);
}

/// `CREATE OR REPLACE` with the `VECTOR` argument added a second one beside it.
#[test]
fn the_one_that_was_created_again_is_kept() {
    let store = Arc::new(MemoryStore::default());
    seed(store.as_ref());
    store
        .drop_object(
            &key("FUNCTION", "FV", "(VECTOR(FLOAT,3))"),
            Timestamp::from_micros(1),
        )
        .unwrap();
    let s = Session::over(store.clone());
    s.rows(
        "create function fv(x vector(float, 3)) returns int as '2'",
        &[],
    );
    old(
        store.as_ref(),
        "FUNCTION",
        "FV",
        "(VECTOR(FLOAT,3))",
        "returns int as '1'",
    );
    let s = Session::over(store);
    let listed = s.rows(
        "select * from information_schema.functions where function_name = 'FV'",
        &["FUNCTION_DEFINITION"],
    );
    assert_eq!(listed, ["2"]);
}

#[test]
fn what_is_read_again_is_the_same() {
    let dir = std::env::temp_dir().join(format!("snowmock-old-routines-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("metadata.sqlite3");
    let open = || Arc::new(SqliteStore::open(&path).unwrap());
    seed(open().as_ref());
    drop(Session::over(open()));
    let first = open().objects("FUNCTION", None, None).unwrap();
    drop(Session::over(open()));
    assert_eq!(open().objects("FUNCTION", None, None).unwrap(), first);
    let fv = key("FUNCTION", "FV", "(VECTOR(FLOAT, 3))");
    assert!(open().object(&fv).unwrap().is_some());
    std::fs::remove_dir_all(dir).unwrap();
}

/// Going back to v0.14.13 and making it there again doesn't take the place of
/// one that can be called.
#[test]
fn one_made_since_stays_beside_a_later_old_one() {
    let store = Arc::new(MemoryStore::default());
    seed(store.as_ref());
    let s = Session::over(store.clone());
    s.rows(
        "create function g(x vector(float, 3)) returns int as '2'",
        &[],
    );
    let later = 1_000_000;
    made(
        store.as_ref(),
        "G",
        "(VECTOR(FLOAT,3))",
        "returns int as '1'",
        later,
    );
    let s = Session::over(store);
    assert_eq!(definition(&s, "G"), ["2"]);
}

/// Two spellings of one signature, both stored before: the one made last stays,
/// whichever of the two sorts first.
#[test]
fn of_two_old_ones_the_one_made_last_stays() {
    for (first, second) in [
        ("(NUMBER)", r#"(B" INT)"#),
        (r#"(B" INT)"#, "(NUMBER)"),
        ("(VECTOR(FLOAT, 3))", "(VECTOR (FLOAT,3))"),
        ("(VECTOR (FLOAT,3))", "(VECTOR(FLOAT, 3))"),
    ] {
        let store = Arc::new(MemoryStore::default());
        seed(store.as_ref());
        made(store.as_ref(), "F", first, "returns int as 'older'", 1);
        made(store.as_ref(), "F", second, "returns int as 'newer'", 2);
        let s = Session::over(store);
        assert_eq!(definition(&s, "F"), ["newer"], "{first} then {second}");
    }
}

/// What the old parser left in front of the body: comments, and a quote that
/// lost its double.
#[test]
fn a_comment_or_a_quote_in_front_of_the_body_is_passed_over() {
    let store = Arc::new(MemoryStore::default());
    seed(store.as_ref());
    for (name, definition) in [
        (
            "C1",
            "returns int -- runs as is\n language javascript as 'return 1'",
        ),
        (
            "C2",
            "returns int /* don't, as said */ language javascript as 'return 1'",
        ),
        (
            "C3",
            "returns int language javascript comment='it's' as 'return 1'",
        ),
        (
            "C4",
            "returns int language javascript as /* body */ 'return 1'",
        ),
    ] {
        old(store.as_ref(), "FUNCTION", name, "(NUMBER)", definition);
    }
    // Where the text can't be read at all, the signature still is.
    old(
        store.as_ref(),
        "FUNCTION",
        "C5",
        "(VECTOR(FLOAT,3))",
        "returns int comment='a' b' as '1'",
    );
    let s = Session::over(store);
    let listed = s.rows(
        "select * from information_schema.functions where function_name like 'C_' \
         and function_name <> 'C5' order by function_name",
        &["FUNCTION_LANGUAGE", "FUNCTION_DEFINITION"],
    );
    assert_eq!(listed, ["JAVASCRIPT|return 1"; 4]);
    let comment = "select * from information_schema.functions where function_name = 'C3'";
    assert_eq!(s.rows(comment, &["COMMENT"]), ["it's"]);
    s.rows("drop function c5(vector(float, 3))", &[]);
    assert_eq!(
        s.rows("describe function c5(vector(float,3))", &[]),
        ["002003"]
    );
}
