//! Mapping between the service's types and the driver wire format.

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use snowmock_core::{SfType, Value};
use snowmock_protocol::login::SessionInfo;
use snowmock_protocol::query::{
    DownloadResponseData, QueryResponseData, StageInfo, UploadResponseData, statement_type,
};
use snowmock_protocol::{ColumnMeta, NameValue, SfTypeName, encode};
use std::collections::BTreeMap;

use crate::client::Client;
use snowmock_core::{SfError, SfResult};
use snowmock_protocol::query::{BindValue, Binding};
use snowmock_service::{
    Bind, Column, Download, QueryOutcome, SessionContext, StatementKind, Upload,
};

/// Reported as `CLIENT_STAGE_ARRAY_BINDING_THRESHOLD`. Above that many bound
/// cells (rows × columns) drivers upload array binds to a temporary stage
/// instead of sending them inline. snowmock has no stages yet, so it reports a
/// threshold no request reaches. `i32::MAX` because JDBC reads it as an `int`.
const STAGE_ARRAY_BINDING_THRESHOLD: i32 = i32::MAX;

/// Session parameters reported to clients. Drivers use `TIMEZONE`, the
/// session's effective time zone, to render `TIMESTAMP_LTZ` values.
pub(crate) fn session_parameters(
    time_zone: &str,
    autocommit: bool,
    client: Client,
) -> Vec<NameValue> {
    let mut parameters = vec![
        NameValue::new("TIMEZONE", time_zone),
        NameValue::new("CLIENT_SESSION_KEEP_ALIVE", false),
        NameValue::new("CLIENT_SESSION_KEEP_ALIVE_HEARTBEAT_FREQUENCY", 3600),
        NameValue::new(
            "CLIENT_STAGE_ARRAY_BINDING_THRESHOLD",
            STAGE_ARRAY_BINDING_THRESHOLD,
        ),
    ];
    if client == Client::Jdbc {
        parameters.push(NameValue::new("AUTOCOMMIT", autocommit));
    }
    parameters
}

/// Session parameters sent at login as text, the form the service checks them
/// in: strings as they are, numbers and booleans spelled out. The order is
/// kept. Nulls, arrays and objects fit no parameter type, so they are dropped
/// here.
pub(crate) fn parameter_texts(sent: &[(String, serde_json::Value)]) -> Vec<(String, String)> {
    sent.iter()
        .filter_map(|(name, value)| {
            let text = match value {
                serde_json::Value::String(s) => s.clone(),
                serde_json::Value::Number(n) => n.to_string(),
                serde_json::Value::Bool(b) => b.to_string(),
                _ => return None,
            };
            Some((name.clone(), text))
        })
        .collect()
}

pub(crate) fn session_info(ctx: &SessionContext) -> SessionInfo {
    SessionInfo {
        database_name: ctx.database.clone(),
        schema_name: ctx.schema.clone(),
        warehouse_name: ctx.warehouse.clone(),
        role_name: Some(ctx.role.clone()),
    }
}

fn column_meta(col: &Column) -> ColumnMeta {
    let meta = match col.ty {
        SfType::Number { precision, scale } => ColumnMeta::fixed(&col.name, precision, scale),
        SfType::Float => ColumnMeta::real(&col.name),
        SfType::Varchar { length } => ColumnMeta::text(&col.name, length),
        SfType::Binary { length } => ColumnMeta::binary(&col.name, length),
        SfType::Boolean => ColumnMeta::boolean(&col.name),
        SfType::Date => ColumnMeta::date(&col.name),
        SfType::Time { scale } => ColumnMeta::time(&col.name, scale),
        SfType::TimestampNtz { scale } => {
            ColumnMeta::timestamp(&col.name, SfTypeName::TimestampNtz, scale)
        }
        SfType::TimestampLtz { scale } => {
            ColumnMeta::timestamp(&col.name, SfTypeName::TimestampLtz, scale)
        }
        SfType::TimestampTz { scale } => {
            ColumnMeta::timestamp(&col.name, SfTypeName::TimestampTz, scale)
        }
        SfType::Variant => ColumnMeta::semi_structured(&col.name, SfTypeName::Variant),
        SfType::Object => ColumnMeta::semi_structured(&col.name, SfTypeName::Object),
        SfType::Array => ColumnMeta::semi_structured(&col.name, SfTypeName::Array),
    };
    if col.nullable { meta } else { meta.not_null() }
}

/// The fractional-seconds scale of a time-like column type (9 otherwise).
fn scale_of(ty: SfType) -> u8 {
    match ty {
        SfType::Time { scale }
        | SfType::TimestampNtz { scale }
        | SfType::TimestampLtz { scale }
        | SfType::TimestampTz { scale } => scale,
        _ => 9,
    }
}

/// Encodes one value for a column of type `ty`.
fn encode_value(ty: SfType, value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::Number { unscaled, scale } => Some(encode::fixed(*unscaled, *scale)),
        Value::Float(f) => Some(encode::real(*f)),
        Value::Text(s) => Some(s.clone()),
        Value::Boolean(b) => Some(encode::boolean(*b)),
        Value::TimestampNtz(nanos) => Some(encode::timestamp(*nanos, scale_of(ty))),
        Value::Date(days) => Some(encode::date(*days)),
        Value::Time(nanos) => Some(encode::time(*nanos, scale_of(ty))),
        Value::Binary(bytes) => Some(encode::binary(bytes)),
        Value::TimestampTz {
            nanos,
            offset_minutes,
        } => Some(encode::timestamp_tz(*nanos, *offset_minutes, scale_of(ty))),
        Value::TimestampLtz(nanos) => {
            let scale = match ty {
                SfType::TimestampLtz { scale } => scale,
                _ => 9,
            };
            Some(encode::timestamp(*nanos, scale))
        }
    }
}

/// Converts the request's `bindings` (keyed `"1"`, `"2"`, ...) to service binds.
pub(crate) fn binds(
    bindings: Option<&BTreeMap<String, Binding>>,
) -> SfResult<BTreeMap<usize, Bind>> {
    let mut out = BTreeMap::new();
    for (key, b) in bindings.into_iter().flatten() {
        let position: usize = key
            .parse()
            .map_err(|_| SfError::not_supported(format!("named bind variable '{key}'")))?;
        let bind = match &b.value {
            BindValue::Scalar(v) => Bind::new(&b.bind_type, v.as_deref()),
            // Array binding (bulk INSERT): one value per row.
            BindValue::Array(values) => Bind::array(&b.bind_type, values.clone()),
        };
        out.insert(position, bind);
    }
    Ok(out)
}

/// The `statementTypeId` Snowflake reports for a kind of statement. Variants
/// snowmock does not tell apart (other object types or ALTER actions) get the
/// value recorded for the common case; see `docs/internals/catalog.md`.
fn statement_type_id(kind: StatementKind) -> u32 {
    match kind {
        StatementKind::Select => statement_type::SELECT,
        StatementKind::Insert => statement_type::INSERT,
        StatementKind::Update => statement_type::UPDATE,
        StatementKind::Delete => statement_type::DELETE,
        StatementKind::Merge => statement_type::MERGE,
        StatementKind::Truncate => statement_type::TRUNCATE_TABLE,
        StatementKind::CreateDatabase | StatementKind::CreateOther => statement_type::CREATE,
        StatementKind::CreateTable => statement_type::CREATE_TABLE,
        StatementKind::CreateRole => statement_type::CREATE_ROLE,
        StatementKind::CreateView => statement_type::CREATE_VIEW,
        StatementKind::AlterTableAddColumn => statement_type::ALTER_TABLE_ADD_COLUMN,
        StatementKind::AlterTableDropColumn => statement_type::ALTER_TABLE_DROP_COLUMN,
        StatementKind::AlterOther => statement_type::ALTER,
        StatementKind::Drop => statement_type::DROP,
        StatementKind::Undrop => statement_type::UNDROP,
        StatementKind::Use => statement_type::USE,
        StatementKind::Show => statement_type::SHOW,
        StatementKind::Describe => statement_type::DESCRIBE,
        StatementKind::Begin => statement_type::BEGIN,
        StatementKind::Commit => statement_type::COMMIT,
        StatementKind::Rollback => statement_type::ROLLBACK,
        StatementKind::SetVariable => statement_type::SET_VARIABLE,
        StatementKind::UnsetVariable => statement_type::UNSET_VARIABLE,
        StatementKind::AlterSession => statement_type::ALTER_SESSION,
        StatementKind::Put => statement_type::PUT,
        StatementKind::Get => statement_type::GET,
        StatementKind::List => statement_type::LIST,
        StatementKind::Remove => statement_type::REMOVE,
        StatementKind::CopyInto => statement_type::COPY,
        StatementKind::Unload => statement_type::UNLOAD,
        StatementKind::Grant => statement_type::GRANT,
        StatementKind::Revoke => statement_type::REVOKE,
    }
}

/// Builds the JSON result for a finished (or described) statement.
pub(crate) fn query_response(out: &QueryOutcome, client: Client) -> QueryResponseData {
    let statement_type_id = statement_type_id(out.kind);
    let mut data = QueryResponseData::json(
        out.query_id.clone(),
        out.columns.iter().map(column_meta).collect(),
        out.rows
            .iter()
            .map(|row| {
                row.iter()
                    .zip(&out.columns)
                    .map(|(v, c)| encode_value(c.ty, v))
                    .collect()
            })
            .collect(),
        statement_type_id,
        session_info(&out.context),
        out.finished_at.as_micros() / 1000,
    );
    data.parameters = session_parameters(&out.time_zone, out.autocommit, client);
    data.number_of_binds = u32::try_from(out.bind_count).unwrap_or(u32::MAX);
    data.array_bind_supported = out.array_bind_supported;
    data
}

/// The path that staged files are uploaded below (see [`crate::storage`]).
pub(crate) const STORAGE_PATH: &str = "/storage";

/// The answer to a `PUT`: the upload the driver is to make, to `base`, the
/// URL at which the driver reached this server.
pub(crate) fn upload_response(
    out: &QueryOutcome,
    upload: &Upload,
    base: &str,
    client: Client,
) -> UploadResponseData {
    let session = session_info(&out.context);
    let presigned_url = client
        .presigned_urls()
        .then(|| upload_url(upload, base, client));
    UploadResponseData {
        command: "UPLOAD".to_string(),
        src_locations: vec![upload.source.clone()],
        parallel: upload.parallel,
        auto_compress: upload.auto_compress,
        overwrite: upload.overwrite,
        source_compression: upload.source_compression.clone(),
        stage_info: StageInfo {
            presigned_url,
            ..stage_info(&upload.location, base, client)
        },
        query_id: out.query_id.clone(),
        statement_type_id: statement_type_id(out.kind),
        parameters: session_parameters(&out.time_zone, out.autocommit, client),
        final_database_name: session.database_name,
        final_schema_name: session.schema_name,
        final_warehouse_name: session.warehouse_name,
        final_role_name: session.role_name,
    }
}

/// The URL of the staged file `name` below `location`, for a driver that uses
/// it as it is.
fn file_url(base: &str, location: &str, name: &str) -> String {
    // Everything but the unreserved characters of a URL, and the separator.
    const ESCAPED: &AsciiSet = &NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'.')
        .remove(b'_')
        .remove(b'~')
        .remove(b'/');
    let key = format!("{location}/{name}");
    format!(
        "{base}{STORAGE_PATH}/{}",
        utf8_percent_encode(&key, ESCAPED)
    )
}

/// The URL that a driver which needs one uploads one file of `upload` to.
///
/// For most `PUT`s in SQL it asks again for each file, by the name in the
/// stage alone, and uses only those answers. The Python connector's
/// `write_pandas` doesn't, nor does its `PUT` after a `--` comment: all files go to the URL of the first answer.
/// For a pattern that would leave one file of many, so it gets a URL that is
/// not found and says why. `[` is also taken for a file's own name when there
/// is no directory, since `a[1].csv` is a common one.
fn upload_url(upload: &Upload, base: &str, client: Client) -> String {
    let source = upload.source.as_str();
    let drive = source.as_bytes().get(1) == Some(&b':');
    let local = drive || source.starts_with('/') || source.contains('\\');
    // `uploadStream` of JDBC takes names with directories.
    let (dir, name) = if client == Client::Jdbc && !local {
        ("", source)
    } else {
        source.rsplit_once(['/', '\\']).unwrap_or(("", source))
    };
    let one_file = if client == Client::Go {
        after_pattern(name)
    } else {
        let pattern = name.contains(['*', '?']) || (!dir.is_empty() && name.contains('['));
        (!pattern).then_some(name)
    };
    let Some(name) = one_file else {
        return format!("{base}/snowmock-needs-one-PUT-for-each-file-from-this-connector");
    };
    let mut url = file_url(base, &upload.location, name);
    if !upload.overwrite {
        url.push_str(crate::storage::ONLY_NEW);
    }
    url
}

/// The file's name in the `PUT` that the Go driver sends for one file, or
/// `None` when that isn't clear.
///
/// It means to replace the pattern by the name, but cuts from the pattern's
/// end only the characters that the name has too. So for `part_*.csv` it asks
/// for `part_*part_0.csv.gz`. What it leaves always ends with the last
/// wildcard, and the name begins with what the pattern begins with. Without
/// such a name, the wildcard is a character of the file's own name. With `[`
/// both can be possible: `*x[1]y1.csv.gz` is `y1.csv` or `x[1]y1.csv`.
fn after_pattern(name: &str) -> Option<&str> {
    let Some(first) = name.find(['*', '?', '[']) else {
        return Some(name);
    };
    let after = |last: Option<usize>| {
        let file = &name[last? + 1..];
        (!file.is_empty() && file.starts_with(&name[..first])).then_some(file)
    };
    let star = name.rfind(['*', '?']);
    let bracket = name.rfind(']').filter(|end| star < Some(*end));
    match (
        after(star),
        after(bracket).filter(|file| !file.starts_with('.')),
    ) {
        (Some(_), Some(_)) => None,
        (Some(file), None) | (None, Some(file)) => Some(file),
        (None, None) => Some(name),
    }
}

/// snowmock itself as the place of a stage's files, for a driver that
/// reached it at `base`.
fn stage_info(location: &str, base: &str, client: Client) -> StageInfo {
    // Not a secret: snowmock checks no credentials (SECURITY.md). With a
    // token such a driver would go to `end_point`, which it can't use.
    let token = (!client.presigned_urls())
        .then(|| ("GCS_ACCESS_TOKEN".to_string(), "snowmock".to_string()));
    StageInfo {
        location_type: "GCS".to_string(),
        location: location.to_string(),
        region: "snowmock".to_string(),
        end_point: format!("{base}{STORAGE_PATH}"),
        creds: token.into_iter().collect(),
        presigned_url: None,
        is_client_side_encrypted: false,
    }
}

/// The answer to a `GET`: the download the driver is to make, from `base`,
/// the URL at which the driver reached this server.
pub(crate) fn download_response(
    out: &QueryOutcome,
    download: &Download,
    base: &str,
    client: Client,
) -> DownloadResponseData {
    let session = session_info(&out.context);
    DownloadResponseData {
        command: "DOWNLOAD".to_string(),
        src_locations: download.files.clone(),
        local_location: download.target.clone(),
        parallel: download.parallel,
        stage_info: stage_info(&download.location, base, client),
        presigned_urls: client.presigned_urls().then(|| {
            let files = download.files.iter();
            files
                .map(|file| file_url(base, &download.location, file))
                .collect()
        }),
        query_id: out.query_id.clone(),
        statement_type_id: statement_type_id(out.kind),
        parameters: session_parameters(&out.time_zone, out.autocommit, client),
        final_database_name: session.database_name,
        final_schema_name: session.schema_name,
        final_warehouse_name: session.warehouse_name,
        final_role_name: session.role_name,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_parameters_become_text() {
        let sent = [
            ("TIMEZONE", serde_json::json!("Asia/Tokyo")),
            ("CLIENT_PREFETCH_THREADS", serde_json::json!(7)),
            ("AUTOCOMMIT", serde_json::json!(false)),
            ("QUERY_TAG", serde_json::Value::Null),
            ("LIST", serde_json::json!([1])),
            ("timezone", serde_json::json!("UTC")),
        ]
        .map(|(k, v)| (k.to_string(), v));
        let texts = parameter_texts(&sent);
        let expected = [
            ("TIMEZONE", "Asia/Tokyo"),
            ("CLIENT_PREFETCH_THREADS", "7"),
            ("AUTOCOMMIT", "false"),
            ("timezone", "UTC"),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string()));
        assert_eq!(texts, expected);
    }

    #[test]
    fn go_s_names_are_found_after_the_pattern() {
        for (sent, name) in [
            ("a.csv.gz", "a.csv.gz"),
            ("part_*part_0.csv.gz", "part_0.csv.gz"),
            ("*a.csv.gz", "a.csv.gz"),
            ("a?a1.csv.gz", "a1.csv.gz"),
            ("a[12]a1.csv.gz", "a1.csv.gz"),
            // A bracket or a wildcard in the file's own name.
            ("a*a[1].csv.gz", "a[1].csv.gz"),
            ("a[1].csv", "a[1].csv"),
            ("a*b.csv.gz", "a*b.csv.gz"),
            ("*a[1].csv.gz", "a[1].csv.gz"),
            ("a*[12]ax1.csv.gz", "ax1.csv.gz"),
            ("*", "*"),
        ] {
            assert_eq!(after_pattern(sent), Some(name), "{sent}");
        }
        for unclear in ["*[12]x1.csv.gz", "*x[1]y1.csv.gz", "a*a[12]aa1.csv.gz"] {
            assert_eq!(after_pattern(unclear), None, "{unclear}");
        }
    }

    #[test]
    fn values_encode_by_type() {
        assert_eq!(
            encode_value(
                SfType::TEXT,
                &Value::Number {
                    unscaled: 1250,
                    scale: 2
                }
            )
            .as_deref(),
            Some("12.50")
        );
        assert_eq!(
            encode_value(SfType::TEXT, &Value::Boolean(true)).as_deref(),
            Some("1")
        );
        assert_eq!(encode_value(SfType::TEXT, &Value::Null), None);
        // SHOW's created_on is TIMESTAMP_LTZ(3): seconds with three decimals.
        assert_eq!(
            encode_value(
                SfType::TimestampLtz { scale: 3 },
                &Value::TimestampLtz(1_700_000_000_123_456_789)
            )
            .as_deref(),
            Some("1700000000.123")
        );
        // TIMESTAMP_TZ: the instant, then the offset in minutes plus 1440.
        assert_eq!(
            encode_value(
                SfType::TimestampTz { scale: 3 },
                &Value::TimestampTz {
                    nanos: 1_700_000_000_123_456_789,
                    offset_minutes: -480
                }
            )
            .as_deref(),
            Some("1700000000.123 960")
        );
    }

    #[test]
    fn non_null_columns_are_marked() {
        let col = Column {
            name: "1".into(),
            ty: SfType::Number {
                precision: 1,
                scale: 0,
            },
            nullable: false,
        };
        let meta = column_meta(&col);
        assert!(!meta.nullable);
        assert_eq!(meta.precision, Some(1));
    }
}
