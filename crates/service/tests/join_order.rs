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
        "create table w as select id, region::varchar flag, region * 1000000 far from a",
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
        // Here it is the other way round, also where the key of few values is a text, whose
        // number of values isn't known, or has a wide range.
        (
            "select count(*) from a join (b join a c on b.id = c.id)
             on a.region::varchar = b.region::varchar and a.id = b.id + c.p - 1",
            60_000,
        ),
        (
            "select count(*) from w a join (w b join a c on b.id = c.id)
             on a.flag = b.flag and a.id = b.id + c.p - 1",
            60_000,
        ),
        (
            "select count(*) from w a join (w b join a c on b.id = c.id)
             on a.far = b.far and a.id = b.id + c.p - 1",
            60_000,
        ),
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

/// The order of the engine would read `t` on a row that `s` excludes.
#[test]
fn a_condition_that_can_fail_keeps_its_place() {
    let clock = VirtualClock::starting_at(Timestamp::from_micros(1_798_200_000_000_000));
    let svc = Service::new(Arc::new(clock));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for sql in [
        "create database d",
        "use schema d.public",
        "create table s (b int, amt int)",
        "create table b (id int, region int, p int)",
        "create table a (region int, p int, t varchar)",
        "insert into s values (1, 2)",
        "insert into b select seq4() + 1, mod(seq4(), 2) + 1, seq4() + 1
         from table(generator(rowcount => 1000))",
        "insert into a select mod(seq4(), 2) + 1, 1, iff(mod(seq4(), 2) = 0, '10', 'x')
         from table(generator(rowcount => 1000))",
    ] {
        assert!(svc.execute(&token, sql).is_ok(), "{sql}");
    }
    let joined = "select count(*) from s join (b join a on b.region = a.region)
                  on s.b = b.id and s.amt = b.p + a.p";
    for sql in [
        format!("{joined} and a.t::int > b.region"),
        format!("{joined} where a.t::int > b.region"),
        format!("{joined} and 10 / (a.region - 2) < b.region"),
    ] {
        let out = svc.execute(&token, &sql);
        let out = out.unwrap_or_else(|e| panic!("{sql}: {}", e.error));
        let rows = format!("{:?}", out.rows);
        assert_eq!(rows, "[[Number { unscaled: 500, scale: 0 }]]", "{sql}");
    }
}

/// A text that is no number, in a row that another join of the same `FROM` excludes (#366).
/// Snowflake returns the row in each of these orders (recorded 2026-12-27).
#[test]
fn a_conversion_reads_the_rows_that_other_joins_leave() {
    let clock = VirtualClock::starting_at(Timestamp::from_micros(1_798_200_000_000_000));
    let svc = Service::new(Arc::new(clock));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for sql in [
        "create database d",
        "use schema d.public",
        "create table a (id int, x int)",
        "create table b (id int, s varchar(5))",
        "create table d (bid int, k int)",
        "insert into a values (1, 1)",
        "insert into b values (1, 'x'), (2, '1')",
        "insert into d values (2, 5)",
    ] {
        assert!(svc.execute(&token, sql).is_ok(), "{sql}");
    }
    for from in [
        "a join (b join d on d.bid = b.id) on a.id = b.s::int",
        "b join d on d.bid = b.id join a on a.id = b.s::int",
        "b join a on a.id = b.s::int join d on d.bid = b.id",
        "a join b on a.id = b.s::int join d on d.bid = b.id",
        "a, b, d where a.id = b.s::int and d.bid = b.id",
        "a join (select * from b where id > 0) b on a.id = b.s::int join d on d.bid = b.id",
    ] {
        let out = svc.execute(&token, &format!("select b.id from {from}"));
        let out = out.unwrap_or_else(|e| panic!("{from}: {}", e.error));
        let rows = format!("{:?}", out.rows);
        assert_eq!(rows, "[[Number { unscaled: 2, scale: 0 }]]", "{from}");
    }
    // The engine converts no text when there is nothing to compare it with, so a join that
    // excludes nothing must not come first.
    assert!(svc.execute(&token, "insert into d values (1, 6)").is_ok());
    for from in [
        "d e join a on a.id = e.k join b on a.id = b.s::int join d on d.bid = b.id",
        "a join d on d.k = a.id join b on b.id = d.bid and a.id = b.s::int",
        "a join b on a.id = b.s::int join d on d.bid = b.id where a.id = 99",
        "b join a on a.id = b.s::int join d on d.bid = b.id where a.x * 2 = -7",
        "b join a on a.id = b.s::int join d on d.bid = b.id where a.x * 2 = -7 and d.k = 6",
        "(select * from a where id = 99) a join b on a.id = b.s::int join d on d.bid = b.id",
    ] {
        let out = svc.execute(&token, &format!("select b.id from {from}"));
        let out = out.unwrap_or_else(|e| panic!("{from}: {}", e.error));
        assert!(out.rows.is_empty(), "{from}: {:?}", out.rows);
    }
    // Nor is a condition tested early that the engine tests on what the joins leave.
    for sql in [
        "create table c (id int, s varchar, t varchar)",
        "insert into c values (1, '1', '5'), (2, '7', 'x')",
        "insert into d values (1, 0), (2, 0)",
        "create table a5 (id int, x int)",
        "insert into a5 values (1, 5)",
    ] {
        assert!(svc.execute(&token, sql).is_ok(), "{sql}");
    }
    for condition in ["where", "and"] {
        let sql = format!(
            "select c.id from a5 a join c on a.id = c.s::int join d on d.bid = c.id \
             {condition} a.x = c.t::int + d.k"
        );
        let out = svc.execute(&token, &sql);
        let rows = out
            .unwrap_or_else(|e| panic!("{condition}: {}", e.error))
            .rows;
        assert_eq!(format!("{rows:?}"), "[[Number { unscaled: 1, scale: 0 }]]");
    }
}

/// A tree isn't given another order because of a key that can fail if that could join many
/// rows, or computes another such key on more rows than before.
#[test]
fn a_key_that_can_fail_moves_only_in_small_trees() {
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
        "create table s as select seq4() id, seq4() f from table(generator(rowcount => 60000))",
        "create table p as select seq4() id, seq4()::varchar t, 'r' || mod(seq4(), 5) r
         from table(generator(rowcount => 60000))",
        "create table q as select seq4() id, 'r' || mod(seq4(), 5) r
         from table(generator(rowcount => 60000))",
        "create table x (id int, s varchar)",
        "insert into x values (1, '10')",
        "create table y (id int, s varchar)",
        "insert into y values (10, '20'), (11, 'x')",
        "create table z (id int, k int)",
        "insert into z values (20, 5)",
        "create table w (id int, k int)",
        "insert into w values (20, 6)",
    ] {
        run(sql);
    }
    // `x` excludes the row of `y` whose text is no number.
    let rows = run("select w.k from x join y on y.id = x.s::int \
         join z on z.id = y.s::int join w on w.id = z.id");
    assert_eq!(rows, "[[Number { unscaled: 6, scale: 0 }]]");
    // `p` and `q` alone have 720 million rows.
    for s in ["s", "(select * from s limit 60000) s"] {
        // The test measures the time itself, which no clock of the server's can.
        #[allow(clippy::disallowed_methods)]
        let started = std::time::Instant::now();
        let rows = run(&format!(
            "select count(*) from {s} join p on s.id = p.t::int join q on q.r = p.r where s.f = 7"
        ));
        assert_eq!(rows, "[[Number { unscaled: 12000, scale: 0 }]]", "{s}");
        assert!(started.elapsed() < Duration::from_secs(15), "{s}");
    }
}
