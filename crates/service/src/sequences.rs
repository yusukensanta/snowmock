//! Sequences in statements: which names are sequences, and where their
//! values come from.
//!
//! `snowmock-sql` finds every `<name>.NEXTVAL` of a statement but can't know
//! whether `<name>` is a sequence or a table with a column `NEXTVAL`. Here
//! the name is resolved against the session, like a table's, and looked up
//! in the catalog. A sequence's reference becomes a call of the engine's
//! function for it; any other stays a column reference. The engine takes the
//! values from [`CatalogSequences`], which moves the sequence in the catalog.

use std::sync::Arc;

use snowmock_catalog::{MetadataStore, ObjectKey, Table, sequence};
use snowmock_core::stack::on_stack;
use snowmock_core::{SfError, SfResult};
use snowmock_exec::Sequences;
use snowmock_sql::{
    ObjName, SequenceName, SqlQuery, engine_expr, engine_expr_with_sequences, expr_sequences,
    stack_size,
};

use crate::catalog_exec::CatalogExec;

fn key(name: &SequenceName) -> ObjectKey {
    let [database, schema, name] = name.clone();
    ObjectKey {
        kind: sequence::KIND.to_string(),
        database: Some(database),
        schema: Some(schema),
        name,
        signature: String::new(),
    }
}

/// The catalog as the engine's source of sequence values.
#[derive(Debug)]
pub(crate) struct CatalogSequences(pub Arc<dyn MetadataStore>);

impl Sequences for CatalogSequences {
    fn take(&self, name: &SequenceName, count: u64) -> SfResult<(i64, i64)> {
        let key = key(name);
        // The sequence was there when the statement was compiled. One that
        // is gone by now was dropped in between.
        let block = sequence::next_values(self.0.as_ref(), &key, count)?.ok_or_else(|| {
            SfError::new(
                "002003",
                "02000",
                format!(
                    "SQL compilation error:\nSequence '{}' does not exist or not authorized.",
                    key.qualified()
                ),
            )
        })?;
        Ok((block.first, block.increment))
    }
}

impl CatalogExec<'_> {
    /// The sequence that `name` means, if it is one. A name of one or two
    /// parts is completed with `home` (a database and schema) or, without
    /// one, with the session's.
    fn sequence(&self, name: &ObjName, home: Option<(&str, &str)>) -> Option<SequenceName> {
        let full: SequenceName = match (name.0.as_slice(), home) {
            ([d, s, n], _) => [d.clone(), s.clone(), n.clone()],
            ([s, n], Some((d, _))) => [d.to_string(), s.clone(), n.clone()],
            ([n], Some((d, s))) => [d.to_string(), s.to_string(), n.clone()],
            (_, None) => {
                // Without a current database or schema the name is no sequence.
                let (d, s, n) = self.resolve_table(name, "SELECT").ok()?;
                [d, s, n]
            }
            _ => return None,
        };
        // A store that fails here fails the statement when it reads tables.
        self.store.object(&key(&full)).ok().flatten().map(|_| full)
    }

    /// `query` with its references to sequences as calls of the engine's
    /// function; `None` when it has none.
    pub(crate) fn with_sequences(&self, query: &SqlQuery) -> Option<SqlQuery> {
        let sequences: Vec<(ObjName, SequenceName)> = query
            .sequence_candidates()
            .into_iter()
            .filter_map(|name| self.sequence(&name, None).map(|full| (name, full)))
            .collect();
        if sequences.is_empty() {
            return None;
        }
        Some(query.with_sequences(&|name| {
            sequences
                .iter()
                .find(|(written, _)| written == name)
                .map(|(_, full)| full.clone())
        }))
    }

    /// A column DEFAULT of `table` as the engine's SQL. A sequence that the
    /// DEFAULT names without its database or schema is looked for in the
    /// table's.
    ///
    /// The text is parsed on a stack of its own: the statement can be shorter
    /// than the DEFAULT.
    ///
    /// # Errors
    /// `001003` when the text is not an expression.
    pub(crate) fn default_expr(&self, table: &Table, default: &str) -> SfResult<String> {
        let stack = stack_size(default);
        if !default.to_ascii_uppercase().contains("NEXTVAL") {
            return on_stack(stack, || engine_expr(default))?;
        }
        let home = Some((table.database.as_str(), table.schema.as_str()));
        let sequences: Vec<(ObjName, SequenceName)> = on_stack(stack, || expr_sequences(default))??
            .into_iter()
            .filter_map(|name| self.sequence(&name, home).map(|full| (name, full)))
            .collect();
        on_stack(stack, || {
            engine_expr_with_sequences(default, &|name| {
                sequences
                    .iter()
                    .find(|(written, _)| written == name)
                    .map(|(_, full)| full.clone())
            })
        })?
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::Arc;

    use snowmock_core::{SfType, Timestamp, Value, VirtualClock};

    use crate::{Credentials, QueryOutcome, RequestedContext, Service};

    fn login(svc: &Service) -> String {
        let credentials = Credentials {
            account: None,
            user: Some("alice".into()),
        };
        let context = RequestedContext {
            database: Some("shop".into()),
            schema: Some("public".into()),
            ..RequestedContext::default()
        };
        svc.login(&credentials, &context).unwrap().session_token
    }

    fn session() -> (Service, String) {
        let clock = VirtualClock::starting_at(Timestamp::from_micros(0));
        let svc = Service::new(Arc::new(clock));
        let token = login(&svc);
        run(&svc, &token, "create database shop");
        (svc, token)
    }

    fn run(svc: &Service, token: &str, sql: &str) -> QueryOutcome {
        svc.execute(token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error))
    }

    fn failure(svc: &Service, token: &str, sql: &str) -> String {
        svc.execute(token, sql).map(|_| ()).unwrap_err().error.code
    }

    /// Every value of a result, as integers.
    fn numbers(out: &QueryOutcome) -> Vec<Vec<i128>> {
        out.rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(|v| match v {
                        Value::Number { unscaled, scale: 0 } => *unscaled,
                        other => panic!("{other:?}"),
                    })
                    .collect()
            })
            .collect()
    }

    fn values(svc: &Service, token: &str, sql: &str) -> Vec<Vec<i128>> {
        numbers(&run(svc, token, sql))
    }

    #[test]
    fn nextval_starts_steps_and_never_repeats() {
        let (svc, token) = session();
        run(&svc, &token, "create sequence plain");
        run(
            &svc,
            &token,
            "create sequence by_two start = 5 increment = 2",
        );
        run(
            &svc,
            &token,
            "create sequence down start with 10 increment by -3 order",
        );

        let out = run(&svc, &token, "select plain.nextval");
        assert_eq!(numbers(&out), [[1]]);
        assert_eq!(out.columns[0].name, "NEXTVAL");
        assert_eq!(
            out.columns[0].ty,
            SfType::Number {
                precision: 19,
                scale: 0
            }
        );
        assert_eq!(values(&svc, &token, "select plain.nextval"), [[2]]);
        assert_eq!(
            values(
                &svc,
                &token,
                "select by_two.nextval, shop.public.down.nextval, public.down.nextval"
            ),
            [[5, 10, 7]]
        );

        // Each occurrence and each row has a value of its own. Which row gets
        // which is the engine's business, so only the set is checked.
        let rows = values(
            &svc,
            &token,
            "select by_two.nextval a, by_two.nextval b from (values (1), (2), (3)) v(x)",
        );
        let all: BTreeSet<i128> = rows.iter().flatten().copied().collect();
        assert_eq!(all, BTreeSet::from([7, 9, 11, 13, 15, 17]));
        assert_eq!(values(&svc, &token, "select by_two.nextval"), [[19]]);

        // Describing a statement takes no value.
        let binds = std::collections::BTreeMap::new();
        let described = svc
            .describe(&token, "select plain.nextval", &binds)
            .unwrap();
        assert_eq!(described.columns[0].name, "NEXTVAL");
        assert_eq!(values(&svc, &token, "select plain.nextval"), [[3]]);
    }

    #[test]
    fn a_sequence_feeds_inserts_and_defaults() {
        let (svc, token) = session();
        run(&svc, &token, "create sequence ids start 100");
        run(
            &svc,
            &token,
            "create table t (id int default ids.nextval, v int)",
        );
        run(&svc, &token, "insert into t (v) values (1)");
        run(&svc, &token, "insert into t (v) values (2), (3)");
        run(&svc, &token, "insert into t (v) select v from t");
        run(
            &svc,
            &token,
            "insert into t values (ids.nextval, 7), (ids.nextval, ids.nextval)",
        );
        let ids: Vec<i128> = values(&svc, &token, "select id from t order by id")
            .into_iter()
            .flatten()
            .collect();
        assert_eq!(ids, (100..108).collect::<Vec<_>>());
        assert_eq!(
            values(&svc, &token, "select v from t where id = 107"),
            [[108]]
        );

        // The default's name belongs to the table's schema, not the session's.
        run(&svc, &token, "create schema other");
        run(&svc, &token, "create sequence ids start 5000");
        run(&svc, &token, "insert into shop.public.t (v) values (9)");
        assert_eq!(
            values(&svc, &token, "select max(id) from shop.public.t"),
            [[109]]
        );
        assert_eq!(values(&svc, &token, "select ids.nextval"), [[5000]]);
        run(&svc, &token, "use schema public");

        // An UPDATE and a filter read it too.
        run(&svc, &token, "update t set v = ids.nextval where id = 100");
        assert_eq!(
            values(&svc, &token, "select v from t where id = 100"),
            [[110]]
        );

        // Without its sequence the default fails; a name that is no sequence is a column.
        run(&svc, &token, "alter sequence ids rename to ids2");
        assert_eq!(
            failure(&svc, &token, "insert into t (v) values (1)"),
            "000904"
        );
        assert_eq!(failure(&svc, &token, "select ids.nextval"), "000904");
        assert_eq!(values(&svc, &token, "select ids2.nextval"), [[111]]);
        run(&svc, &token, "create table nextvals (nextval int)");
        run(&svc, &token, "insert into nextvals values (42)");
        assert_eq!(
            values(&svc, &token, "select nextvals.nextval from nextvals"),
            [[42]]
        );
        assert_eq!(failure(&svc, &token, "select ids2.currval"), "000904");
    }

    #[test]
    fn options_show_and_alter() {
        let (svc, token) = session();
        run(
            &svc,
            &token,
            "create sequence a with start 7 increment 3 comment = 'seven'",
        );
        run(&svc, &token, "create sequence b order");
        run(&svc, &token, "select a.nextval");
        let shown = run(&svc, &token, "show sequences");
        let names: Vec<&str> = shown.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "created_on",
                "name",
                "database_name",
                "schema_name",
                "next_value",
                "interval",
                "owner",
                "comment",
                "owner_role_type",
                "ordered"
            ]
        );
        let t = Value::text;
        let n = |v: i128| Value::Number {
            unscaled: v,
            scale: 0,
        };
        assert_eq!(
            shown.rows[0][1..],
            [
                t("A"),
                t("SHOP"),
                t("PUBLIC"),
                n(10),
                n(3),
                t("PUBLIC"),
                t("seven"),
                t("ROLE"),
                t("N")
            ]
        );
        assert_eq!(shown.rows[1][4..6], [n(1), n(1)]);
        assert_eq!(shown.rows[1][9], t("Y"));
        let described = run(&svc, &token, "describe sequence a");
        assert_eq!(described.rows, vec![shown.rows[0].clone()]);

        // A new increment counts from the next value.
        run(&svc, &token, "alter sequence a set increment = 10");
        assert_eq!(
            values(&svc, &token, "select a.nextval, a.nextval"),
            [[10, 20]]
        );
        run(&svc, &token, "alter sequence a increment by -1");
        assert_eq!(values(&svc, &token, "select a.nextval"), [[30]]);
        run(
            &svc,
            &token,
            "alter sequence b set noorder comment = 'free'",
        );
        let shown = run(&svc, &token, "show sequences like 'b'");
        assert_eq!(shown.rows[0][7], t("free"));
        assert_eq!(shown.rows[0][9], t("N"));
        run(&svc, &token, "alter sequence b unset comment");
        // Replacing a sequence starts it again.
        run(&svc, &token, "create or replace sequence a");
        assert_eq!(values(&svc, &token, "select a.nextval"), [[1]]);
    }

    #[test]
    fn what_snowflake_refuses_fails() {
        let (svc, token) = session();
        run(&svc, &token, "create sequence a");
        run(&svc, &token, "create sequence b");
        run(&svc, &token, "create table filled (x int)");
        run(&svc, &token, "insert into filled values (1)");
        // DECODE writes its subject once for each search value, so it can't read a sequence.
        assert!(
            svc.execute(
                &token,
                "select decode(a.nextval, 1, 'one', 2, 'two', 'other')"
            )
            .is_err()
        );
        run(&svc, &token, "create sequence \"Mixed\" start 3");
        assert_eq!(
            values(
                &svc,
                &token,
                "select \"Mixed\".nextval, public.\"Mixed\".\"NEXTVAL\""
            ),
            [[3, 4]]
        );
        assert_eq!(
            failure(&svc, &token, "select \"Mixed\".\"nextval\""),
            "000904"
        );
        for (sql, code) in [
            ("create sequence bad increment 0", "001008"),
            ("create sequence bad start 1.5", "001008"),
            ("create sequence bad start 9223372036854775808", "001008"),
            ("create sequence bad start 1 start 2", "001003"),
            ("create sequence bad cycle", "001003"),
            ("create sequence bad start", "001003"),
            ("alter sequence a set start = 5", "001003"),
            ("alter sequence a set increment = 0", "001008"),
            ("alter sequence a set", "001003"),
            ("alter sequence a unset start", "001003"),
            ("alter sequence a unset comment, increment", "001003"),
            ("create sequence bad start 1, increment 2", "001003"),
            ("create sequence bad start - -1", "001003"),
            // A default that reads a sequence can't fill the rows a table has.
            (
                "alter table filled add column c int default a.nextval",
                "002263",
            ),
            ("alter sequence b set order", "SNOWMOCK-0001"),
            ("select * from table(getnextval(a))", "SNOWMOCK-0001"),
        ] {
            assert_eq!(failure(&svc, &token, sql), code, "{sql}");
        }
        let shown = run(&svc, &token, "show sequences");
        assert_eq!(shown.rows.len(), 3);

        // The last value of the range can't be handed out: the value after it has no room.
        run(
            &svc,
            &token,
            "create sequence last start 9223372036854775807",
        );
        assert_eq!(
            failure(&svc, &token, "select last.nextval"),
            "SNOWMOCK-0001"
        );
    }

    #[test]
    fn statements_at_the_same_time_get_different_values() {
        let (svc, token) = session();
        run(&svc, &token, "create sequence shared");
        run(
            &svc,
            &token,
            "create table t (id int default shared.nextval, v int)",
        );
        let svc = Arc::new(svc);
        let workers: Vec<_> = (0..4)
            .map(|_| {
                let svc = Arc::clone(&svc);
                std::thread::spawn(move || {
                    let token = login(&svc);
                    let mut seen = Vec::new();
                    for _ in 0..10 {
                        seen.extend(values(&svc, &token, "select shared.nextval").concat());
                        run(&svc, &token, "insert into t (v) values (1), (2)");
                    }
                    seen
                })
            })
            .collect();
        let mut all: Vec<i128> = workers
            .into_iter()
            .flat_map(|w| w.join().unwrap())
            .collect();
        all.extend(values(&svc, &token, "select id from t").concat());
        let distinct: BTreeSet<i128> = all.iter().copied().collect();
        assert_eq!(all.len(), 120);
        assert_eq!(distinct.len(), 120);
        assert_eq!(distinct, (1..=120).collect());
    }
}
