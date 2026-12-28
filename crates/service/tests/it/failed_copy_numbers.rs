//! A `COPY` that fails takes no number of a sequence or an `AUTOINCREMENT`
//! column, as on Snowflake (recorded 2026-12-28, #1186).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn a_failed_copy_takes_no_numbers() {
    let now = Timestamp::from_micros(1_710_072_000_000_000);
    let svc = Service::new(Arc::new(VirtualClock::starting_at(now)));
    let user = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let token = svc
        .login(&user, &RequestedContext::default())
        .unwrap()
        .session_token;
    let run = |sql: &str| svc.execute(&token, sql);
    let ok = |sql: &str| run(sql).unwrap_or_else(|e| panic!("{sql}: {:?}", e.error));
    let next_value = || {
        ok("show sequences like 'SQ'");
        let out = ok("select \"next_value\"::varchar from table(result_scan(last_query_id()))");
        out.rows[0][0].clone()
    };
    let text = |t: &str| Value::Text(t.into());
    for sql in [
        "create database d",
        "create sequence sq",
        "create table t (c int not null, id int default sq.nextval, a int autoincrement)",
        "create stage s",
        "copy into @s/f.csv from (select column1 from values ('1'), (null)) \
         file_format = (type = csv compression = none null_if = ('N') \
         empty_field_as_null = true) single = true",
    ] {
        ok(sql);
    }
    for _ in 0..2 {
        let failed = run(
            "copy into t (c) from @s file_format = (type = csv null_if = ('N')) \
                          force = true",
        )
        .unwrap_err();
        assert_eq!(failed.error.code, "100072", "{}", failed.error.message);
        assert_eq!(next_value(), text("1"));
    }
    ok("insert into t (c) values (7)");
    let rows = ok("select id::varchar, a::varchar from t").rows;
    assert_eq!(rows, vec![vec![text("1"), text("1")]]);
    assert_eq!(next_value(), text("101"));
    // A COPY that loads keeps what it took.
    ok(
        "copy into @s/good.csv from (select '8') file_format = (type = csv compression = none) \
        single = true",
    );
    ok("copy into t (c) from @s/good.csv file_format = (type = csv)");
    ok("insert into t (c) values (9)");
    let rows = ok("select c::varchar, id::varchar, a::varchar from t order by id").rows;
    let row = |c, n| vec![text(c), text(n), text(n)];
    assert_eq!(rows, vec![row("7", "1"), row("8", "2"), row("9", "3")]);
}
