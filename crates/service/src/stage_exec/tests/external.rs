//! External stages: the definition is kept, the storage is never reached.

use super::Fixture;

#[test]
fn a_definition_is_kept_and_its_files_are_refused() {
    let f = Fixture::new();
    f.run("create stage ext url = 'S3://made-up-bucket/a/'");
    f.run("create stage az url = 'azure://made.blob.core.windows.net/c/'");
    f.run("create temporary stage passing url = 's3://made-up-bucket/'");
    f.run("alter stage ext set url = 's3://made-up-bucket/b/' credentials = (aws_role = 'r')");
    f.run("alter stage passing set url = 's3://made-up-bucket/c/'");
    for sql in [
        "list @ext",
        "remove @ext",
        "get @ext file:///tmp/",
        "put file:///tmp/a.csv @ext",
        "select $1 from @ext",
        "copy into t from @ext",
        "copy into @ext from t",
    ] {
        let error = f.error(sql);
        assert_eq!(error.code, "SNOWMOCK-0001", "{sql}: {error:?}");
        assert!(
            error.message.contains("external stage DB.PUBLIC.EXT")
                && error.message.contains("cloud storage"),
            "{sql}: {}",
            error.message
        );
    }
}

#[test]
fn a_location_snowflake_refuses_is_refused() {
    let f = Fixture::new();
    for (url, code, end) in [
        (
            "ftp://x/y",
            "001011",
            "invalid URL prefix found in: 'ftp://x/y'",
        ),
        ("", "001011", "invalid URL prefix found in: ''"),
        ("made/up", "001021", "invalid URL: made/up"),
        ("s3://", "091006", "periods '.'."),
        ("s3gov://made-up/", "098905", "is not allowed."),
    ] {
        for sql in [
            format!("create stage x url = '{url}'"),
            format!("alter stage if exists nowhere set url = '{url}'"),
        ] {
            let error = f.error(&sql);
            assert_eq!(error.code, code, "{sql}: {error:?}");
            assert!(error.message.ends_with(end), "{sql}: {}", error.message);
        }
    }
    for sql in [
        "create stage x url = 's3://made-up/' storage_integration = none_such",
        "create stage x storage_integration = none_such",
        "alter stage s set storage_integration = none_such",
    ] {
        let error = f.error(sql);
        assert_eq!(error.code, "002003", "{sql}: {error:?}");
        assert!(error.message.contains("Integration 'NONE_SUCH'"), "{sql}");
    }
    f.run("create storage integration made type = external_stage enabled = true");
    f.run("create stage x url = 's3://made-up/' storage_integration = made");
}

#[test]
fn an_internal_stage_has_no_location_to_change() {
    let f = Fixture::new();
    for set in [
        "url = 's3://made-up/'",
        "credentials = (aws_role = 'r')",
        "encryption = (type = 'SNOWFLAKE_SSE')",
    ] {
        let error = f.error(&format!("alter stage s set {set}"));
        assert_eq!(error.code, "001062", "{set}: {error:?}");
    }
    f.run("create stage ext url = 's3://made-up/'");
    for sql in [
        "alter stage ext unset url",
        "alter stage s unset credentials",
    ] {
        let error = f.error(sql);
        assert_eq!(error.message, "Unsupported feature 'UNSET'.", "{sql}");
    }
}
