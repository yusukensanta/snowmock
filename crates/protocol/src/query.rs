//! `POST /queries/v1/query-request`.
//!
//! The body carries the SQL text and optional bind values; the response carries
//! the column metadata, the rows as a JSON `rowset`, and the session context
//! after the statement ran (a `USE DATABASE` changes `finalDatabaseName`).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::NameValue;
use crate::login::SessionInfo;
use crate::rowtype::ColumnMeta;

/// URL query parameters of a query request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueryQuery {
    /// Client-generated id, reused when the driver retries the same request.
    pub request_id: Option<String>,
    /// How often the request was sent before, as the Python connector says.
    pub retry_count: Option<String>,
    /// `true` on a request of the SQL API that is sent again.
    pub retry: Option<String>,
}

impl QueryQuery {
    /// Whether the client says that it sent this request before.
    #[must_use]
    pub fn is_resent(&self) -> bool {
        let again = |count: &String| count.parse::<u64>().is_ok_and(|count| count > 0);
        self.retry_count.as_ref().is_some_and(again) || self.retry.as_deref() == Some("true")
    }
}

/// One bind variable. Keys of the bindings map are positions as strings (`"1"`, `"2"`, …).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct Binding {
    /// Snowflake bind type, for example `FIXED`, `TEXT`, `TIMESTAMP_NTZ`.
    #[serde(rename = "type")]
    pub bind_type: String,
    /// A single value, or one value per row for array binds; `None` is SQL NULL.
    pub value: BindValue,
}

/// The value of a [`Binding`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum BindValue {
    /// One value. Drivers send everything as text.
    Scalar(Option<String>),
    /// One value per row (array binding, used for bulk INSERT).
    Array(Vec<Option<String>>),
}

/// Query request body. Unknown fields are ignored.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueryRequest {
    /// The SQL text (may contain several statements when multi-statement is enabled).
    pub sql_text: String,
    /// Return immediately with a query id instead of waiting for the result.
    #[serde(default)]
    pub async_exec: bool,
    /// Only compile the statement and return its column metadata.
    #[serde(default)]
    pub describe_only: bool,
    /// Bind variables by position.
    #[serde(default)]
    pub bindings: Option<BTreeMap<String, Binding>>,
    /// Where the driver has uploaded array binds as CSV files, instead of
    /// sending `bindings`: `@SYSTEM$BIND/<id>`.
    #[serde(default)]
    pub bind_stage: Option<String>,
    /// Statement-level parameters, such as `MULTI_STATEMENT_COUNT`.
    #[serde(default)]
    pub parameters: BTreeMap<String, serde_json::Value>,
    /// Set by drivers for their own internal queries.
    #[serde(default)]
    pub is_internal: bool,
}

/// `statementTypeId` values. The top hex digit is the statement's family
/// (`0x1000` query, `0x3000` DML, `0x4000` session commands, `0x5000`
/// transaction control, `0x6000` DDL), and the next digit its class within
/// the family. Drivers branch on both: the Python connector 5.x uses the
/// family and the SHOW/DESCRIBE classes to decide whether a statement returns
/// rows; the Node.js driver checks for DML.
///
/// Values documented as recorded were captured from Snowflake (#99, #116);
/// the others are not verified (see `docs/internals/catalog.md`).
pub mod statement_type {
    /// SELECT and other row-returning queries. Recorded.
    pub const SELECT: u32 = 0x1000;
    /// A block of Snowflake Scripting. Recorded.
    pub const BLOCK: u32 = 0x9000;
    /// A request of several statements. Recorded.
    pub const MULTI_STATEMENT: u32 = 0xA000;
    /// INSERT. Recorded.
    pub const INSERT: u32 = 0x3100;
    /// UPDATE. Recorded.
    pub const UPDATE: u32 = 0x3200;
    /// DELETE. Recorded.
    pub const DELETE: u32 = 0x3300;
    /// MERGE. Recorded; snowmock does not support the statement yet.
    pub const MERGE: u32 = 0x3400;
    /// Multi-table INSERT.
    pub const MULTI_TABLE_INSERT: u32 = 0x3500;
    /// `ALTER SESSION`.
    pub const ALTER_SESSION: u32 = 0x4100;
    /// `USE` (recorded for DATABASE, SCHEMA, ROLE and WAREHOUSE).
    pub const USE: u32 = 0x4300;
    /// `SHOW` (recorded for TABLES, DATABASES, SCHEMAS, WAREHOUSES,
    /// PARAMETERS, USERS, ROLES and VIEWS).
    pub const SHOW: u32 = 0x4400;
    /// `DESCRIBE` (recorded for TABLE, WAREHOUSE, DATABASE, SCHEMA and VIEW).
    pub const DESCRIBE: u32 = 0x4500;
    /// `COMMIT`. Recorded.
    pub const COMMIT: u32 = 0x5100;
    /// `ROLLBACK`. Recorded.
    pub const ROLLBACK: u32 = 0x5200;
    /// `BEGIN`. Recorded.
    pub const BEGIN: u32 = 0x5400;
    /// `CREATE` of most object types (recorded for DATABASE, SCHEMA and
    /// WAREHOUSE).
    pub const CREATE: u32 = 0x6100;
    /// `CREATE TABLE`. Recorded.
    pub const CREATE_TABLE: u32 = 0x6101;
    /// `CREATE ROLE`. Recorded.
    pub const CREATE_ROLE: u32 = 0x6105;
    /// `CREATE VIEW`. Recorded.
    pub const CREATE_VIEW: u32 = 0x6114;
    /// `ALTER` of most object types (recorded for `ALTER WAREHOUSE ... SET`
    /// and `ALTER DATABASE ... SET`).
    pub const ALTER: u32 = 0x6200;
    /// `ALTER TABLE ... ADD COLUMN`. Recorded.
    pub const ALTER_TABLE_ADD_COLUMN: u32 = 0x6202;
    /// `ALTER TABLE ... DROP COLUMN`. Recorded.
    pub const ALTER_TABLE_DROP_COLUMN: u32 = 0x6203;
    /// `TRUNCATE TABLE`. Recorded.
    pub const TRUNCATE_TABLE: u32 = 0x6210;
    /// `ALTER TABLE ... RENAME COLUMN`. Recorded.
    pub const ALTER_TABLE_RENAME_COLUMN: u32 = 0x6402;
    /// `DROP` (recorded for TABLE, DATABASE, SCHEMA and VIEW; a role has its own).
    pub const DROP: u32 = 0x6300;
    /// `DROP ROLE`. Recorded.
    pub const DROP_ROLE: u32 = 0x6305;
    /// `ALTER ROLE ... RENAME TO`. Recorded.
    pub const ALTER_ROLE_RENAME: u32 = 0x640B;
    /// `GRANT` (recorded for GRANT ROLE).
    pub const GRANT: u32 = 0x6600;
    /// `REVOKE` (recorded for REVOKE ROLE).
    pub const REVOKE: u32 = 0x6700;
    /// `UNDROP` (recorded for TABLE and SCHEMA).
    pub const UNDROP: u32 = 0x6800;
    /// `SET` of a session variable.
    pub const SET_VARIABLE: u32 = 0x6901;
    /// `UNSET` of a session variable.
    pub const UNSET_VARIABLE: u32 = 0x6902;
    /// `COPY INTO <table>`. Not recorded: the value the JDBC driver's
    /// `SFStatementType` has for it, like the two below.
    pub const COPY: u32 = 0x3600;
    /// `COPY INTO <location>`, from the same list.
    pub const UNLOAD: u32 = 0x3700;
    /// `PUT`. The answer that has the driver upload has none (recorded).
    pub const PUT: u32 = 0x7102;
    /// `LIST`: that of a `SHOW`. Recorded.
    pub const LIST: u32 = SHOW;
    /// `GET`. The answer that has the driver download has none (recorded).
    pub const GET: u32 = 0x7101;
    /// `REMOVE`: none of the families. Recorded.
    pub const REMOVE: u32 = 0;
}

/// `data` of a successful query response in the JSON result format.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QueryResponseData {
    /// Session parameters that affect how the client decodes values.
    pub parameters: Vec<NameValue>,
    /// Column metadata.
    pub rowtype: Vec<ColumnMeta>,
    /// Rows; each value is a string in the column's encoding, or null.
    pub rowset: Vec<Vec<Option<String>>>,
    /// Total rows in the result.
    pub total: u64,
    /// Rows included in this response (all of them, until chunking is added).
    pub returned: u64,
    /// Query id, as shown in `QUERY_HISTORY`.
    pub query_id: String,
    /// Not used by snowmock.
    pub database_provider: Option<String>,
    /// Database after the statement ran.
    pub final_database_name: Option<String>,
    /// Schema after the statement ran.
    pub final_schema_name: Option<String>,
    /// Warehouse after the statement ran.
    pub final_warehouse_name: Option<String>,
    /// Role after the statement ran.
    pub final_role_name: Option<String>,
    /// Number of bind variables in the statement.
    pub number_of_binds: u32,
    /// Whether array binding can be used with this statement.
    pub array_bind_supported: bool,
    /// Kind of statement; see [`statement_type`].
    pub statement_type_id: u32,
    /// Result format version; 1 selects the current `TIMESTAMP_TZ` encoding.
    pub version: u32,
    /// Server time when the result was sent, in milliseconds since the epoch.
    pub send_result_time: i64,
    /// Always `json` for now; Arrow results come with the Python driver (M4).
    pub query_result_format: String,
    /// The query ids of the statements of a request of several, `,` between them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_ids: Option<String>,
    /// Their `statementTypeId`s, in the same order.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_types: Option<String>,
}

impl QueryResponseData {
    /// A complete, single-chunk JSON result.
    #[must_use]
    pub fn json(
        query_id: String,
        rowtype: Vec<ColumnMeta>,
        rowset: Vec<Vec<Option<String>>>,
        statement_type_id: u32,
        context: SessionInfo,
        sent_at_millis: i64,
    ) -> Self {
        let rows = rowset.len() as u64;
        Self {
            parameters: Vec::new(),
            rowtype,
            rowset,
            total: rows,
            returned: rows,
            query_id,
            database_provider: None,
            final_database_name: context.database_name,
            final_schema_name: context.schema_name,
            final_warehouse_name: context.warehouse_name,
            final_role_name: context.role_name,
            number_of_binds: 0,
            array_bind_supported: false,
            statement_type_id,
            version: 1,
            send_result_time: sent_at_millis,
            query_result_format: "json".to_string(),
            result_ids: None,
            result_types: None,
        }
    }
}

/// Where and how a driver uploads the files of a `PUT`, or downloads those
/// of a `GET`: the `stageInfo` of the answer. snowmock names itself as a Google Cloud Storage endpoint,
/// because that protocol is one plain HTTP request per file, and every field
/// here is one that drivers read for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StageInfo {
    /// Always `GCS`.
    pub location_type: String,
    /// `<bucket>/<path>`: with the file's name appended, the path of the
    /// upload below `end_point`.
    pub location: String,
    /// A region, which drivers require and snowmock has no use for.
    pub region: String,
    /// The URL that the upload goes to, in place of Google's.
    pub end_point: String,
    /// `GCS_ACCESS_TOKEN`: sent as the bearer token of the upload. Empty for
    /// a driver that is to use `presigned_url`.
    pub creds: BTreeMap<String, String>,
    /// The URL of one upload, complete, for drivers that can't use
    /// `end_point`. They send the `PUT` again for each file, with the name it
    /// is to have in the stage, and upload the file to the URL of that answer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub presigned_url: Option<String>,
    /// Always false: the files are stored as they are sent.
    pub is_client_side_encrypted: bool,
}

/// `data` of the answer to a `PUT`: no rows, but what the driver is to do.
/// It uploads the files and makes the statement's result itself.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UploadResponseData {
    /// Always `UPLOAD`.
    pub command: String,
    /// The local files or patterns to upload.
    #[serde(rename = "src_locations")]
    pub src_locations: Vec<String>,
    /// How many files the driver may upload at once.
    pub parallel: u32,
    /// Whether the driver gzips files that aren't compressed.
    pub auto_compress: bool,
    /// Whether a file that is already staged is replaced.
    pub overwrite: bool,
    /// How the local files are compressed, e.g. `auto_detect`.
    pub source_compression: String,
    /// Where the files go.
    pub stage_info: StageInfo,
    /// Id of the `PUT`.
    pub query_id: String,
    /// Session parameters, as in every answer.
    pub parameters: Vec<NameValue>,
    /// Current database after the statement.
    pub final_database_name: Option<String>,
    /// Current schema after the statement.
    pub final_schema_name: Option<String>,
    /// Current warehouse after the statement.
    pub final_warehouse_name: Option<String>,
    /// Current role after the statement.
    pub final_role_name: Option<String>,
}

/// `data` of the answer to a `GET` that found files: no rows, but what the
/// driver is to do. It downloads the files and makes the statement's result
/// itself.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadResponseData {
    /// Always `DOWNLOAD`.
    pub command: String,
    /// The staged files to download, as paths below the stage's location.
    #[serde(rename = "src_locations")]
    pub src_locations: Vec<String>,
    /// The local directory the files go to.
    pub local_location: String,
    /// How many files the driver may download at once.
    pub parallel: u32,
    /// Where the files are.
    pub stage_info: StageInfo,
    /// The URL of each of `src_locations`, for drivers that can't use the
    /// `end_point` of `stage_info`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub presigned_urls: Option<Vec<String>>,
    /// Id of the `GET`.
    pub query_id: String,
    /// Session parameters, as in every answer.
    pub parameters: Vec<NameValue>,
    /// Current database after the statement.
    pub final_database_name: Option<String>,
    /// Current schema after the statement.
    pub final_schema_name: Option<String>,
    /// Current warehouse after the statement.
    pub final_warehouse_name: Option<String>,
    /// Current role after the statement.
    pub final_role_name: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Envelope, encode};

    #[test]
    #[allow(clippy::unwrap_used)]
    fn parses_node_query_body_with_binds() {
        // Shape built by the Node.js driver's `sendRequestPreExec` and `buildBindsMap`.
        let body = r#"{
          "disableOfflineChunks": false,
          "sqlText": "select ? as A, ? as B",
          "bindings": {
            "1": { "type": "FIXED", "value": "42" },
            "2": { "type": "TEXT", "value": null }
          },
          "queryContextDTO": { "entries": [] }
        }"#;
        let req: QueryRequest = serde_json::from_str(body).unwrap();
        assert_eq!(req.sql_text, "select ? as A, ? as B");
        let b = req.bindings.unwrap();
        assert_eq!(b["1"].value, BindValue::Scalar(Some("42".into())));
        assert_eq!(b["2"].value, BindValue::Scalar(None));
        assert!(!req.async_exec);
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn parses_a_bind_stage() {
        let req: QueryRequest = serde_json::from_str(
            r#"{"sqlText":"insert into t values (?)","bindStage":"@SYSTEM$BIND/1"}"#,
        )
        .unwrap();
        assert_eq!(req.bind_stage.as_deref(), Some("@SYSTEM$BIND/1"));
        assert_eq!(req.bindings, None);
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn parses_array_binds() {
        let req: QueryRequest = serde_json::from_str(
            r#"{"sqlText":"insert into t values (?)","bindings":{"1":{"type":"TEXT","value":["a",null,"c"]}}}"#,
        )
        .unwrap();
        assert_eq!(
            req.bindings.unwrap()["1"].value,
            BindValue::Array(vec![Some("a".into()), None, Some("c".into())])
        );
    }

    #[test]
    fn select_one_response_shape() {
        let data = QueryResponseData::json(
            "01b9a2c4-0000-0000-0000-000000000001".into(),
            vec![crate::ColumnMeta::fixed("1", 1, 0).not_null()],
            vec![vec![Some(encode::fixed(1, 0))]],
            statement_type::SELECT,
            SessionInfo {
                database_name: None,
                schema_name: None,
                warehouse_name: None,
                role_name: Some("PUBLIC".into()),
            },
            1_700_000_000_000,
        );
        insta::assert_json_snapshot!(Envelope::ok(data));
    }
}
