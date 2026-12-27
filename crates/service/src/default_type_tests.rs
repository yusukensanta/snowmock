//! A table that an earlier snowmock made with a DEFAULT that is now `002262`
//! (#971), as a data directory can hold it.

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};

use crate::{Credentials, RequestedContext, Service};

#[test]
fn a_table_with_a_default_that_is_refused_now_goes_on_working() {
    let clock = Arc::new(VirtualClock::starting_at(Timestamp::from_micros(0)));
    let svc = Service::new(clock);
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let run = |sql: &str| {
        svc.execute(&token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error))
    };
    run("create database d");
    run("create table d.public.old (id int, x date, t time(3))");
    let mut table = svc.catalog.table("D", "PUBLIC", "OLD").unwrap().unwrap();
    table.columns[1].default = Some("'2024-01-02'".into());
    table.columns[2].default = Some("CURRENT_TIME()".into());
    svc.catalog
        .update_table(("D", "PUBLIC", "OLD"), table)
        .unwrap();

    run("create table d.public.liked like d.public.old");
    run("create table d.public.cloned clone d.public.old");
    for table in ["old", "liked", "cloned"] {
        run(&format!("insert into d.public.{table} (id) values (1)"));
        run(&format!(
            "insert into d.public.{table} values (2, default, default)"
        ));
        let out = run(&format!(
            "select count(*) from d.public.{table} where x = '2024-01-02'"
        ));
        assert_eq!(
            format!("{:?}", out.rows[0][0]),
            "Number { unscaled: 2, scale: 0 }"
        );
        run(&format!(
            "alter table d.public.{table} add column more int default 1"
        ));
    }
}
