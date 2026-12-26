//! Tools put a comment before or after every statement (dbt sends
//! `/* {"app": "dbt"} */` with each). Statements that are recognised by their
//! text have to be the same with it. Snowflake takes comments at all these
//! places (recorded 2026-12-26).

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, QueryOutcome, RequestedContext, Service};

fn session() -> (Service, String) {
    let clock = VirtualClock::starting_at(Timestamp::from_micros(1_798_200_000_000_000));
    let svc = Service::new(Arc::new(clock));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let token = svc
        .login(&credentials, &RequestedContext::default())
        .unwrap()
        .session_token;
    for sql in [
        "create database d",
        "create role r",
        "create table t (id int)",
        "create view v as select 1 as a",
        "create stage s",
        "create sequence seq",
        "create warehouse w",
        "set x = 1",
    ] {
        svc.execute(&token, sql).unwrap();
    }
    (svc, token)
}

/// `sql` with the comment `c` in the place of each blank between two words.
fn between(sql: &str, c: &str) -> String {
    sql.replace(' ', &format!(" {c} "))
}

#[test]
fn comments_around_a_statement_change_nothing() {
    let dbt = r#"/* {"app": "dbt", "node_id": "seed.shop.orders"} */"#;
    for sql in [
        "begin",
        "begin transaction",
        "begin work",
        "begin name t1",
        "start transaction",
        "commit",
        "commit work",
        "rollback",
        "rollback work",
        "set y = 5",
        "unset x",
        "show variables",
        "alter session set timezone = 'UTC'",
        "alter session unset timezone",
        "show parameters",
        "use schema public",
        "use database d",
        "use role r",
        "use warehouse w",
        "use secondary roles all",
        "show tables",
        "show terse tables",
        "show objects in schema public",
        "show views",
        "show schemas",
        "show databases",
        "show columns in table t",
        "show primary keys",
        "show sequences",
        "show warehouses",
        "show grants on table t",
        "describe table t",
        "desc table t",
        "describe view v",
        "list @s",
        "ls @s",
        "remove @s",
        "put file:///tmp/a.csv @s",
        "copy into t from @s",
        "copy into @s/out from t",
        "grant select on table t to role r",
        "revoke select on table t from role r",
        "create sequence seq2",
        "create or replace view v as select 1 as a",
        "alter sequence seq set increment 2",
        "drop sequence seq",
        "drop view v",
        "alter table t rename to t2",
        "truncate table t",
        "insert into t values (1)",
        "update t set id = 2",
        "delete from t",
        "merge into t using (select 1 id) s on t.id = s.id when matched then delete",
        "select 1",
        "select * from t",
    ] {
        let path = ["put", "copy", "list", "ls", "remove"];
        let mut forms = vec![
            format!("{dbt} {sql}"),
            format!("{sql}\n{dbt}"),
            format!("{sql} {dbt};"),
            format!("-- one\n// two\n/* a */ {dbt}\n{sql} -- end"),
            format!("/*/ x */{sql} /**/"),
        ];
        // A path can hold what looks like a comment.
        if !path.iter().any(|word| sql.starts_with(word)) {
            forms.push(between(sql, "/* b */"));
            forms.push(between(sql, "-- c\n"));
        }
        let run = |sql: &str| {
            let (svc, token) = session();
            let done = svc.execute_with_binds(&token, sql, &BTreeMap::new());
            done.map_err(|e| (e.error.code, e.error.message))
        };
        let shape = |out: &QueryOutcome| {
            let columns: Vec<String> = out.columns.iter().map(|c| c.name.clone()).collect();
            (out.kind, columns, out.rows.len(), out.transfer.is_some())
        };
        let plain = run(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        for form in forms {
            match run(&form) {
                Ok(out) => assert_eq!(shape(&out), shape(&plain), "{form}"),
                Err(e) => panic!("{form}: {e:?}"),
            }
        }
    }
}
