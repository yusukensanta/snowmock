//! `INFORMATION_SCHEMA` views in queries.
//!
//! A name whose schema is `INFORMATION_SCHEMA` is no table of the catalog. Its
//! rows are computed from the catalog for the statement that reads it
//! (`snowmock-catalog`, `information_schema.rs`) and given to the engine as a
//! table that lives as long as the statement (`snowmock-exec`, `held.rs`).
//! From there on a view is filtered, joined and sorted like any table.

use std::collections::BTreeSet;

use snowmock_catalog::grant::{ROLE, account_key};
use snowmock_catalog::information_schema::{self, SCHEMA};
use snowmock_catalog::{CreateMode, already_exists, model::does_not_exist};
use snowmock_core::{SfError, SfResult, Value};
use snowmock_exec::{ColumnSpec, TableInput};
use snowmock_governance::roles;
use snowmock_sql::ObjName;

use crate::catalog_exec::{CatalogExec, Output};
use crate::grant_exec::{role_grants, roles_of};

/// The role that every user and every role has.
const PUBLIC_ROLE: &str = "PUBLIC";

/// Snowflake's error for a name in a query that is no table and no view.
fn missing(name: &ObjName) -> SfError {
    SfError::new(
        "002003",
        "42S02",
        format!("SQL compilation error:\nObject '{name}' does not exist or not authorized."),
    )
}

/// `003001`: nobody may write to a view of the schema or create anything in
/// it (recorded 2026-12-25).
pub(crate) fn no_privileges(kind: &str, name: &str) -> SfError {
    SfError::new(
        "003001",
        "42501",
        format!(
            "SQL access control error:\nInsufficient privileges to operate on {kind} '{name}'."
        ),
    )
}

/// `CREATE SCHEMA INFORMATION_SCHEMA`: every database has the schema already,
/// and it can't be replaced.
pub(crate) fn create_refused(database: &str, mode: CreateMode) -> SfResult<Output> {
    match mode {
        CreateMode::Fail => Err(already_exists(&format!("{database}.{SCHEMA}"))),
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

    /// The view of `INFORMATION_SCHEMA` that `name` is, if it is one of those
    /// that snowmock answers.
    pub(crate) fn own_view(
        &self,
        name: &ObjName,
        action: &str,
    ) -> SfResult<Option<&'static information_schema::View>> {
        let (database, schema, view) = self.resolve_table(name, action)?;
        Ok(if self.is_information_schema(&database, &schema)? {
            information_schema::view(&view)
        } else {
            None
        })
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
            // Not the code of a table that is missing (recorded 2026-12-25).
            return Err(does_not_exist("Database", &database));
        }
        let Some(definition) = information_schema::view(&view) else {
            return Err(if information_schema::is_planned(&view) {
                SfError::not_supported(format!("The view {SCHEMA}.{view}"))
            } else {
                missing(name)
            });
        };
        let rows = match definition.name {
            "APPLICABLE_ROLES" => self.applicable_roles()?,
            "ENABLED_ROLES" => self.enabled_roles()?,
            _ => information_schema::rows(self.store, &database, definition)?,
        };
        let columns = definition
            .columns
            .iter()
            .map(|c| ColumnSpec {
                id: 0,
                name: c.name.to_string(),
                ty: c.ty,
                nullable: c.nullable,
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

impl CatalogExec<'_> {
    /// The owner of a role; NULL for a system role, and for a name that is
    /// no role, which a session can have here.
    fn role_owner(&self, role: &str) -> SfResult<Value> {
        let system = roles::SYSTEM_ROLES.contains(&role);
        let stored = self.store.object(&account_key(ROLE, role))?;
        let owner = stored.filter(|_| !system).map(|o| o.owner);
        Ok(Value::opt_text(owner))
    }

    /// `ENABLED_ROLES`: the session's role, `PUBLIC` and the roles that they
    /// have by grants (recorded 2026-12-25).
    fn enabled_roles(&self) -> SfResult<Vec<Vec<Value>>> {
        let grants = self.store.grants()?;
        let edges = role_grants(&grants);
        let mut names = BTreeSet::new();
        for start in [self.context.role.as_str(), PUBLIC_ROLE] {
            names.insert(start);
            names.extend(roles::reached(&edges, start).iter().map(|(role, _)| *role));
        }
        let row = |role: &str| Ok(vec![Value::text(role), self.role_owner(role)?]);
        names.into_iter().map(row).collect()
    }

    /// `APPLICABLE_ROLES`: the grants that give the user a role, directly or
    /// by another role (recorded 2026-12-25).
    fn applicable_roles(&self) -> SfResult<Vec<Vec<Value>>> {
        let user = self.context.user.as_str();
        let grants = self.store.grants()?;
        let edges = role_grants(&grants);
        let own = roles_of(self.store, user)?;
        let mut starts: BTreeSet<&str> = own.iter().map(String::as_str).collect();
        starts.insert(PUBLIC_ROLE);
        let mut found: BTreeSet<(&str, &str)> = BTreeSet::new();
        for role in &starts {
            found.extend(roles::reached(&edges, role));
        }
        let to_user = starts.iter().map(|role| (*role, user));
        let to_roles = found.into_iter();
        to_user
            .chain(to_roles)
            .map(|(role, grantee)| {
                Ok(vec![
                    Value::text(grantee),
                    Value::text(role),
                    self.role_owner(role)?,
                    Value::text("NO"),
                ])
            })
            .collect()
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
                vec![t("RAW"), t("RECENT"), t("VIEW"), Value::Null, Value::Null],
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
        assert_eq!(
            out.columns[0].ty,
            SfType::Varchar {
                length: 134_217_728
            }
        );
        assert_eq!(out.columns[4].ty, SfType::INTEGER);

        // Two names: the current database's.
        let out = run(
            &svc,
            &token,
            "select table_name from information_schema.tables where table_schema = 'PUBLIC'",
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
        let out = run(
            &svc,
            &token,
            "select * from shop.information_schema.views where table_schema = 'RAW'",
        );
        assert_eq!(out.columns.len(), 14);
        assert_eq!(out.columns[4].name, "VIEW_DEFINITION");
        assert_eq!(out.columns[8].ty, SfType::Varchar { length: 3 });
        assert!(!out.columns[8].nullable && out.columns[4].nullable);
        assert_eq!(out.columns[9].ty, SfType::TimestampLtz { scale: 3 });
        assert_eq!(out.rows.len(), 1);
        assert_eq!(
            out.rows[0][4],
            t("create view recent as select id from orders")
        );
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
        // SHOW and DESCRIBE know the schema and its views.
        let tables = run(
            &svc,
            &token,
            "show tables in schema shop.information_schema",
        );
        assert_eq!(tables.rows, Vec::<Vec<Value>>::new());
        let shown = "show views like 'TABLES' in schema shop.information_schema";
        let shown = run(&svc, &token, shown);
        assert_eq!(shown.rows.len(), 1);
        assert_eq!(
            shown.rows[0][..5],
            [
                Value::TimestampLtz(0),
                t("TABLES"),
                t(""),
                t("SHOP"),
                t("INFORMATION_SCHEMA")
            ]
        );
        for sql in [
            "describe view shop.information_schema.schemata",
            "describe table schemata",
        ] {
            let described = run(&svc, &token, sql);
            assert_eq!(described.rows.len(), 15);
            assert_eq!(
                described.rows[0][..4],
                [
                    t("CATALOG_NAME"),
                    t("VARCHAR(16777216)"),
                    t("COLUMN"),
                    t("N")
                ]
            );
        }
        // Describing plans the query over the view's columns and reads nothing.
        let described = svc
            .describe(
                &token,
                "select created, row_count from tables",
                &std::collections::BTreeMap::new(),
            )
            .unwrap();
        assert_eq!(described.columns[0].ty, SfType::TimestampLtz { scale: 3 });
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
            "create file format pipes type = csv field_delimiter = '|' skip_header = 1 \
             null_if = ('a', 'it''s')",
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
                t("205"),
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
            "select file_format_name, file_format_type, field_delimiter, skip_header, null_if \
             from information_schema.file_formats",
        );
        assert_eq!(
            out.rows,
            vec![vec![
                t("PIPES"),
                t("CSV"),
                t("|"),
                n(1),
                t(r#"["a","it's"]"#)
            ]]
        );
        let out = run(
            &svc,
            &token,
            "select function_name, argument_signature, is_secure, max_batch_rows \
             from information_schema.functions",
        );
        assert_eq!(
            out.rows,
            vec![vec![t("ADD_ONE"), t("(X NUMBER)"), t("NO"), Value::Null]]
        );
        assert_eq!(out.columns[2].ty, SfType::Varchar { length: 3 });
        assert_eq!(out.columns[3].ty, SfType::INTEGER);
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
        // The views are read-only, and the schema takes no objects (recorded
        // 2026-12-25).
        for (sql, refused) in [
            (
                "insert into information_schema.tables (table_name) values ('X')",
                "view 'TABLES'",
            ),
            ("delete from information_schema.tables", "view 'TABLES'"),
            (
                "update information_schema.tables set table_name = 'X'",
                "view 'TABLES'",
            ),
            (
                "create table information_schema.mine (a int)",
                "schema 'INFORMATION_SCHEMA'",
            ),
            (
                "create view information_schema.mine as select 1",
                "schema 'INFORMATION_SCHEMA'",
            ),
        ] {
            let (code, message) = failure(&svc, &token, sql);
            assert_eq!(code, "003001", "{sql}");
            assert!(message.contains(refused), "{sql}: {message}");
        }
        for sql in [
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
            "select count(*) from information_schema.tables where table_schema = 'PUBLIC'",
        );
        assert_eq!(out.rows, vec![vec![n(1)]]);
    }

    #[test]
    fn the_times_of_the_last_change_are_kept() {
        let clock = Arc::new(VirtualClock::starting_at(Timestamp::from_micros(0)));
        let svc = Service::new(clock.clone());
        let credentials = Credentials {
            account: None,
            user: Some("alice".into()),
        };
        let token = svc
            .login(&credentials, &RequestedContext::default())
            .unwrap()
            .session_token;
        run(&svc, &token, "create database shop");
        run(&svc, &token, "create table t (a int)");
        run(&svc, &token, "create view v as select a from t");
        // The seconds of CREATED, LAST_ALTERED and LAST_DDL.
        let times = |name: &str| {
            let sql = format!(
                "select date_part(epoch_second, created), date_part(epoch_second, last_altered), \
                 date_part(epoch_second, last_ddl), last_ddl_by \
                 from information_schema.tables where table_name = '{name}'"
            );
            run(&svc, &token, &sql).rows.remove(0)
        };
        let by = t("ALICE");
        assert_eq!(times("T"), [n(0), n(0), n(0), by.clone()]);
        // Recorded on 2026-12-25: each of these moves LAST_ALTERED, a DELETE
        // that finds nothing too, and only the DDL moves LAST_DDL.
        let mut ddl = 0;
        for (second, sql) in (1..).zip([
            "insert into t values (1)",
            "delete from t where a = 5",
            "alter table t add column b int",
            "update t set b = 1",
            "merge into t using (select 1 k) s on t.a = s.k when matched then update set b = 2",
            "insert overwrite into t values (1, 1)",
            "truncate table t",
        ]) {
            clock.advance_micros(1_000_000);
            run(&svc, &token, sql);
            if sql.starts_with("alter") {
                ddl = second;
            }
            assert_eq!(times("T"), [n(0), n(second), n(ddl), by.clone()], "{sql}");
        }
        // Reading changes nothing.
        clock.advance_micros(1_000_000);
        run(&svc, &token, "select * from t");
        assert_eq!(times("T")[1], n(7));

        let secure = |name: &str| {
            let sql = format!(
                "select is_secure from information_schema.views where table_name = '{name}'"
            );
            run(&svc, &token, &sql).rows[0][0].clone()
        };
        assert_eq!(secure("V"), t("NO"));
        run(&svc, &token, "alter view v set secure");
        assert_eq!(secure("V"), t("YES"));
        assert_eq!(times("V"), [n(0), n(8), n(8), by]);
        let shown = run(&svc, &token, "show views like 'v' in schema public");
        assert_eq!(shown.rows[0][8], t("true"));
        run(&svc, &token, "alter view v unset secure");
        assert_eq!(secure("V"), t("NO"));
        run(&svc, &token, "create function f(x int) returns int as 'x'");
        run(&svc, &token, "alter function f(int) set secure");
        let out = run(
            &svc,
            &token,
            "select is_secure, data_type, function_definition from information_schema.functions",
        );
        assert_eq!(out.rows, [[t("YES"), t("NUMBER(38,0)"), t("x")]]);
    }
}
