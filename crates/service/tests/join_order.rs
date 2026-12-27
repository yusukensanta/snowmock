//! The order of inner joins, where the engine's would lose a condition (#374).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

/// `a` and `b` have 60,000 rows and 5 regions. Joined by the region alone they have 720
/// million, which takes about a minute. By `id` they have 60,000.
#[test]
fn a_join_does_not_start_with_a_key_of_few_values() {
    let clock = VirtualClock::starting_at(Timestamp::from_micros(1_798_200_000_000_000));
    let svc = Service::new(Arc::new(clock));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let run = |sql: &str| {
        let out = svc.execute(&token, sql);
        format!(
            "{:?}",
            out.unwrap_or_else(|e| panic!("{sql}: {}", e.error)).rows
        )
    };
    for sql in [
        "create database d",
        "use schema d.public",
        "create table a (id int, region int, p int)",
        "create table s (b int, amt int)",
        "insert into a select seq4(), mod(seq4(), 5), 1 from table(generator(rowcount => 60000))",
        "create table b as select id, region, id p from a",
        "insert into s select id, p + 1 from b where id < 10",
    ] {
        run(sql);
    }
    let mut slow = Vec::new();
    for (sql, rows) in [
        // The order that is written starts with the region, the engine's with `s`.
        (
            "select count(*) from s join (b join a on b.region = a.region)
             on s.b = b.id and s.amt = b.p + a.p",
            120_000,
        ),
        (
            "select count(*) from (select * from s where amt > 0) s
             join (b x join (select id, region r, p from a) y on x.region = y.r)
             on s.b = x.id and s.amt = x.p + y.p",
            120_000,
        ),
        // Here it is the other way round.
        (
            "select count(*) from a join (b join a c on b.id = c.id)
             on a.region = b.region and a.id = b.id + c.p - 1",
            60_000,
        ),
    ] {
        // The test measures the time itself, which no clock of the server's can.
        #[allow(clippy::disallowed_methods)]
        let started = std::time::Instant::now();
        let expected = format!("[[Number {{ unscaled: {rows}, scale: 0 }}]]");
        assert_eq!(run(sql), expected, "{sql}");
        if started.elapsed() > Duration::from_secs(15) {
            slow.push(sql);
        }
    }
    assert_eq!(slow, [""; 0]);
}
