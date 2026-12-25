//! `INFORMATION_SCHEMA` views in queries.
//!
//! A name whose schema is `INFORMATION_SCHEMA` is no table of the catalog. Its
//! rows are computed from the catalog for the statement that reads it
//! (`snowmock-catalog`, `information_schema.rs`) and given to the engine as a
//! table that lives as long as the statement (`snowmock-exec`, `held.rs`).
//! From there on a view is filtered, joined and sorted like any table.

use snowmock_catalog::information_schema::{self, SCHEMA};
use snowmock_catalog::{CreateMode, already_exists};
use snowmock_core::{SfError, SfResult};
use snowmock_exec::{ColumnSpec, TableInput};
use snowmock_sql::ObjName;

use crate::catalog_exec::{CatalogExec, Output};

/// Snowflake's error for a name in a query that is no table and no view.
fn missing(name: &ObjName) -> SfError {
    SfError::new(
        "002003",
        "42S02",
        format!("SQL compilation error:\nObject '{name}' does not exist or not authorized."),
    )
}

/// `CREATE SCHEMA INFORMATION_SCHEMA`: every database has the schema already,
/// and it can't be replaced.
pub(crate) fn create_refused(mode: CreateMode) -> SfResult<Output> {
    match mode {
        CreateMode::Fail => Err(already_exists(SCHEMA)),
        CreateMode::IfNotExists => Ok(Output::status(format!(
            "{SCHEMA} already exists, statement succeeded."
        ))),
        CreateMode::Replace => Err(SfError::not_supported(format!(
            "CREATE OR REPLACE SCHEMA {SCHEMA}"
        ))),
    }
}

impl CatalogExec<'_> {
    /// Whether `schema` of `database` is its `INFORMATION_SCHEMA`.
    pub(crate) fn is_information_schema(&self, database: &str, schema: &str) -> SfResult<bool> {
        Ok(schema == SCHEMA && self.store.database(database)?.is_some())
    }

    /// The table a query reads for `name`, if `name` is in an
    /// `INFORMATION_SCHEMA`; `None` for any other name. The rows are those of
    /// the catalog now, and are kept until the statement ends.
    ///
    /// # Errors
    /// `002003` for a database that doesn't exist and for a name that is no
    /// view of Snowflake's; `SNOWMOCK-0001` for a view of Snowflake's that
    /// snowmock doesn't answer yet; `090105` and `090106` as for a table.
    pub(crate) fn metadata_view(
        &self,
        name: &ObjName,
        action: &str,
    ) -> SfResult<Option<TableInput>> {
        let (database, schema, view) = self.resolve_table(name, action)?;
        if schema != SCHEMA {
            return Ok(None);
        }
        if self.store.database(&database)?.is_none() {
            return Err(missing(name));
        }
        let Some(definition) = information_schema::view(&view) else {
            return Err(if information_schema::is_planned(&view) {
                SfError::not_supported(format!("The view {SCHEMA}.{view}"))
            } else {
                missing(name)
            });
        };
        let rows = information_schema::rows(self.store, &database, definition)?;
        let columns = definition
            .columns
            .iter()
            .map(|c| ColumnSpec {
                id: 0,
                name: c.name.to_string(),
                ty: c.ty,
                nullable: true,
                fill: None,
            })
            .collect();
        let held = self
            .engine
            .hold([database, schema, view], columns, &rows, self.now)?;
        let input = held.input.clone();
        self.held.borrow_mut().push(held);
        Ok(Some(input))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::Arc;

    use snowmock_core::{SfType, Timestamp, Value, VirtualClock};

    use crate::{Credentials, QueryOutcome, RequestedContext, Service};

    fn session() -> (Service, String) {
        let clock = VirtualClock::starting_at(Timestamp::from_micros(1_700_000_000_000_000));
        let svc = Service::new(Arc::new(clock));
        let credentials = Credentials {
            account: None,
            user: Some("alice".into()),
        };
        let token = svc
            .login(&credentials, &RequestedContext::default())
            .unwrap()
            .session_token;
        for sql in [
            "create database shop",
            "create schema raw",
            "create table orders (id int not null, note varchar(20) default 'none' comment 'free text')",
            "insert into orders (id) values (1), (2), (3)",
            "create transient table staging (v float)",
            "create view recent as select id from orders",
            "create database other",
            "create table elsewhere (x boolean)",
        ] {
            run(&svc, &token, sql);
        }
        (svc, token)
    }

    fn run(svc: &Service, token: &str, sql: &str) -> QueryOutcome {
        svc.execute(token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error))
    }

    fn failure(svc: &Service, token: &str, sql: &str) -> (String, String) {
        let e = svc.execute(token, sql).map(|_| ()).unwrap_err().error;
        (e.code, e.message)
    }

    fn t(s: &str) -> Value {
        Value::text(s)
    }

    fn n(v: i128) -> Value {
        Value::Number {
            unscaled: v,
            scale: 0,
        }
    }

    #[test]
    fn views_are_read_with_filters_joins_and_order() {
        let (svc, token) = session();
        // The current database is OTHER, so a name of three parts reaches SHOP.
        let out = run(
            &svc,
            &token,
            "select table_schema, table_name, table_type, is_transient, row_count \
             from shop.information_schema.tables \
             where table_schema = 'RAW' order by table_name desc",
        );
        assert_eq!(
            out.rows,
            vec![
                vec![t("RAW"), t("STAGING"), t("BASE TABLE"), t("YES"), n(0)],
                vec![t("RAW"), t("RECENT"), t("VIEW"), t("NO"), Value::Null],
                vec![t("RAW"), t("ORDERS"), t("BASE TABLE"), t("NO"), n(3)],
            ]
        );
        let names: Vec<&str> = out.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "TABLE_SCHEMA",
                "TABLE_NAME",
                "TABLE_TYPE",
                "IS_TRANSIENT",
                "ROW_COUNT"
            ]
        );
        assert_eq!(out.columns[0].ty, SfType::TEXT);
        assert_eq!(out.columns[4].ty, SfType::INTEGER);

        // Two names: the current database's.
        let out = run(
            &svc,
            &token,
            "select table_name from information_schema.tables",
        );
        assert_eq!(out.rows, vec![vec![t("ELSEWHERE")]]);

        // Two views in one statement, and a view twice.
        let out = run(
            &svc,
            &token,
            "select c.column_name, c.data_type, c.is_nullable, c.column_default, c.comment \
             from shop.information_schema.tables t \
             join shop.information_schema.columns c \
               on c.table_schema = t.table_schema and c.table_name = t.table_name \
             where t.table_name = 'ORDERS' order by c.ordinal_position",
        );
        assert_eq!(
            out.rows,
            vec![
                vec![t("ID"), t("NUMBER"), t("NO"), Value::Null, Value::Null],
                vec![t("NOTE"), t("TEXT"), t("YES"), t("'none'"), t("free text")],
            ]
        );
        let out = run(
            &svc,
            &token,
            "select count(*) from shop.information_schema.schemata a, shop.information_schema.schemata b",
        );
        assert_eq!(out.rows, vec![vec![n(9)]]);

        // Every column, in Snowflake's order.
        let out = run(&svc, &token, "select * from shop.information_schema.views");
        assert_eq!(out.columns.len(), 14);
        assert_eq!(out.columns[4].name, "VIEW_DEFINITION");
        assert_eq!(out.columns[9].ty, SfType::TimestampLtz { scale: 9 });
        assert_eq!(out.rows.len(), 1);
        assert_eq!(out.rows[0][..3], [t("SHOP"), t("RAW"), t("RECENT")]);
        assert_eq!(
            out.rows[0][9],
            Value::TimestampLtz(1_700_000_000_000_000_000)
        );
    }

    #[test]
    fn the_schema_can_be_the_current_one_and_feeds_other_statements() {
        let (svc, token) = session();
        run(&svc, &token, "use schema shop.information_schema");
        let out = run(
            &svc,
            &token,
            "select schema_name, schema_owner from schemata order by 1",
        );
        assert_eq!(
            out.rows,
            vec![
                vec![t("INFORMATION_SCHEMA"), Value::Null],
                vec![t("PUBLIC"), t("PUBLIC")],
                vec![t("RAW"), t("PUBLIC")],
            ]
        );
        run(&svc, &token, "create table shop.raw.names (name varchar)");
        let out = run(
            &svc,
            &token,
            "insert into shop.raw.names select table_name from tables where table_schema = 'RAW'",
        );
        assert_eq!(out.rows, vec![vec![n(4)]]);
        let out = run(&svc, &token, "select count(*) from shop.raw.names");
        assert_eq!(out.rows, vec![vec![n(4)]]);
        // A view under two spellings is one table, and a view feeds a
        // variable, an UPDATE and a DELETE like a table does.
        let out = run(
            &svc,
            &token,
            "select count(*) from shop.information_schema.schemata a, schemata b",
        );
        assert_eq!(out.rows, vec![vec![n(9)]]);
        run(
            &svc,
            &token,
            "set tables_in_raw = (select count(*) from tables where table_schema = 'RAW')",
        );
        let out = run(&svc, &token, "select $tables_in_raw");
        assert_eq!(out.rows, vec![vec![n(4)]]);
        let out = run(
            &svc,
            &token,
            "update shop.raw.names set name = 'a view' \
             where name in (select table_name from views)",
        );
        assert_eq!(out.rows, vec![vec![n(1), n(0)]]);
        let out = run(
            &svc,
            &token,
            "delete from shop.raw.names \
             where name not in (select table_name from tables)",
        );
        assert_eq!(out.rows, vec![vec![n(1)]]);
        // SHOW and DESCRIBE don't know the schema.
        for sql in [
            "show tables in schema shop.information_schema",
            "show views in schema shop.information_schema",
            "describe view shop.information_schema.tables",
        ] {
            assert_eq!(failure(&svc, &token, sql).0, "002003", "{sql}");
        }
        // Describing plans the query over the view's columns and reads nothing.
        let described = svc
            .describe(
                &token,
                "select created, row_count from tables",
                &std::collections::BTreeMap::new(),
            )
            .unwrap();
        assert_eq!(described.columns[0].ty, SfType::TimestampLtz { scale: 9 });
        assert_eq!(described.rows.len(), 0);
    }

    #[test]
    fn views_of_other_objects_are_read_too() {
        let (svc, token) = session();
        run(&svc, &token, "use schema shop.raw");
        for sql in [
            "create sequence ids start 5 increment 2 comment = 'order ids'",
            "select ids.nextval",
            "create stage landing",
            "create file format pipes type = csv field_delimiter = '|' skip_header = 1",
            "create function add_one(x number) returns number as 'x + 1'",
        ] {
            run(&svc, &token, sql);
        }
        let out = run(
            &svc,
            &token,
            "select sequence_schema, sequence_name, start_value, next_value, \"INCREMENT\", ordered, comment \
             from information_schema.sequences",
        );
        assert_eq!(
            out.rows,
            vec![vec![
                t("RAW"),
                t("IDS"),
                t("5"),
                t("7"),
                t("2"),
                t("NO"),
                t("order ids")
            ]]
        );
        let out = run(
            &svc,
            &token,
            "select stage_name, stage_type, stage_url from information_schema.stages",
        );
        assert_eq!(
            out.rows,
            vec![vec![t("LANDING"), t("Internal Named"), Value::Null]]
        );
        let out = run(
            &svc,
            &token,
            "select file_format_name, file_format_type, field_delimiter, skip_header \
             from information_schema.file_formats",
        );
        assert_eq!(out.rows, vec![vec![t("PIPES"), t("CSV"), t("|"), n(1)]]);
        let out = run(
            &svc,
            &token,
            "select function_name, argument_signature, is_secure, max_batch_rows \
             from information_schema.functions",
        );
        assert_eq!(
            out.rows,
            vec![vec![t("ADD_ONE"), t("(NUMBER)"), t("NO"), Value::Null]]
        );
        assert_eq!(out.columns[2].ty, SfType::Varchar { length: 3 });
        assert_eq!(
            out.columns[3].ty,
            SfType::Number {
                precision: 9,
                scale: 0
            }
        );
        // DATABASES is the account's, whichever database is asked.
        let out = run(
            &svc,
            &token,
            "select database_name, type from other.information_schema.databases order by 1",
        );
        assert_eq!(
            out.rows,
            vec![
                vec![t("OTHER"), t("STANDARD")],
                vec![t("SHOP"), t("STANDARD")]
            ]
        );
    }

    #[test]
    fn what_is_not_there_fails() {
        let (svc, token) = session();
        let (code, message) = failure(&svc, &token, "select * from shop.information_schema.pipes");
        assert_eq!(code, "SNOWMOCK-0001");
        assert!(message.contains("INFORMATION_SCHEMA.PIPES"), "{message}");
        let (code, message) = failure(&svc, &token, "select * from information_schema.nothing");
        assert_eq!(code, "002003");
        assert!(
            message.contains("'INFORMATION_SCHEMA.NOTHING'"),
            "{message}"
        );
        let (code, _) = failure(
            &svc,
            &token,
            "select * from nowhere.information_schema.tables",
        );
        assert_eq!(code, "002003");
        // The views are read-only, and the schema takes no objects.
        for sql in [
            "insert into information_schema.tables (table_name) values ('X')",
            "delete from information_schema.tables",
            "update information_schema.tables set table_name = 'X'",
            "create table information_schema.mine (a int)",
            "create view information_schema.mine as select 1",
            "create or replace schema information_schema",
            "drop schema information_schema",
            "use schema nowhere.information_schema",
        ] {
            assert!(svc.execute(&token, sql).is_err(), "{sql}");
        }
        let (code, _) = failure(&svc, &token, "create schema information_schema");
        assert_eq!(code, "002002");
        let out = run(
            &svc,
            &token,
            "create schema if not exists information_schema",
        );
        assert_eq!(
            out.rows,
            vec![vec![t(
                "INFORMATION_SCHEMA already exists, statement succeeded."
            )]]
        );
        let out = run(&svc, &token, "select current_schema()");
        assert_eq!(out.rows, vec![vec![t("PUBLIC")]]);
        let out = run(
            &svc,
            &token,
            "select count(*) from information_schema.tables",
        );
        assert_eq!(out.rows, vec![vec![n(1)]]);
    }
}
