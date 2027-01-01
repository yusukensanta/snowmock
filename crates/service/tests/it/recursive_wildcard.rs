//! A recursion over an anchor whose columns the engine types anew after it has
//! planned the step, such as a union of casts behind a wildcard (#1669). The
//! step declared the old types and got the new ones, and panicked. The answers
//! are as recorded on Snowflake 2027-01-01.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

/// The columns as `NAME type` and the rows, cells joined by `,`.
fn answer(svc: &Service, token: &str, sql: &str) -> (Vec<String>, Vec<String>) {
    let out = svc
        .execute(token, sql)
        .unwrap_or_else(|e| panic!("{sql}: {} {}", e.error.code, e.error.message));
    let columns = out
        .columns
        .iter()
        .map(|c| format!("{} {}", c.name, c.ty))
        .collect();
    let rows = out
        .rows
        .iter()
        .map(|row| {
            let cells: Vec<String> = row
                .iter()
                .map(|v| match v {
                    Value::Number { unscaled, scale: 0 } => unscaled.to_string(),
                    Value::Text(text) => text.clone(),
                    other => format!("{other:?}"),
                })
                .collect();
            cells.join(",")
        })
        .collect();
    (columns, rows)
}

fn service() -> (Service, String) {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    (svc, token)
}

/// `(1,0), (2,1)`, both columns cast to `INT`.
const S: &str = "s as (select 1::int id, 0::int p union all select 2::int, 1::int)";

#[test]
fn wildcard_anchor_of_a_union_of_casts() {
    let (svc, token) = service();
    let two = ["ID NUMBER(38,0)", "P NUMBER(38,0)"];
    for step in [
        "select * from s where id=1 union all select s.* from s join h on s.p=h.id",
        "select s.* from s where id=1 union all select s.id, s.p from s join h on s.p=h.id",
        "select * exclude (p), p from s where id=1 union all select s.* from s join h on s.p=h.id",
        "select id, p from s where id=1 union all select s.* from s join h on s.p=h.id",
    ] {
        let sql = format!("with recursive {S}, h as ({step}) select * from h order by id");
        let (columns, rows) = answer(&svc, &token, &sql);
        assert_eq!(columns, two, "{sql}");
        assert_eq!(rows, ["1,0", "2,1"], "{sql}");
    }
    let sql = format!(
        "with recursive {S}, h as (select *, 7 k from s where id=1 \
         union all select s.id, s.p, h.k from s join h on s.p=h.id) select * from h order by id"
    );
    let (columns, rows) = answer(&svc, &token, &sql);
    // Snowflake has `NUMBER(1,0)` for `K`: a column behind an anchor's `*` is
    // widened here even where every step copies it (see arithmetic.md).
    assert_eq!(columns, [two[0], two[1], "K NUMBER(38,0)"]);
    assert_eq!(rows, ["1,0,7", "2,1,7"]);
}

/// The cause is not the wildcard: a column that every step only copies keeps
/// the anchor's type too, also where it is named.
#[test]
fn a_named_column_that_the_step_copies() {
    let (svc, token) = service();
    let sql = format!(
        "with recursive {S}, h as (select id, p, 1 k from s union all \
         select h.id, h.p, h.k + 1 from h where h.k < 2) select id, p from h order by id, k"
    );
    let (columns, rows) = answer(&svc, &token, &sql);
    assert_eq!(columns, ["ID NUMBER(38,0)", "P NUMBER(38,0)"]);
    assert_eq!(rows, ["1,0", "1,0", "2,1", "2,1"]);
}

#[test]
fn connect_by_over_a_union_of_casts() {
    let (svc, token) = service();
    let sql = "select id from (select 1::int id, 0::int p union all select 2::int, 1::int) \
               start with id=1 connect by prior id=p order by id";
    let (columns, rows) = answer(&svc, &token, sql);
    assert_eq!(columns, ["ID NUMBER(38,0)"]);
    assert_eq!(rows, ["1", "2"]);

    // A column that is only copied keeps the type of its literals.
    let sql = "with e as (select 1 id, null::int boss union all select 2, 1) \
               select id from e start with boss is null connect by boss=prior id order by id";
    let (columns, rows) = answer(&svc, &token, sql);
    assert_eq!(columns, ["ID NUMBER(1,0)"]);
    assert_eq!(rows, ["1", "2"]);

    let sql = "with e as (select 1::int id, null::int boss, 1.5::float f, 'a' v, \
               '2027-01-01'::date d, null nothing \
               union all select 2::int, 1::int, 2.5::float, 'bb', '2027-01-02'::date, null) \
               select * from e start with boss is null connect by boss = prior id order by id";
    let (columns, rows) = answer(&svc, &token, sql);
    assert_eq!(
        columns,
        [
            "ID NUMBER(38,0)",
            "BOSS NUMBER(38,0)",
            "F FLOAT",
            "V VARCHAR(2)",
            "D DATE",
            "NOTHING VARCHAR(0)",
        ]
    );
    assert_eq!(rows.len(), 2);
}

#[test]
fn wildcard_anchor_of_a_table_or_view_keeps_its_types() {
    let (svc, token) = service();
    for sql in [
        "create database d",
        "use schema d.public",
        "create table t as select 1::number(5,0) a, 2::number(12,2) b, 1.5::float f, \
         'x'::varchar(10) v, '2027-01-01'::date d, null::number(3,0) n",
        "create view w as select * from t",
    ] {
        answer(&svc, &token, sql);
    }
    let types = [
        "A NUMBER(5,0)",
        "B NUMBER(12,2)",
        "F FLOAT",
        "V VARCHAR(10)",
        "D DATE",
        "N NUMBER(3,0)",
    ];
    for source in ["t", "w"] {
        for item in ["*", &format!("{source}.*")] {
            let sql = format!(
                "with recursive h as (select {item} from {source} union all \
                 select {source}.* from {source} join h on {source}.a = h.a + 100) \
                 select * from h"
            );
            assert_eq!(answer(&svc, &token, &sql).0, types, "{sql}");
        }
        let sql = format!("select * from {source} start with a = 1 connect by prior a = a - 100");
        assert_eq!(answer(&svc, &token, &sql).0, types, "{sql}");
    }
}

/// A table that the step reads under the CTE's own name, by its full name,
/// is not the CTE and keeps its columns.
#[test]
fn a_table_of_the_name_of_the_cte_is_left_alone() {
    let (svc, token) = service();
    for sql in [
        "create database d",
        "use schema d.public",
        "create table emp (id int, boss number(10,0), pay number(10,2))",
        "insert into emp select 1, null, 1 union all select 2, 1, 2",
    ] {
        answer(&svc, &token, sql);
    }
    let sql = "with recursive emp as (\
               select id, boss from d.public.emp x where boss is null \
               union all select c.id, c.boss from emp p join d.public.emp c on c.boss = p.id) \
               select id from emp order by id";
    assert_eq!(answer(&svc, &token, sql).1, ["1", "2"]);
    let sql = "with recursive emp as (select 1 id, 'x' nm \
               union all select c.id, p.nm from emp p join d.public.emp c on c.boss = p.id) \
               select id from emp order by id";
    assert_eq!(answer(&svc, &token, sql).1, ["1", "2"]);
}

/// A step that computes a column of a wildcard anchor widens it to 38 digits
/// (#1672), and leaves what it copies.
#[test]
fn a_step_computes_a_column_of_a_wildcard_anchor() {
    let (svc, token) = service();
    for sql in [
        "create database d",
        "use schema d.public",
        "create table t as select 1::number(5,0) a, 2::number(12,2) b, 'x'::varchar(10) v, \
         null::number(3,0) n",
    ] {
        answer(&svc, &token, sql);
    }
    let sql = "with recursive s as (select 1 id), h as (select * from s union all \
               select id*10 from h where id<100000) select id from h order by id";
    let (columns, rows) = answer(&svc, &token, sql);
    assert_eq!(columns, ["ID NUMBER(38,0)"]);
    assert_eq!(rows, ["1", "10", "100", "1000", "10000", "100000"]);

    for (anchor, b) in [("*", "NUMBER(38,2)"), ("t.*", "NUMBER(38,2)")] {
        let sql = format!(
            "with recursive h as (select {anchor} from t union all \
             select a+1000000, b*10, v, n from h where a < 100) select * from h order by a"
        );
        let (columns, rows) = answer(&svc, &token, &sql);
        let b = format!("B {b}");
        assert_eq!(
            columns,
            [
                "A NUMBER(38,0)",
                b.as_str(),
                "V VARCHAR(10)",
                "N NUMBER(3,0)"
            ]
        );
        assert_eq!(rows.len(), 2);
    }

    // A list after the CTE's name, and a column that the step copies.
    let sql = "with recursive h (x, y) as (select * from (select 1 id, 2 p) union all \
               select x+1, y from h where x<3) select * from h order by x";
    let (columns, rows) = answer(&svc, &token, sql);
    assert_eq!(columns, ["X NUMBER(38,0)", "Y NUMBER(1,0)"]);
    assert_eq!(rows, ["1,2", "2,2", "3,2"]);

    for step in ["(id)+1", "id*1+1", "1*id+1"] {
        let sql = format!(
            "with recursive h as (select * from (select 1 id) union all \
             select {step} from h where id<3) select * from h order by id"
        );
        assert_eq!(answer(&svc, &token, &sql).1, ["1", "2", "3"], "{sql}");
    }

    // A step of more decimal places gives the column its scale.
    let sql = "with recursive h as (select * from (select 1 id) union all \
               select id+0.5 from h where id<3) select * from h order by id";
    assert_eq!(answer(&svc, &token, sql).0, ["ID NUMBER(38,1)"]);

    // Snowflake types these by rules that are not followed here.
    for step in ["id*1", "abs(id)"] {
        let sql = format!(
            "with recursive h as (select * from (select 1 id) union all \
             select {step} from h where false) select * from h"
        );
        let error = svc.execute(&token, &sql).unwrap_err().error;
        assert_eq!(error.code, "SNOWMOCK-0001", "{sql}");
    }
}
