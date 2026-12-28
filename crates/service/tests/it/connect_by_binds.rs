//! What a recording can't hold of `CONNECT BY`: binds.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Bind, Credentials, RequestedContext, Service};

/// A session with a table of one root, its two children and a grandchild.
fn session() -> (Service, String) {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("binds".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for sql in [
        "create database d",
        "create table h (id int, parent int)",
        "insert into h values (1, null), (2, 1), (3, 1), (4, 2)",
    ] {
        svc.execute(&token, sql).unwrap();
    }
    (svc, token)
}

/// The code of the error that `sql` fails with.
fn refused(sql: &str) -> String {
    let (svc, token) = session();
    svc.execute(&token, sql).unwrap_err().error.code
}

/// The ids that `sql` gives with `binds`.
fn ids(sql: &str, binds: &[&str]) -> Vec<i64> {
    let (svc, token) = session();
    let binds: BTreeMap<usize, Bind> = binds
        .iter()
        .enumerate()
        .map(|(n, v)| (n + 1, Bind::new("FIXED", Some(v))))
        .collect();
    let out = svc.execute_with_binds(&token, sql, &binds);
    let out = out.unwrap_or_else(|e| panic!("{sql}: {}", e.error));
    out.rows
        .iter()
        .map(|row| match &row[0] {
            Value::Number { unscaled, .. } => i64::try_from(*unscaled).unwrap(),
            other => panic!("{sql}: {other:?}"),
        })
        .collect()
}

#[test]
fn binds_keep_the_order_of_the_text() {
    let by = "connect by parent = prior id";
    // A subquery of the condition is moved ahead of the rest.
    let sql = format!(
        "select id from h start with id = ? {by} and id in (select id from h where id < ?) order by id"
    );
    assert_eq!(ids(&sql, &["1", "3"]), [1, 2]);
    let sql = "select id from h start with id = 1 connect by parent = prior id + ? \
               and id in (select id from h where id < ?) order by id";
    assert_eq!(ids(sql, &["0", "3"]), [1, 2]);
    // `WHERE` is written before `START WITH`, and applied after it.
    let sql = format!("select id from h where id > ? start with id = ? {by} order by id");
    assert_eq!(ids(&sql, &["2", "1"]), [3, 4]);
    // The recursion has the value and the separator of a path twice.
    let sql = format!(
        "select id, sys_connect_by_path(id, ?) from h where id < ? start with id = 1 {by} order by id"
    );
    assert_eq!(ids(&sql, &["0", "3"]), [1, 2]);
    // An `ORDER BY` of an expression sorts a query around the hierarchy.
    let sql = format!("select id from h start with id = ? {by} order by id * ?");
    assert_eq!(ids(&sql, &["2", "-1"]), [4, 2]);
    // Each branch of a set operation has a hierarchy of its own.
    let sql = format!(
        "select id + ? from h start with id = ? {by} union all \
         select id from h where id < ? start with id = ? {by} order by 1"
    );
    assert_eq!(ids(&sql, &["10", "2", "3", "1"]), [1, 2, 12, 14]);
    // Over a join, a condition over both tables goes before the walk.
    let sql = "select a.id, a.parent, ? from h a, h b where a.id > ? and b.id = a.id and a.id > ? \
               start with a.id = ? connect by a.parent = prior a.id order by 1";
    assert_eq!(ids(sql, &["10", "1", "0", "1"]), [2, 3, 4]);
}

/// Snowflake has an internal error here (seen 2026-12-28), and where the
/// condition on `b` applies isn't known.
#[test]
fn a_left_join_that_a_later_join_undoes_is_refused() {
    let by = "start with a.id = 1 connect by a.parent = prior a.id";
    for sql in [
        format!(
            "select a.id from h a left join h b on b.id = a.id join h c on c.id = b.id \
             where b.id <> 2 {by}"
        ),
        format!(
            "select a.id from h a left join h b on b.id = a.id, h c \
             where c.id = b.id and b.id <> 2 {by}"
        ),
    ] {
        assert_eq!(refused(&sql), "SNOWMOCK-0001", "{sql}");
    }
}
