//! A cancelled evaluation gives the engine's threads back (#1068).
#![allow(clippy::unwrap_used)]

use snowmock_core::{Cancel, Timestamp};
use snowmock_storage::PartitionStore;

use crate::{Engine, Planning, stack_for};

/// None of these ends by itself. Each makes its rows in a join, from rows that it holds.
const ENDLESS: &[&str] = &[
    "select sum(x.s + y.s) from ({rows}) x cross join ({rows}) y",
    "select x.s, count(*) from ({rows}) x cross join ({rows}) y group by 1",
    "select x.s from ({rows}) x cross join ({rows}) y order by x.s + y.s limit 1",
];

#[test]
fn a_cancelled_evaluation_gives_its_thread_back() {
    let engine = Engine::new(PartitionStore::in_memory());
    let time = || Timestamp::from_micros(0);
    let rows = "select seq8() s from table(generator(rowcount => 100000))";
    // More of them than the engine has threads: one that kept its thread would leave the
    // later ones without one.
    for sql in ENDLESS.iter().chain(ENDLESS) {
        let sql = sql.replace("{rows}", rows);
        let token = Cancel::default();
        let _current = token.enter();
        let planning = Planning {
            stack: stack_for(&sql, &[]),
            apart: false,
            // Cancelled while it is evaluated.
            if_long: || token.cancel(),
        };
        let cancelled = engine.query_as(&sql, Vec::new(), time(), planning);
        assert_eq!(cancelled.unwrap_err().code, "000604", "{sql}");
    }
    engine.query("select 1", Vec::new(), time()).unwrap();
}
