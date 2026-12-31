//! Functions of values in a `CONNECT BY` condition (#1269, recorded
//! 2026-12-31: each runs there, and gives these rows).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn they_run() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        1_767_225_600_000_000,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("functions".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for setup in [
        "create database d",
        "create table h (id int, parent int, name varchar)",
        "insert into h values (1, null, 'root'), (2, 1, 'c'), (3, 1, 'b'), (4, 2, 'a')",
    ] {
        svc.execute(&token, setup).unwrap();
    }
    for condition in [
        "initcap(name) <> 'Zz'",
        "translate(name, 'a', 'b') <> 'zz'",
        "insert(name, 1, 1, 'z') <> 'zz'",
        "space(id) <> 'z'",
        "unicode(name) > 0",
        "octet_length(name) > 0",
        "bit_length(name) > 0",
        "md5(name) <> 'z'",
        "sha1(name) <> 'z'",
        "sha2(name) <> 'z'",
        "hex_encode(name) <> 'z'",
        "base64_encode(name) <> 'z'",
        "strtok(name, 'o', 1) <> 'zz'",
        "editdistance(name, 'root') < 10",
        "regexp_count(name, 'o') < 9",
        "regexp_instr(name, 'o') < 9",
        "bitand(id, 7) > 0",
        "bitor(id, 1) > 0",
        "bitxor(id, 9) > 0",
        "exp(id) > 0",
        "ln(id) > 0",
        "log(10, id) > 0",
        "square(id) > 0",
        "cbrt(id) > 0",
        "div0(id, 1) > 0",
        "div0null(id, null) is not null",
        "to_double(id) > 0",
        "try_to_double(name) is null",
        "to_numeric('1') = 1",
        "try_to_decimal(name) is null",
        "width_bucket(id, 0, 10, 5) > 0",
        "year(to_date('2026-03-15')) = 2026 and month(to_date('2026-03-15')) = 3",
        "day(to_date('2026-03-15')) = 15 and quarter(to_date('2026-03-15')) = 1",
        "dayofweek(to_date('2026-03-15')) >= 0",
        "array_size(split(name, 'o')) > 0",
    ] {
        let sql = format!(
            "select id from h start with id = 1 connect by parent = prior id and {condition}"
        );
        let out = svc.execute(&token, &sql);
        let rows = out.map(|o| o.rows.len()).map_err(|e| e.error.message);
        assert_eq!(rows, Ok(4), "{condition}");
    }
}
