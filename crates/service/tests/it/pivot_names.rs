//! The columns of `PIVOT` values without an alias, as Snowflake names them (#766).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

fn session() -> (Service, String) {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        1_798_200_000_000_000,
    ))));
    let token = svc
        .login(
            &Credentials {
                account: None,
                user: Some("pivot".into()),
            },
            &RequestedContext::default(),
        )
        .unwrap()
        .session_token;
    (svc, token)
}

/// The names of the value columns of a `PIVOT` over one row of a key like `sample`.
fn names(sample: &str, values: &str) -> Vec<String> {
    let (svc, token) = session();
    let sql =
        format!("select * from (select {sample} as k, 5 as a) pivot (sum(a) for k in ({values}))");
    let out = svc
        .execute(&token, &sql)
        .unwrap_or_else(|e| panic!("{sql}: {}", e.error.message));
    out.columns.iter().map(|c| c.name.clone()).collect()
}

#[test]
fn casts_to_dates_and_times() {
    assert_eq!(
        names(
            "'2024-01-01'::date",
            "'2024-01-01'::date, cast('2024-02-01' as date), date '2024-03-01', \
             to_date('2024-04-01'), date_trunc('month', '2024-09-15'::date), \
             dateadd(day, 1, '2024-07-01'::date), try_cast('2025-01-01' as date)"
        ),
        [
            "CAST('2024-01-01' AS DATE)",
            "CAST('2024-02-01' AS DATE)",
            "TO_DATE('2024-03-01')",
            "TO_DATE('2024-04-01')",
            "DATE_TRUNC('month', CAST('2024-09-15' AS DATE))",
            "DATEADD(DAY, 1, CAST('2024-07-01' AS DATE))",
            "TRY_CAST('2025-01-01')",
        ]
    );
    assert_eq!(
        names(
            "'2024-01-01'::timestamp_ntz",
            "'2024-01-01'::timestamp_ntz, '2024-02-01'::timestamp, \
             timestamp '2024-04-01 00:00:00', to_timestamp('2024-05-01')"
        ),
        [
            "CAST('2024-01-01' AS TIMESTAMP_NTZ(9))",
            "CAST('2024-02-01' AS TIMESTAMP_NTZ(9))",
            "TO_TIMESTAMP('2024-04-01 00:00:00')",
            "TO_TIMESTAMP('2024-05-01')",
        ]
    );
}

#[test]
fn calls_and_case() {
    assert_eq!(
        names(
            "'a'",
            "lower('A'), trim(' a '), trim('xqx', 'x'), substr('abcd', 2), \
             substring('abc', 2, 1), left('abc', 1), lower(upper('Mm')), \
             case when 1=2 then 'p' when 2=2 then 'q' else 'r' end, \
             case 'b' when 'a' then 's' when 'b' then 'u' end"
        ),
        [
            "LOWER('A')",
            "TRIM(' a ')",
            "TRIM('xqx', 'x')",
            "SUBSTR('abcd', 2)",
            "SUBSTRING('abc', 2, 1)",
            "LEFT('abc', 1)",
            "LOWER(UPPER('Mm'))",
            "CASE(1 = 2, 'p', 2 = 2, 'q', 'r')",
            "CASE('b', 'a', 's', 'b', 'u', null)",
        ]
    );
}

#[test]
fn char_without_a_length_holds_one_character() {
    assert_eq!(
        names("'a'", "'a'::char, 'b'::string, 'c'::varchar(3)"),
        [
            "CAST('a' AS VARCHAR(1))",
            "CAST('b' AS VARCHAR(134217728))",
            "CAST('c' AS VARCHAR(3))",
        ]
    );
}

#[test]
fn a_form_not_recorded_is_refused() {
    let (svc, token) = session();
    let sql = "select * from (select 'a' as k, 5 as a) pivot (sum(a) for k in (ascii('a')))";
    let error = svc.execute(&token, sql).unwrap_err();
    assert!(error.error.message.contains("without an alias"));
}
